//! Native V1 three-point edits. Independent Source pixels never participate in Program playback.
use super::*;
use kadrs::{
    angle_alignment::{self, AlignPlan, AlignReview},
    media_source_witness::MediaSourceWitness,
    three_point::{OverwriteOutcome, OverwritePlan},
    three_point_insert::{InsertOutcome, InsertPlan},
    three_point_insert_proof::InsertProof,
    three_point_source::{SourceProof, SourceStill},
};

use std::ops::Range;

const POLL: Duration = Duration::from_millis(120);
const RESEAL: Duration = Duration::from_millis(700);

#[derive(Default)]
pub(super) struct ThreePointUi {
    view: Option<View>,
    worker: Option<Worker>,
    next_session: u64,
}
impl ThreePointUi {
    fn cancel(&self) {
        if let Some(worker) = &self.worker {
            worker.cancel.store(true, Ordering::Release);
        }
    }

    fn close(&mut self) {
        self.cancel();
        // Keep the worker until polled, including across rapid New/Open.
        self.view = None;
    }
}

#[derive(Clone, PartialEq, Eq)]
struct SourceScope {
    session: u64,
    project: Option<PathBuf>,
    bin: usize,
    media: Media,
    fps: u32,
}
impl SourceScope {
    fn matches(&self, studio: &Studio) -> bool {
        self.project == studio.file
            && studio.bin_selection == Some(self.bin)
            && studio.cut.native_v1.is_some()
            && studio.cut.base.fps == self.fps
            && matches!(studio.assets.get(self.bin), Some(Asset::Video(media)) if media == &self.media)
    }
}

/// Best-effort authoring evidence for the actual native Program bake. A
/// witness failure never prevents ordinary playback or the two older edits.
#[derive(Clone, Default)]
pub(super) struct AngleBakeSources(Arc<Vec<(PathBuf, Arc<MediaSourceWitness>)>>);

impl AngleBakeSources {
    pub(super) fn capture(cut: &Timeline) -> Self {
        let Some(native) = &cut.native_v1 else {
            return Self::default();
        };
        let count = cut.base.clips.len();
        if count == 0 || count > kadrs::native_v1::MAX_NATIVE_CLIPS || native.clips.len() != count {
            return Self::default();
        }
        let mut paths: Vec<&Path> = Vec::with_capacity(count);
        for clip in &cut.base.clips {
            let path = clip.media.path.as_path();
            if !paths
                .iter()
                .any(|seen| seen.as_os_str() == path.as_os_str())
            {
                paths.push(path);
            }
        }
        Self(Arc::new(
            paths
                .into_iter()
                .filter_map(|path| {
                    let witness = MediaSourceWitness::capture(path).ok()?;
                    Some((path.to_owned(), Arc::new(witness)))
                })
                .collect(),
        ))
    }

    pub(super) fn retain_live(&mut self) {
        if !self.0.is_empty() {
            Arc::make_mut(&mut self.0)
                .retain(|(path, witness)| witness.revalidate_at(path).is_ok());
        }
    }

    fn original(&self, path: &Path) -> Result<Arc<MediaSourceWitness>> {
        let (_, witness) = self
            .0
            .iter()
            .find(|(locator, _)| locator.as_os_str() == path.as_os_str())
            .context("Оригинал A не подтверждён для показанного Program; переключите Draft / Full и дождитесь нового кадра.")?;
        witness.revalidate_at(path).context(
            "Оригинал A изменился после расчёта Program; переключите Draft / Full и дождитесь нового кадра.",
        )?;
        Ok(witness.clone())
    }
}

/// A real accepted paused Program image, not the floating-point ruler location.
#[derive(Clone, PartialEq)]
struct ProgramPoint {
    rev: u64,
    target: u64,
    frame: u64,
    at_ms: u64,
    clock: ProgramClock,
    bake: PathBuf,
    quality: PreviewQuality,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkKind {
    VerifySource,
    SourceFrame(u64),
    Check,
}
struct Worker {
    session: u64,
    generation: u64,
    kind: WorkKind,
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
    Source(Arc<SourceProof>, SourceStill),
    Frame(SourceStill),
    Checked(Box<Checked>, SourceStill),
}

struct SourceImage {
    frame: u64,
    pts: i64,
    tb_num: u32,
    tb_den: u32,
    texture: egui::TextureHandle,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Overwrite,
    Insert,
    Angle,
    Align,
}

impl Mode {
    fn paired(self) -> bool {
        matches!(self, Self::Angle | Self::Align)
    }

    fn title(self) -> &'static str {
        match self {
            Self::Overwrite => "Источник · трёхточечная замена",
            Self::Insert => "Источник · трёхточечная вставка",
            Self::Angle => "Источник · два ракурса A/B",
            Self::Align => "Источник · настройка ракурса A/B",
        }
    }

    fn check_label(self) -> &'static str {
        match self {
            Self::Overwrite => "Проверить замену",
            Self::Insert => "Проверить вставку",
            Self::Angle => "Проверить два ракурса",
            Self::Align => "Проверить настройку",
        }
    }

    fn apply_label(self) -> &'static str {
        match self {
            Self::Overwrite => "Применить замену",
            Self::Insert => "Применить вставку",
            Self::Angle => "Применить ракурс B",
            Self::Align => "Применить настройку",
        }
    }

    fn refused(self) -> &'static str {
        match self {
            Self::Overwrite => "Замена недоступна",
            Self::Insert => "Вставка недоступна",
            Self::Angle => "Переключение ракурса недоступно",
            Self::Align => "Настройка ракурса недоступна",
        }
    }

    fn unprepared(self) -> &'static str {
        match self {
            Self::Overwrite => "Замена не подготовлена",
            Self::Insert => "Вставка не подготовлена",
            Self::Angle => "Переключение ракурса не подготовлено",
            Self::Align => "Настройка ракурса не подготовлена",
        }
    }

    fn match_help(self) -> &'static str {
        match self {
            Self::Overwrite => "Зафиксируйте IN и OUT источника (OUT не входит в замену) и показанный кадр Program для IN.",
            Self::Insert => "Зафиксируйте IN и OUT источника и показанный кадр Program на стыке перед правым V1.",
            Self::Angle => "Зафиксируйте синхропару показанных кадров A и B, затем отдельно отметьте B IN и B OUT.",
            Self::Align => "Выберите показанный кадр A вне окна B и показанный кадр исходника B. Фиксировать IN и OUT не нужно.",
        }
    }
}

enum Plan {
    Overwrite(OverwritePlan),
    Insert(InsertPlan),
    Align(AlignPlan),
}

impl Plan {
    fn build(
        mode: Mode,
        cut: &Timeline,
        point: &ProgramPoint,
        media: &Media,
        bounds: Option<(u64, u64)>,
        angle_source: Option<u64>,
    ) -> Result<Self> {
        let required_bounds =
            || bounds.context("Укажите обе точки источника: IN должен быть раньше OUT.");
        let required_anchor = || angle_source.context("Сначала зафиксируйте синхропару A/B.");
        Ok(match mode {
            Mode::Overwrite => {
                let (start, end) = required_bounds()?;
                Self::Overwrite(OverwritePlan::new(
                    cut,
                    point.target,
                    media,
                    start,
                    end,
                    point.frame,
                )?)
            }
            Mode::Insert => {
                let (start, end) = required_bounds()?;
                Self::Insert(InsertPlan::new(
                    cut,
                    point.target,
                    media,
                    start,
                    end,
                    point.frame,
                )?)
            }
            Mode::Angle => {
                let (start, end) = required_bounds()?;
                Self::Overwrite(OverwritePlan::new_angle(
                    cut,
                    point.target,
                    media,
                    point.frame,
                    required_anchor()?,
                    start,
                    end,
                )?)
            }
            Mode::Align => {
                let plan = AlignPlan::new(cut, point.target, point.frame, required_anchor()?)?;
                anyhow::ensure!(
                    plan.b_media().path.as_os_str() == media.path.as_os_str(),
                    "Откройте в Source оригинал выбранного клипа B."
                );
                Self::Align(plan)
            }
        })
    }

    fn verify(
        self,
        tools: &MediaTools,
        source: Arc<SourceProof>,
        point: &ProgramPoint,
        cancel: &AtomicBool,
    ) -> Result<CheckedEdit> {
        Ok(match self {
            Self::Overwrite(plan) => {
                source.revalidate(plan.incoming_media())?;
                let target = SourceProof::verify(tools, plan.target_media(), plan.fps(), cancel)?;
                if source.same_file(&target)? {
                    bail!("Выберите другой оригинал: источник и цель указывают на один файл.");
                }
                if plan.source_range().end > source.frame_count()
                    || plan.target_range().end > point.clock.frames()
                    || plan
                        .angle_anchors()
                        .is_some_and(|(program, source_anchor)| {
                            program != point.frame || source_anchor >= source.frame_count()
                        })
                {
                    bail!("Доказанный диапазон не совпадает с текущим источником или программой.");
                }
                CheckedEdit::Overwrite {
                    plan,
                    source,
                    target,
                }
            }
            Self::Insert(plan) => {
                if plan.program_end_before() != point.clock.frames() {
                    bail!("Текущий декодированный Program не совпадает с длиной нативного V1. Пересчитайте просмотр.");
                }
                let proof = InsertProof::verify(tools, &plan, &source, cancel)?;
                CheckedEdit::Insert { plan, proof }
            }
            Self::Align(plan) => {
                source.revalidate(plan.b_media())?;
                anyhow::ensure!(
                    plan.source_range().end <= source.frame_count()
                        && plan.program_range().end <= point.clock.frames(),
                    "Проверенный диапазон не совпадает с текущим источником B или Program."
                );
                let review = plan.verify(tools, cancel)?;
                source.revalidate(plan.b_media())?;
                CheckedEdit::Align {
                    review: Box::new(review),
                    source,
                }
            }
        })
    }
}

enum CheckedEdit {
    Overwrite {
        plan: OverwritePlan,
        source: Arc<SourceProof>,
        target: SourceProof,
    },
    Insert {
        plan: InsertPlan,
        proof: InsertProof,
    },
    Align {
        review: Box<AlignReview>,
        source: Arc<SourceProof>,
    },
}

enum Applied {
    Overwrite(OverwriteOutcome),
    Insert(InsertOutcome),
    Angle(OverwriteOutcome),
    Align(u64),
}

impl CheckedEdit {
    fn source(&self) -> &SourceProof {
        match self {
            Self::Overwrite { source, .. } => source,
            Self::Insert { proof, .. } => &proof.incoming,
            Self::Align { source, .. } => source,
        }
    }

    fn read_in(&self, tools: &MediaTools, cancel: &AtomicBool) -> Result<SourceStill> {
        let ordinal = self.source_range().start;
        match self {
            Self::Align { review, .. } => review.read_frame(tools, ordinal, cancel),
            _ => self.source().read_frame(tools, ordinal, cancel),
        }
    }

    fn source_range(&self) -> Range<u64> {
        match self {
            Self::Overwrite { plan, .. } => plan.source_range(),
            Self::Insert { plan, .. } => plan.source_range(),
            Self::Align { review, .. } => review.plan().source_range(),
        }
    }

    fn matches(&self, fresh: &Plan) -> bool {
        match (self, fresh) {
            (Self::Overwrite { plan, .. }, Plan::Overwrite(fresh)) => plan == fresh,
            (Self::Insert { plan, .. }, Plan::Insert(fresh)) => plan == fresh,
            (Self::Align { review, .. }, Plan::Align(fresh)) => review.plan() == fresh,
            _ => false,
        }
    }

    fn revalidate(&self) -> Result<()> {
        match self {
            Self::Overwrite {
                plan,
                source,
                target,
            } => {
                source.revalidate(plan.incoming_media())?;
                target.revalidate(plan.target_media())?;
            }
            Self::Insert { plan, proof } => {
                proof.incoming.revalidate(plan.incoming_media())?;
                proof.left.revalidate(plan.left_media())?;
                proof.right.revalidate(plan.right_media())?;
            }
            Self::Align { review, source } => {
                source.revalidate(review.plan().b_media())?;
                review.revalidate()?;
            }
        }
        Ok(())
    }

    fn apply(&self, cut: &mut Timeline) -> Result<Applied> {
        Ok(match self {
            Self::Overwrite {
                plan,
                source,
                target,
            } => {
                let outcome = plan.apply(cut, source, target)?;
                if plan.angle_anchors().is_some() {
                    Applied::Angle(outcome)
                } else {
                    Applied::Overwrite(outcome)
                }
            }
            Self::Insert { plan, proof } => {
                Applied::Insert(plan.apply(cut, &proof.incoming, &proof.left, &proof.right)?)
            }
            Self::Align { review, source } => {
                source.revalidate(review.plan().b_media())?;
                review.apply(cut)?;
                Applied::Align(review.plan().target_id())
            }
        })
    }
}

struct Checked {
    edit: CheckedEdit,
    point: ProgramPoint,
}

/// Only the new paired capture retains A's file identity. The old modes
/// still use the same source / Program workflows without a new prerequisite.
#[derive(Clone)]
struct AngleSync {
    source_frame: u64,
    target_original: Arc<MediaSourceWitness>,
}

struct View {
    scope: SourceScope,
    mode: Mode,
    generation: u64,
    proof: Option<Arc<SourceProof>>,
    still: Option<SourceImage>,
    ordinal: u64,
    next_frame: bool,
    marks: SourceMarks,
    program: Option<ProgramPoint>,
    angle_sync: Option<AngleSync>,
    checked: Option<Box<Checked>>,
    status: Option<(String, bool)>,
    resealed: Instant,
    forget_rev: Option<u64>,
}

/// Marking a source point is only possible on a still that belongs to the selected ordinal;
/// EOF is separate and comes exclusively from the verified frame count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SourceMarks {
    input: Option<u64>,
    output: Option<u64>,
}
impl SourceMarks {
    fn range(self, count: u64) -> Option<(u64, u64)> {
        let (start, end) = (self.input?, self.output?);
        (start < end && end <= count).then_some((start, end))
    }
}
fn accepted_source_frame(requested: u64, displayed: Option<u64>) -> Option<u64> {
    (displayed == Some(requested)).then_some(requested)
}

impl View {
    fn accepted_source_frame(&self) -> Option<u64> {
        accepted_source_frame(self.ordinal, self.still.as_ref().map(|still| still.frame))
    }

    fn set_status(&mut self, text: impl Into<String>) {
        self.status = Some((text.into(), false));
    }

    fn fail(&mut self, text: impl Into<String>) {
        self.status = Some((text.into(), true));
    }

    fn invalidate_check(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.checked = None;
    }

    fn clear_program(&mut self) {
        self.forget_rev = None;
        self.program = None;
        self.angle_sync = None;
        self.checked = None;
    }

    fn set_mode(&mut self, mode: Mode) -> bool {
        if self.mode == mode {
            return false;
        }
        self.mode = mode;
        self.clear_program();
        self.status = None;
        true
    }

    fn reset_source(&mut self) {
        self.invalidate_check();
        if self.mode.paired() {
            self.clear_program();
        }
        self.proof = None;
        self.still = None;
        self.marks = SourceMarks::default();
        self.next_frame = false;
        self.ordinal = 0;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Mode(Mode),
    GoToSeam(u64),
    RejectPreview,
    Verify,
    Frame(u64),
    SourceIn,
    SourceOut,
    SourceEof,
    ProgramIn,
    AngleSync,
    Check,
    Apply,
    AskForget,
    ConfirmForget,
    CancelForget,
    Stop,
    Close,
}

impl Studio {
    pub(super) fn three_point_entry_refusal(&self, media: &Media) -> Option<&'static str> {
        if self.cut.native_v1.is_none() {
            return Some("Сначала включите точные кадры через «Точный монтаж V1». Эта команда не переключает режим.");
        }
        if !matches!(self.cut.base.fps, 24 | 60 | 120) {
            return Some("Трёхточечный монтаж доступен при 24, 60 или 120 кадрах/с.");
        }
        if !media.path.is_absolute()
            || !media
                .path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("mov")
                })
        {
            return Some("Выберите отдельный локальный MP4/MOV из медиатеки.");
        }
        None
    }

    pub(super) fn three_point_alignment_entry_refusal(
        &self,
        media: &Media,
    ) -> Option<&'static str> {
        if align_middle(&self.cut, self.choice, media).is_none() {
            return Some("Выберите средний клип B в нарезке A/B/A и его же оригинал в медиатеке.");
        }
        self.three_point_entry_refusal(media)
    }

    fn three_point_program(&self) -> Option<ProgramPoint> {
        let Some(Selection::Video(target)) = self.choice else {
            return None;
        };
        if self.cut.native_v1.is_none()
            || self.stream.is_some()
            || self.autoplay
            || self.program_texture().is_none()
            || !self.cut.base.clips.iter().any(|clip| clip.id == target)
        {
            return None;
        }
        let draft = self.program_draft()?;
        let (rev, frame) = self.paused_goal()?;
        if draft.clock.fps() != self.cut.base.fps || draft.proxy_clips != 0 || !draft.native {
            return None;
        }
        Some(ProgramPoint {
            rev,
            target,
            frame,
            at_ms: self.at,
            clock: draft.clock,
            bake: draft.media.path.clone(),
            quality: self.preview_quality,
        })
    }

    fn three_point_allowed(&self) -> bool {
        self.pending.is_none() && !self.closing && !self.exiting && !self.recovery_blocks_editor()
    }

    fn three_point_mode_allowed(&self, mode: Mode) -> bool {
        self.three_point_allowed()
            && (!mode.paired()
                || (self.progress.is_none()
                    && self.export_cancel.is_none()
                    && !self.export13.is_open()
                    && !self.importing
                    && !self.branch_busy()
                    && !self.merge18.is_open()
                    && !self.autocut_write_busy()
                    && self.media_proof_switch.is_none()))
    }

    pub(super) fn three_point_open(&mut self, media: Media, mode: Mode, ctx: &egui::Context) {
        let refusal = if mode == Mode::Align {
            self.three_point_alignment_entry_refusal(&media)
        } else {
            self.three_point_entry_refusal(&media)
        };
        if let Some(reason) = refusal {
            self.err(reason);
            return;
        }
        let Some(bin) = self.bin_selection.filter(|&bin| {
            matches!(self.assets.get(bin), Some(Asset::Video(selected)) if selected == &media)
        }) else {
            self.err("Сначала выберите исходник в медиатеке.");
            return;
        };
        if !self.three_point_mode_allowed(mode) {
            return;
        }
        if self
            .three_point
            .view
            .as_ref()
            .is_some_and(|view| view.scope.matches(self) && view.scope.media == media)
        {
            self.three_point_set_mode(mode);
            ctx.request_repaint();
            return;
        }
        self.three_point_close();
        self.three_point.next_session = self.three_point.next_session.wrapping_add(1);
        self.three_point.view = Some(View {
            scope: SourceScope {
                session: self.three_point.next_session,
                project: self.file.clone(),
                bin,
                media,
                fps: self.cut.base.fps,
            },
            mode,
            generation: 0,
            proof: None,
            still: None,
            ordinal: 0,
            next_frame: false,
            marks: SourceMarks::default(),
            program: None,
            angle_sync: None,
            checked: None,
            status: None,
            resealed: Instant::now(),
            forget_rev: None,
        });
        if !self.three_point_busy() {
            self.three_point_verify_source(ctx);
        } else if let Some(view) = self.three_point.view.as_mut() {
            view.set_status("Предыдущая работа отменяется. Затем нажмите «Проверить исходник».");
        }
        ctx.request_repaint();
    }

    fn three_point_set_mode(&mut self, mode: Mode) {
        let checking = self
            .three_point
            .worker
            .as_ref()
            .is_some_and(|worker| worker.kind == WorkKind::Check);
        if let Some(view) = self.three_point.view.as_mut() {
            if view.set_mode(mode) && checking {
                view.invalidate_check();
                self.three_point.cancel();
            }
        }
    }

    pub(super) fn three_point_close(&mut self) {
        self.three_point.close();
    }

    pub(super) fn three_point_busy(&self) -> bool {
        self.three_point.worker.is_some()
    }

    pub(super) fn three_point_tick(&mut self, ctx: &egui::Context) {
        self.three_point_sync();
        // Always retire the sole worker, even during project switch or shutdown.
        let result =
            self.three_point
                .worker
                .as_ref()
                .and_then(|worker| match worker.rx.try_recv() {
                    Ok(result) => Some(result),
                    Err(mpsc::TryRecvError::Disconnected) => {
                        Some(Err(anyhow::anyhow!("Проверка завершилась без результата.")))
                    }
                    Err(mpsc::TryRecvError::Empty) => None,
                });
        if let Some(result) = result {
            if let Some(worker) = self.three_point.worker.take() {
                let current = self.three_point.view.as_ref().is_some_and(|view| {
                    worker.session == view.scope.session
                        && worker.generation == view.generation
                        && !worker.cancel.load(Ordering::Acquire)
                });
                if current {
                    self.three_point_receive(ctx, worker.kind, result);
                }
            }
        }
        if !self.three_point_busy()
            && self
                .three_point
                .view
                .as_ref()
                .is_some_and(|view| view.next_frame)
        {
            self.three_point_schedule_frame(ctx);
        }
        if let Some(view) = self.three_point.view.as_mut() {
            if self.three_point.worker.is_none() && view.resealed.elapsed() >= RESEAL {
                view.resealed = Instant::now();
                if view
                    .proof
                    .as_ref()
                    .is_some_and(|proof| proof.revalidate(&view.scope.media).is_err())
                {
                    view.reset_source();
                    view.fail("Файл источника изменился или исчез. Укажите точки снова после проверки исходника.");
                } else if view.mode == Mode::Insert
                    && view
                        .checked
                        .as_ref()
                        .is_some_and(|checked| checked.edit.revalidate().is_err())
                {
                    view.invalidate_check();
                    view.program = None;
                    view.fail("Один из оригиналов на стыке изменился. Обновите просмотр Program и проверьте вставку заново.");
                } else if view.mode.paired()
                    && view.angle_sync.as_ref().is_some_and(|sync| {
                        sync.target_original.revalidate().is_err()
                            || view
                                .checked
                                .as_ref()
                                .is_some_and(|checked| checked.edit.revalidate().is_err())
                    })
                {
                    view.invalidate_check();
                    view.clear_program();
                    view.fail("Оригинал ракурса изменился. Обновите Program и заново зафиксируйте синхропару A/B.");
                }
            }
        }
        if self.three_point_busy() {
            ctx.request_repaint_after(POLL);
        } else if self.three_point.view.is_some() {
            ctx.request_repaint_after(RESEAL);
        }
    }

    fn three_point_sync(&mut self) {
        let Some(view) = self.three_point.view.as_ref() else {
            return;
        };
        if !self.three_point_mode_allowed(view.mode)
            || !view.scope.matches(self)
            || (view.mode == Mode::Align
                && align_middle(&self.cut, self.choice, &view.scope.media).is_none())
        {
            self.three_point_close();
            return;
        }
        // Capture belongs to a precise source Program, selection and raw ruler position.
        // Clicking a different frame, starting playback or any edit releases it, never
        // substituting a freshly decoded frame as the user's confirmed point.
        let current = self.three_point_program();
        let checking = self
            .three_point
            .worker
            .as_ref()
            .is_some_and(|worker| worker.kind == WorkKind::Check);
        if let Some(view) = self.three_point.view.as_mut() {
            if view.forget_rev.is_some_and(|rev| rev != self.rev) {
                view.forget_rev = None;
            }
            if view
                .program
                .as_ref()
                .is_some_and(|point| current.as_ref() != Some(point))
            {
                view.clear_program();
                let note = match view.mode {
                    Mode::Angle => "Кадр Program, клип A или проект изменились. Заново зафиксируйте синхропару A/B.",
                    Mode::Align => "Кадр Program или проект изменились. Заново зафиксируйте синхропару A/B.",
                    _ => "Кадр Program, цель или проект изменились. Возьмите Program IN и проверьте снова.",
                };
                view.set_status(note);
                if checking {
                    view.invalidate_check();
                    self.three_point.cancel();
                }
            }
        }
    }

    fn three_point_receive(
        &mut self,
        ctx: &egui::Context,
        kind: WorkKind,
        result: Result<Outcome>,
    ) {
        let Some(view) = self.three_point.view.as_mut() else {
            return;
        };
        match (kind, result) {
            (WorkKind::VerifySource, Ok(Outcome::Source(proof, still))) => {
                match source_image(ctx, still, 0) {
                    Ok(image) => {
                        view.proof = Some(proof);
                        view.still = Some(image);
                        view.resealed = Instant::now();
                        view.status = None;
                    }
                    Err(error) => view.fail(format!("{error:#}")),
                }
            }
            (WorkKind::SourceFrame(expected), Ok(Outcome::Frame(still))) => {
                match source_image(ctx, still, expected) {
                    Ok(image) => {
                        view.still = Some(image);
                        view.resealed = Instant::now();
                        view.status = None;
                    }
                    Err(error) => view.fail(format!("{error:#}")),
                }
            }
            (WorkKind::Check, Ok(Outcome::Checked(checked, still))) => {
                if view.mode.paired() {
                    let still_live = view.angle_sync.as_ref().is_some_and(|sync| {
                        sync.target_original.revalidate().is_ok()
                            && checked.edit.revalidate().is_ok()
                    });
                    if !still_live {
                        view.invalidate_check();
                        view.clear_program();
                        view.fail(
                            "Оригинал ракурса изменился. Заново зафиксируйте синхропару A/B.",
                        );
                        return;
                    }
                }
                let source_in = checked.edit.source_range().start;
                match source_image(ctx, still, source_in) {
                    Ok(image) => {
                        view.ordinal = source_in;
                        view.still = Some(image);
                        view.checked = Some(checked);
                        view.resealed = Instant::now();
                        view.set_status("Проверено. Монтаж пока не изменён.");
                    }
                    Err(error) => view.fail(format!("{error:#}")),
                }
            }
            (WorkKind::VerifySource, Err(error)) => {
                view.fail(format!("Исходник не подтверждён: {error:#}"));
            }
            (WorkKind::SourceFrame(_), Err(error)) => {
                view.fail(format!("Кадр источника недоступен: {error:#}"));
            }
            (WorkKind::Check, Err(error)) => {
                view.fail(format!("{}: {error:#}", view.mode.unprepared()));
            }
            _ => view.fail("Неверный результат проверки. Повторите действие."),
        }
    }

    fn three_point_spawn(
        &mut self,
        ctx: &egui::Context,
        kind: WorkKind,
        run: impl FnOnce(MediaTools, &AtomicBool) -> Result<Outcome> + Send + 'static,
    ) {
        if self.three_point_busy() || !self.three_point_allowed() {
            return;
        }
        let tools = self.tools();
        let Some(view) = self.three_point.view.as_mut() else {
            return;
        };
        let tools = match tools {
            Ok(tools) => tools,
            Err(error) => {
                view.fail(format!("Инструменты чтения недоступны: {error:#}"));
                return;
            }
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let worker_cancel = Arc::clone(&cancel);
        let repaint = ctx.clone();
        let started = Instant::now();
        match thread::Builder::new()
            .name("kadrs-three-point".into())
            .spawn(move || {
                let result = if worker_cancel.load(Ordering::Acquire) {
                    Err(anyhow::anyhow!("Проверка отменена."))
                } else {
                    run(tools, &worker_cancel)
                };
                let _ = tx.send(result);
                repaint.request_repaint();
            }) {
            Ok(_) => {
                self.three_point.worker = Some(Worker {
                    session: view.scope.session,
                    generation: view.generation,
                    kind,
                    cancel,
                    rx,
                    started,
                });
                ctx.request_repaint_after(POLL);
            }
            Err(error) => view.fail(format!("Не удалось начать проверку: {error}")),
        }
    }

    fn three_point_verify_source(&mut self, ctx: &egui::Context) {
        if self.three_point_busy() {
            return;
        }
        let Some(view) = self.three_point.view.as_mut() else {
            return;
        };
        view.reset_source();
        view.status = None;
        let media = view.scope.media.clone();
        let fps = view.scope.fps;
        self.three_point_spawn(ctx, WorkKind::VerifySource, move |tools, cancel| {
            let proof = Arc::new(SourceProof::verify(&tools, &media, fps, cancel)?);
            let still = proof.read_frame(&tools, 0, cancel)?;
            Ok(Outcome::Source(proof, still))
        });
    }

    fn three_point_schedule_frame(&mut self, ctx: &egui::Context) {
        let Some(view) = self.three_point.view.as_mut() else {
            return;
        };
        view.next_frame = false;
        let Some(proof) = view.proof.clone() else {
            return;
        };
        let ordinal = view.ordinal;
        self.three_point_spawn(ctx, WorkKind::SourceFrame(ordinal), move |tools, cancel| {
            Ok(Outcome::Frame(proof.read_frame(&tools, ordinal, cancel)?))
        });
    }

    fn three_point_check(&mut self, ctx: &egui::Context) {
        if self.three_point_busy() {
            return;
        }
        let current = self.three_point_program();
        let Some(view) = self.three_point.view.as_mut() else {
            return;
        };
        let (Some(proof), Some(point)) = (view.proof.clone(), view.program.clone()) else {
            return;
        };
        if current.as_ref() != Some(&point) {
            view.clear_program();
            view.fail(if view.mode.paired() {
                "Текущий кадр Program A не совпадает. Заново зафиксируйте синхропару A/B."
            } else {
                "Текущий кадр Program не совпадает. Снова возьмите Program IN."
            });
            return;
        }
        let angle_sync = view.angle_sync.clone();
        let bounds = view.marks.range(proof.frame_count());
        if view.mode != Mode::Align && bounds.is_none() {
            view.fail("Укажите обе точки источника: IN должен быть раньше OUT.");
            return;
        }
        view.invalidate_check();
        view.status = None;
        let plan = match Plan::build(
            view.mode,
            &self.cut,
            &point,
            &view.scope.media,
            bounds,
            angle_sync.as_ref().map(|sync| sync.source_frame),
        ) {
            Ok(plan) => plan,
            Err(error) => {
                view.fail(format!("{}: {error:#}", view.mode.refused()));
                return;
            }
        };
        let mut candidate = self.cut.clone();
        self.three_point_spawn(ctx, WorkKind::Check, move |tools, cancel| {
            if let Some(sync) = &angle_sync {
                sync.target_original
                    .revalidate()
                    .context("Оригинал A изменился после фиксации синхропары")?;
            }
            let edit = plan.verify(&tools, proof, &point, cancel)?;
            if cancel.load(Ordering::Acquire) {
                bail!("Проверка отменена.");
            }
            // Exercise the same atomic model on a detached, exact candidate.
            edit.apply(&mut candidate)?;
            ensure_repair_fixed_point(&candidate)?;
            let still = edit.read_in(&tools, cancel)?;
            edit.revalidate()?;
            if let Some(sync) = &angle_sync {
                sync.target_original
                    .revalidate()
                    .context("Оригинал A изменился при проверке синхропары")?;
            }
            if cancel.load(Ordering::Acquire) {
                bail!("Проверка отменена.");
            }
            Ok(Outcome::Checked(Box::new(Checked { edit, point }), still))
        });
    }

    fn three_point_apply(&mut self) {
        if self.three_point_busy() || !self.three_point_allowed() {
            return;
        }
        let current = self.three_point_program();
        let Some(view) = self.three_point.view.as_mut() else {
            return;
        };
        let angle_sync = view.angle_sync.clone();
        let Some(checked) = view.checked.take() else {
            return;
        };
        let bounds = view.marks.range(checked.edit.source().frame_count());
        if view.mode != Mode::Align && bounds.is_none() {
            view.fail("Точки источника изменились. Проверьте диапазон снова.");
            return;
        }
        let reconstructed = Plan::build(
            view.mode,
            &self.cut,
            &checked.point,
            &view.scope.media,
            bounds,
            angle_sync.as_ref().map(|sync| sync.source_frame),
        );
        if current.as_ref() != Some(&checked.point)
            || !reconstructed
                .as_ref()
                .is_ok_and(|fresh| checked.edit.matches(fresh))
        {
            view.fail("Проверка устарела. Проверьте точки и выполните проверку заново.");
            return;
        }
        let rev_before = self.rev;
        let changed = self.mutate(|timeline| {
            let output = checked.edit.apply(timeline)?;
            // Ordinary Studio repair must not change anything beyond the verified candidate.
            ensure_repair_fixed_point(timeline)?;
            if let Some(sync) = &angle_sync {
                sync.target_original
                    .revalidate()
                    .context("Оригинал A изменился после фиксации синхропары")?;
            }
            Ok(output)
        });
        if let Some(outcome) = changed {
            let (id, message) = match outcome {
                Applied::Overwrite(outcome) => (
                    outcome.replacement_id,
                    format!(
                        "Заменено в V1: #{} · вставка #{} · #{}. Отмена: Ctrl+Z.",
                        outcome.left_id, outcome.replacement_id, outcome.right_id
                    ),
                ),
                Applied::Angle(outcome) => (
                    outcome.replacement_id,
                    format!(
                        "Ракурс B в V1: #{} · #{} · #{}. Звук A1 сохранён. Отмена: Ctrl+Z.",
                        outcome.left_id, outcome.replacement_id, outcome.right_id
                    ),
                ),
                Applied::Align(id) => (
                    id,
                    if self.rev == rev_before {
                        "Эта синхропара и кадры B уже применены. Монтаж не изменён.".into()
                    } else {
                        "Ракурс B настроен. Окно Program и звук A1 не изменены. Отмена: Ctrl+Z."
                            .into()
                    },
                ),
                Applied::Insert(outcome) => (
                    outcome.inserted_id,
                    format!(
                        "Вставка #{} в V1; следующие клипы сдвинуты. Отмена: Ctrl+Z.",
                        outcome.inserted_id
                    ),
                ),
            };
            self.select(Selection::Video(id));
            self.three_point_close();
            self.note(message);
        } else if let Some(view) = self.three_point.view.as_mut() {
            view.fail(format!("Монтаж не изменён: {}", self.note.0));
        }
    }

    fn three_point_capture_angle(&mut self) {
        let Some(mode) = self
            .three_point
            .view
            .as_ref()
            .map(|view| view.mode)
            .filter(|mode| mode.paired())
        else {
            return;
        };
        if !self.three_point_mode_allowed(mode) || self.three_point_busy() {
            return;
        }
        let current = self.three_point_program();
        let result = (|| {
            let view = self
                .three_point
                .view
                .as_ref()
                .filter(|view| view.mode == mode)
                .context("Откройте режим двух ракурсов.")?;
            let point = current.context(
                "Поставьте Program на паузу и дождитесь фактически показанного кадра A.",
            )?;
            let source_frame = view
                .accepted_source_frame()
                .context("Дождитесь фактически показанного физического кадра B.")?;
            let proof = view
                .proof
                .as_ref()
                .context("Сначала проверьте оригинал B.")?;
            anyhow::ensure!(source_frame < proof.frame_count(), "Кадр B не подтверждён.");
            proof
                .revalidate(&view.scope.media)
                .context("Оригинал B изменился; проверьте его заново.")?;
            let target = if mode == Mode::Align {
                angle_alignment::source_for_anchor(&self.cut, point.target, point.frame)
                    .context("Оставьте B выбранным, но покажите в Program кадр из сохранившегося A вне окна B.")?
            } else {
                angle_target(&self.cut, point.target, point.frame).context(
                    "Показанный кадр Program должен находиться внутри выбранного клипа A на Native V1.",
                )?
            };
            let bake = self
                .program_draft()
                .filter(|draft| draft.rev == point.rev && draft.media.path == point.bake)
                .context("Дождитесь нового проверенного кадра Program.")?;
            let target_original = bake.angle_bake_sources.original(&target.path)?;
            Ok::<_, anyhow::Error>((
                point,
                AngleSync {
                    source_frame,
                    target_original,
                },
            ))
        })();
        let Some(view) = self
            .three_point
            .view
            .as_mut()
            .filter(|view| view.mode == mode)
        else {
            return;
        };
        view.invalidate_check();
        view.forget_rev = None;
        match result {
            Ok((point, sync)) => {
                view.program = Some(point);
                view.angle_sync = Some(sync);
                view.status = None;
            }
            Err(error) => {
                view.clear_program();
                view.fail(format!("Синхропара не зафиксирована: {error:#}"));
            }
        }
    }

    fn three_point_forget_alignment(&mut self, action: Action) {
        if self.three_point_busy() || !self.three_point_mode_allowed(Mode::Align) {
            return;
        }
        let Some(view) = self
            .three_point
            .view
            .as_mut()
            .filter(|view| view.mode == Mode::Align)
        else {
            return;
        };
        if action == Action::CancelForget {
            view.forget_rev = None;
            return;
        }
        let Some(middle) = align_middle(&self.cut, self.choice, &view.scope.media) else {
            return;
        };
        if !self
            .cut
            .angle_alignment()
            .is_some_and(|binding| binding.middle_id() == middle)
            || view.checked.is_some()
        {
            return;
        }
        if action == Action::AskForget {
            view.forget_rev = Some(self.rev);
            return;
        }
        if view.forget_rev.take() != Some(self.rev) {
            return;
        }
        if self.mutate(|timeline| {
            let removed = angle_alignment::clear(timeline, middle)?;
            ensure_repair_fixed_point(timeline)?;
            Ok(removed)
        }) == Some(true)
        {
            self.three_point_close();
            self.note("Синхропара забыта. Нарезка и звук не изменены. Отмена: Ctrl+Z.");
        }
    }

    fn three_point_action(&mut self, ctx: &egui::Context, action: Action) {
        if action == Action::Close {
            self.three_point_close();
            return;
        }
        self.three_point_sync();
        if self.three_point.view.is_none() {
            return;
        }
        if let Action::Mode(mode) = action {
            if self.three_point_mode_allowed(mode)
                && (mode != Mode::Align
                    || self.three_point.view.as_ref().is_some_and(|view| {
                        self.three_point_alignment_entry_refusal(&view.scope.media)
                            .is_none()
                    }))
            {
                self.three_point_set_mode(mode);
            }
            ctx.request_repaint();
            return;
        }
        if self
            .three_point
            .view
            .as_ref()
            .is_some_and(|view| view.mode.paired())
            && ctx.input(|i| i.viewport().close_requested())
        {
            self.three_point_close();
            return;
        }
        if matches!(
            action,
            Action::AskForget | Action::ConfirmForget | Action::CancelForget
        ) {
            self.three_point_forget_alignment(action);
            ctx.request_repaint();
            return;
        }
        if action == Action::AngleSync {
            self.three_point_capture_angle();
            ctx.request_repaint();
            return;
        }
        if action == Action::RejectPreview {
            if let Some(view) = self.three_point.view.as_mut() {
                view.invalidate_check();
                view.set_status("Просмотр отклонён. Монтаж не изменён.");
            }
            ctx.request_repaint();
            return;
        }
        if let Action::GoToSeam(frame) = action {
            if self
                .three_point
                .view
                .as_ref()
                .is_some_and(|view| view.mode == Mode::Insert)
                && insert_seam(&self.cut, self.choice) == Ok(frame)
            {
                if let Some(clock) = self
                    .program_draft()
                    .map(|draft| draft.clock)
                    .filter(|clock| frame < clock.frames())
                {
                    self.seek(clock.ms_for_frame(frame));
                    self.three_point_sync();
                    ctx.request_repaint();
                }
            }
            return;
        }
        if action == Action::Stop {
            self.three_point.cancel();
            if let Some(view) = self.three_point.view.as_mut() {
                view.invalidate_check();
                view.next_frame = false;
                view.set_status("Проверка отменена. Монтаж не изменён.");
            }
            return;
        }
        if action == Action::Verify {
            self.three_point_verify_source(ctx);
            return;
        }
        if action == Action::Check {
            self.three_point_check(ctx);
            return;
        }
        if action == Action::Apply {
            self.three_point_apply();
            return;
        }
        let program = (action == Action::ProgramIn)
            .then(|| self.three_point_program())
            .flatten();
        let Some(view) = self.three_point.view.as_mut() else {
            return;
        };
        if view.mode == Mode::Insert
            && program
                .as_ref()
                .is_some_and(|point| insert_seam(&self.cut, self.choice) != Ok(point.frame))
        {
            view.fail("Дождитесь показанного Program кадра на точном стыке перед правым V1.");
            return;
        }
        let Some(proof) = view.proof.as_ref() else {
            return;
        };
        let count = proof.frame_count();
        match action {
            Action::Frame(frame) if frame < count => {
                if frame != view.ordinal || view.accepted_source_frame().is_none() {
                    if view.mode == Mode::Align {
                        view.clear_program();
                    }
                    view.ordinal = frame;
                    view.still = None;
                    view.invalidate_check();
                    view.next_frame = true;
                    view.status = None;
                    self.three_point.cancel();
                    if !self.three_point_busy() {
                        self.three_point_schedule_frame(ctx);
                    }
                }
            }
            Action::SourceIn | Action::SourceOut | Action::SourceEof
                if view.mode != Mode::Align =>
            {
                let value = if action == Action::SourceEof {
                    Some(count)
                } else {
                    view.accepted_source_frame()
                };
                if let Some(value) = value {
                    let old = view.marks;
                    if action == Action::SourceIn {
                        view.marks.input = Some(value);
                    } else {
                        view.marks.output = Some(value);
                    }
                    if view.marks != old {
                        let cancel_check = self
                            .three_point
                            .worker
                            .as_ref()
                            .is_some_and(|worker| worker.kind == WorkKind::Check);
                        // Do not discard an unrelated read of an adjacent source frame (EOF may
                        // be set while its pixels are pending).
                        if cancel_check {
                            view.invalidate_check();
                        } else {
                            view.checked = None;
                        }
                        view.status = None;
                        if cancel_check {
                            self.three_point.cancel();
                        }
                    }
                }
            }
            Action::ProgramIn if !view.mode.paired() => {
                if let Some(program) = program {
                    if view.program.as_ref() != Some(&program) {
                        let cancel_check = self
                            .three_point
                            .worker
                            .as_ref()
                            .is_some_and(|worker| worker.kind == WorkKind::Check);
                        if cancel_check {
                            view.invalidate_check();
                        } else {
                            view.checked = None;
                        }
                        view.program = Some(program);
                        view.status = None;
                        if cancel_check {
                            self.three_point.cancel();
                        }
                    }
                }
            }
            _ => {}
        }
        ctx.request_repaint();
    }

    pub(super) fn three_point_window(&mut self, ctx: &egui::Context) {
        self.three_point_sync();
        let Some(view) = self.three_point.view.as_ref() else {
            return;
        };
        let current = self.three_point_program();
        let selected = match self.choice {
            Some(Selection::Video(id)) => self.cut.base.clips.iter().find(|clip| clip.id == id),
            _ => None,
        };
        let worker = self.three_point.worker.as_ref();
        let insert = view.mode == Mode::Insert;
        let angle = view.mode == Mode::Angle;
        let align = view.mode == Mode::Align;
        let align_entry = self.three_point_alignment_entry_refusal(&view.scope.media);
        let saved_alignment = self
            .cut
            .angle_alignment()
            .filter(|binding| align && selected.is_some_and(|clip| clip.id == binding.middle_id()));
        let forgotten_question = saved_alignment.is_some() && view.forget_rev == Some(self.rev);
        let seam = insert_seam(&self.cut, self.choice);
        let ready_insert = view
            .checked
            .as_ref()
            .and_then(|checked| match &checked.edit {
                CheckedEdit::Insert { plan, .. } => Some(plan),
                _ => None,
            });
        let ready_angle = angle
            .then(|| {
                view.checked
                    .as_ref()
                    .and_then(|checked| match &checked.edit {
                        CheckedEdit::Overwrite { plan, .. } if plan.angle_anchors().is_some() => {
                            Some(plan)
                        }
                        _ => None,
                    })
            })
            .flatten();
        let ready_align = align
            .then(|| {
                view.checked
                    .as_ref()
                    .and_then(|checked| match &checked.edit {
                        CheckedEdit::Align { review, .. } => Some(review.plan()),
                        _ => None,
                    })
            })
            .flatten();
        let capture_ready = current.as_ref().is_some_and(|point| {
            (!insert || seam == Ok(point.frame))
                && (!angle || angle_target(&self.cut, point.target, point.frame).is_some())
                && (!align || (align_entry.is_none() && is_surviving_a(&self.cut, point.frame)))
        });
        let can_go_to_seam = seam.ok().is_some_and(|frame| {
            self.program_draft()
                .is_some_and(|draft| frame < draft.clock.frames())
        });
        let screen = ctx.screen_rect();
        let width = (screen.width() * 0.41).clamp(360.0, 526.0);
        let height = (screen.height() - design::layout(screen.size()).timeline_height - 125.0)
            .clamp(166.0, 350.0);
        let mut open = true;
        let action = egui::Window::new(view.mode.title())
            .id(egui::Id::new("kadrs54.overwrite"))
            .default_pos(egui::pos2((screen.right() - width - 18.0).max(screen.left()), screen.top() + 55.0))
            .default_width(width)
            .min_width(344.0_f32.min(width))
            .max_width(width + 8.0)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.set_width(width - 4.0);
                let mut action = None;
                ui.horizontal_wrapped(|ui| {
                    if ui.selectable_label(view.mode == Mode::Overwrite, "Замена без сдвига").on_hover_text("Заменяет часть одного V1, длина программы не меняется.").clicked() {
                        action = Some(Action::Mode(Mode::Overwrite));
                    }
                    if ui.selectable_label(insert, "Вставить со сдвигом").on_hover_text("Добавляет исходник на существующем стыке и сдвигает только последующие V1.").clicked() {
                        action = Some(Action::Mode(Mode::Insert));
                    }
                    if ui.selectable_label(angle, "Два ракурса A/B")
                        .on_hover_text("Ручная синхропара и замена изображения внутри V1. Звук берётся только из защищённого A1 ракурса A.").clicked() {
                        action = Some(Action::Mode(Mode::Angle));
                    }
                    if align || align_entry.is_none() {
                        if ui.selectable_label(align, "Настройка A/B")
                            .on_hover_text("Уточнить синхропару готовой нарезки A/B/A, не сдвигая окно B.")
                            .clicked()
                        {
                            action = Some(Action::Mode(Mode::Align));
                        }
                    }
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .id_salt("kadrs54.source-review")
                    .max_height(height)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.add(egui::Label::new(Rich::new(name(&view.scope.media.path)).strong()).truncate())
                            .on_hover_text(view.scope.media.path.display().to_string());
                        draw_source(ui, view, ready_insert.is_none() && ready_angle.is_none() && ready_align.is_none() && height >= 290.0);
                        if let Some(plan) = ready_align {
                            draw_alignment_preview(ui, plan);
                            return;
                        }
                        if let Some(plan) = ready_angle {
                            draw_angle_preview(ui, plan);
                            return;
                        }
                        if let Some(plan) = ready_insert {
                            draw_insert_preview(ui, plan, view.program.as_ref().map(|point| point.target));
                            return;
                        }
                        if let Some(proof) = &view.proof {
                            if let Some(next) = draw_source_controls(ui, view, proof.frame_count()) {
                                if !angle_action_blocks(view.mode, action) {
                                    action = Some(next);
                                }
                            }
                        } else {
                            if ui.add_enabled(worker.is_none() && !angle_action_blocks(view.mode, action), egui::Button::new("Проверить исходник")).clicked() {
                                action = Some(Action::Verify);
                            }
                            if align {
                                ui.weak("Нужен оригинал выбранного B. Для настройки: точные 24/60/120 кадр/с, до 256 МиБ на оригинал.");
                            } else {
                                ui.weak(format!(
                                    "Локальный MP4/MOV с настоящими {} кадр/с. Проверка: до 120 с, 14 400 кадров и 2 ГиБ на файл. Для монтажа нужен другой оригинал.",
                                    view.scope.fps
                                ));
                            }
                        }
                        ui.separator();
                        ui.horizontal_wrapped(|ui| {
                            if let Some(clip) = selected {
                                let role = if insert { "Правый V1" } else if angle { "Ракурс A · V1" } else if align { "Средний ракурс B · V1" } else { "Цель V1" };
                                ui.label(Rich::new(format!("{role}: #{} · {}", clip.id, name(&clip.media.path))).strong());
                            } else if !insert {
                                ui.weak("Выберите существующий клип V1 на таймлайне.");
                            }
                        });
                        if insert {
                            match seam {
                                Ok(frame) => {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(Rich::new(format!("Стык перед правым V1 · кадр #{frame}")).monospace().small());
                                        if ui.add_enabled(can_go_to_seam && !angle_action_blocks(view.mode, action), egui::Button::new("К стыку"))
                                            .on_hover_text("Перейти на точный кадр, не фиксируя Program IN.")
                                            .on_disabled_hover_text("Дождитесь проверенного Program.")
                                            .clicked()
                                        {
                                            action = Some(Action::GoToSeam(frame));
                                        }
                                    });
                                }
                                Err(reason) => { ui.weak(reason); }
                            }
                        }
                        if view.mode.paired() {
                            if align {
                                if let Some(binding) = saved_alignment {
                                    let (a, b) = binding.anchors();
                                    ui.label(Rich::new(format!(
                                        "Сохранённая привязка: Program A #{a} ↔ Source B #{b}"
                                    )).monospace().small());
                                } else {
                                    ui.weak("Сохранённой синхропары нет. Ничего не определяется автоматически.");
                                }
                            }
                            ui.horizontal_wrapped(|ui| {
                                if ui.add_enabled(
                                    action.is_none() && worker.is_none() && capture_ready && view.accepted_source_frame().is_some(),
                                    egui::Button::new("Зафиксировать синхропару A/B"),
                                )
                                    .on_hover_text("Берёт текущий показанный Program на паузе и показанный Source. Эти точки не задают IN и OUT.")
                                    .on_disabled_hover_text(if align {
                                        "Оставьте B выбранным, поставьте Program на A до или после окна B и дождитесь фактических кадров обоих ракурсов."
                                    } else {
                                        "Нужны показанный кадр Program внутри выбранного клипа A и физический кадр источника B."
                                    })
                                    .clicked()
                                {
                                    action = Some(Action::AngleSync);
                                }
                                if let (Some(point), Some(sync)) = (&view.program, &view.angle_sync) {
                                    ui.label(Rich::new(format!("A #{} ↔ B #{}", point.frame, sync.source_frame)).monospace().color(design::MINT));
                                } else if let Some(point) = &current {
                                    ui.weak(format!("Program #{} · синхропара не зафиксирована", point.frame));
                                }
                            });
                            if align {
                                ui.weak("Оставьте B выбранным. Покажите A до или после окна B. Границы окна и защищённый A1 не меняются.");
                            } else {
                                ui.weak("Нужен один отдельный, слышимый и заблокированный A1 из оригинала A; встроенный звук V1 выключен. Для B отдельно отметьте IN и исключённый OUT.");
                            }
                            return;
                        }
                        ui.horizontal_wrapped(|ui| {
                            if !angle_action_blocks(view.mode, action) && ui.add_enabled(capture_ready && view.proof.is_some(), egui::Button::new("Взять кадр Program для IN"))
                                .on_disabled_hover_text(if insert {
                                    "Выберите правый V1, перейдите на его стык и дождитесь фактически показанного кадра в окне Program."
                                } else {
                                    "Выберите цель V1, остановите воспроизведение и дождитесь фактически показанного кадра в окне Program."
                                })
                                .clicked()
                            {
                                action = Some(Action::ProgramIn);
                            }
                            match (&view.program, &current) {
                                (Some(point), _) => {
                                    ui.label(Rich::new(format!("Program IN #{}", point.frame)).monospace().color(design::MINT));
                                }
                                (None, Some(point)) => {
                                    ui.label(Rich::new(format!("Показан кадр #{}", point.frame)).small().monospace());
                                }
                                (None, None) => { ui.weak("Нужен показанный кадр Program."); }
                            }
                        });
                        if let Some(CheckedEdit::Overwrite { plan, .. }) = view.checked.as_ref().map(|checked| &checked.edit) {
                            draw_overwrite_preview(ui, plan);
                        } else if insert {
                            ui.weak("Только обычный V1: без эффектов, отдельных аудиоклипов, направляющих и визуальных слоёв.");
                        } else {
                            ui.weak("Только внутри обычного V1. Отдельный звук и направляющие не сдвигаются. Наложения, титры, 3D и Impact пока вне режима.");
                        }
                    });
                ui.separator();
                if let Some(worker) = worker {
                    let state = if worker.cancel.load(Ordering::Acquire) {
                        "Останавливается"
                    } else {
                        match worker.kind {
                            WorkKind::VerifySource => "Проверка исходника",
                            WorkKind::SourceFrame(_) => "Чтение кадра источника",
                            WorkKind::Check if insert => "Проверка исходника, обоих соседей и стыка",
                            WorkKind::Check => "Проверка двух исходников и границ",
                        }
                    };
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.small(format!("{state} · {} с", worker.started.elapsed().as_secs()));
                    });
                } else if let Some((text, error)) = &view.status {
                    ui.add(egui::Label::new(Rich::new(text).small().color(if *error { C::LIGHT_RED } else { design::MINT })).truncate()).on_hover_text(text);
                } else {
                    ui.small(if view.checked.is_some() { "Проверено. Монтаж пока не изменён." } else { "Источник и Program независимы. Кадры считаются с нуля." });
                }
                let check_enabled = worker.is_none()
                    && !forgotten_question
                    && (!view.mode.paired() || view.angle_sync.is_some())
                    && view.program.as_ref().is_some_and(|point| current.as_ref() == Some(point))
                    && view.proof.as_ref().is_some_and(|proof| align || view.marks.range(proof.frame_count()).is_some());
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(!angle_action_blocks(view.mode, action) && check_enabled && view.checked.is_none(), egui::Button::new(view.mode.check_label()))
                        .on_disabled_hover_text(view.mode.match_help())
                        .clicked()
                    {
                        action = Some(Action::Check);
                    }
                    if ui.add_enabled(!angle_action_blocks(view.mode, action) && worker.is_none() && view.checked.is_some(), egui::Button::new(view.mode.apply_label()).fill(design::MINT_DARK))
                        .on_disabled_hover_text("Сначала проверьте диапазон. Это одна отменяемая правка.")
                        .clicked()
                    {
                        action = Some(Action::Apply);
                    }
                    if (ready_insert.is_some() || ready_angle.is_some() || ready_align.is_some()) && ui.button("Отклонить просмотр").on_hover_text("Сбросить проверенный план, не меняя монтаж или заданные точки.").clicked() {
                        action = Some(Action::RejectPreview);
                    }
                    if worker.is_some_and(|worker| !worker.cancel.load(Ordering::Acquire)) && ui.button("Остановить").clicked() {
                        action = Some(Action::Stop);
                    }
                    if ui.button("Отмена").clicked() {
                        action = Some(Action::Close);
                    }
                });
                if align && saved_alignment.is_some() && view.checked.is_none() {
                    if forgotten_question {
                        ui.weak("Удалится только сохранённая привязка. Нарезка и звук не изменятся.");
                        ui.horizontal_wrapped(|ui| {
                            if ui.add_enabled(action.is_none() && worker.is_none(), egui::Button::new("Забыть привязку"))
                                .clicked()
                            {
                                action = Some(Action::ConfirmForget);
                            }
                            if ui.add_enabled(action.is_none(), egui::Button::new("Оставить привязку")).clicked() {
                                action = Some(Action::CancelForget);
                            }
                        });
                    } else if ui.add_enabled(action.is_none() && worker.is_none(), egui::Button::new("Забыть синхропару…"))
                        .on_hover_text("Снять сохранённую привязку, оставив текущие кадры и звук как есть.")
                        .clicked()
                    {
                        action = Some(Action::AskForget);
                    }
                }
                action
            })
            .and_then(|response| response.inner)
            .flatten();
        if !open || (view.mode.paired() && ctx.input(|input| input.viewport().close_requested())) {
            self.three_point_close();
        } else if let Some(action) = action {
            self.three_point_action(ctx, action);
        }
    }
}

/// Do not let a coalesced request publish an existing view after the user
/// touched the new angle mode, a source position, or another staged control.
/// Legacy Insert/Overwrite input precedence stays unchanged outside paired modes.
fn angle_action_blocks(mode: Mode, staged: Option<Action>) -> bool {
    staged.is_some()
        && (mode.paired() || matches!(staged, Some(Action::Mode(picked)) if picked.paired()))
}

/// Cheap entry gate only. Review and capture use the library's stronger
/// structural, clock and physical checks; this check does no I/O.
fn align_middle(cut: &Timeline, choice: Option<Selection>, media: &Media) -> Option<u64> {
    let [left, middle, right] = cut.base.clips.as_slice() else {
        return None;
    };
    let [native_left, native_middle, native_right] = cut.native_v1.as_ref()?.clips.as_slice()
    else {
        return None;
    };
    let a = left.media.path.as_os_str();
    let b = middle.media.path.as_os_str();
    (matches!(choice, Some(Selection::Video(id)) if id == middle.id)
        && native_left.id == left.id
        && native_middle.id == middle.id
        && native_right.id == right.id
        && b == media.path.as_os_str()
        && a == right.media.path.as_os_str()
        && a != b)
        .then_some(middle.id)
}

fn is_surviving_a(cut: &Timeline, frame: u64) -> bool {
    cut.native_v1
        .as_ref()
        .and_then(|native| native.spans().ok())
        .is_some_and(|spans| {
            let [left, _, right] = spans.as_slice() else {
                return false;
            };
            (left.start..left.end).contains(&frame) || (right.start..right.end).contains(&frame)
        })
}

fn angle_target(cut: &Timeline, target: u64, frame: u64) -> Option<&Media> {
    let span = cut
        .native_v1
        .as_ref()?
        .spans()
        .ok()?
        .into_iter()
        .find(|span| span.id == target)?;
    if !(span.start..span.end).contains(&frame) {
        return None;
    }
    cut.base
        .clips
        .iter()
        .find(|clip| clip.id == target)
        .map(|clip| &clip.media)
}

fn contiguous_insert_frame(
    left_end: Option<u64>,
    right_start: u64,
) -> std::result::Result<u64, &'static str> {
    match left_end {
        None => Err("Выберите правый V1 не на первом клипе: нужен существующий стык."),
        Some(end) if end == right_start => Ok(right_start),
        Some(_) => {
            Err("Перед выбранным правым V1 есть разрыв. Вставка требует стык без промежутка.")
        }
    }
}

fn insert_seam(
    cut: &Timeline,
    chosen: Option<Selection>,
) -> std::result::Result<u64, &'static str> {
    let Some(Selection::Video(id)) = chosen else {
        return Err("Выберите на таймлайне правый клип V1 на нужном стыке.");
    };
    let spans = cut
        .native_v1
        .as_ref()
        .and_then(|native| native.spans().ok())
        .ok_or("Нужна точная шкала Native V1.")?;
    let Some(index) = spans.iter().position(|span| span.id == id) else {
        return Err("Выберите существующий правый клип V1.");
    };
    let left_end = index.checked_sub(1).map(|i| spans[i].end);
    contiguous_insert_frame(left_end, spans[index].start)
}

fn ensure_repair_fixed_point(candidate: &Timeline) -> Result<()> {
    let mut repaired = candidate.clone();
    repaired.repair_tracks_fx();
    repaired.repair_transitions();
    if repaired != *candidate {
        bail!("Текущий проект требует дополнительных изменений вне проверенной замены.");
    }
    Ok(())
}

fn source_image(ctx: &egui::Context, frame: SourceStill, expected: u64) -> Result<SourceImage> {
    let (width, height) = (frame.width as usize, frame.height as usize);
    if frame.ordinal != expected
        || !(1..=960).contains(&width)
        || !(1..=540).contains(&height)
        || frame.tb_num == 0
        || frame.tb_den == 0
        || frame.rgb.len() != width * height * 3
    {
        bail!("Нельзя показать кадр: изображение не совпадает с проверенным номером или форматом.");
    }
    let pixels = egui::ColorImage::from_rgb([width, height], &frame.rgb);
    Ok(SourceImage {
        frame: frame.ordinal,
        pts: frame.pts,
        tb_num: frame.tb_num,
        tb_den: frame.tb_den,
        texture: ctx.load_texture("kadrs54.source-still", pixels, egui::TextureOptions::LINEAR),
    })
}

fn draw_source(ui: &mut egui::Ui, view: &View, tall: bool) {
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), if tall { 143.0 } else { 96.0 }),
        Sense::hover(),
    );
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, design::RADIUS, design::MONITOR);
    if let Some(image) = &view.still {
        let size = image.texture.size_vec2();
        let scale = (rect.width() / size.x).min(rect.height() / size.y);
        painter.image(
            image.texture.id(),
            Rect::from_center_size(rect.center(), size * scale),
            Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            C::WHITE,
        );
    } else {
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            "Кадр источника ещё не подтверждён",
            FontId::proportional(12.0),
            design::MUTED,
        );
    }
    // Keep sibling widget IDs and geometry stable when a decoded still arrives
    // while the ordinal field has focus.
    let timing = view.still.as_ref().map_or_else(
        || "PTS ещё не показан".to_owned(),
        |still| {
            format!(
                "Кадр #{} · PTS {} · таймбаза {}/{} с",
                still.frame, still.pts, still.tb_num, still.tb_den
            )
        },
    );
    ui.add(egui::Label::new(Rich::new(timing).monospace().small()).truncate());
}

fn draw_source_controls(ui: &mut egui::Ui, view: &View, count: u64) -> Option<Action> {
    let last = count.checked_sub(1)?;
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        let mut ordinal = view.ordinal;
        ui.label("Кадр источника");
        ui.add(
            egui::DragValue::new(&mut ordinal)
                .range(0..=last)
                .speed(1.0)
                .update_while_editing(false),
        )
        .on_hover_text("Введите номер целиком и нажмите Enter.");
        // The text-edit response can change before the numeric value commits.
        if ordinal != view.ordinal {
            action = Some(Action::Frame(ordinal));
        }
        if ui
            .add_enabled(ordinal > 0, egui::Button::new("Назад"))
            .clicked()
        {
            action = Some(Action::Frame(ordinal.saturating_sub(1)));
        }
        if ui
            .add_enabled(ordinal < last, egui::Button::new("Вперёд"))
            .clicked()
        {
            action = Some(Action::Frame((ordinal + 1).min(last)));
        }
        if ui.button("Последний").clicked() {
            action = Some(Action::Frame(last));
        }
        if ui
            .small_button("Показать")
            .on_hover_text("Прочитать выбранный физический кадр заново, если он ещё не показан.")
            .clicked()
        {
            action = Some(Action::Frame(ordinal));
        }
        ui.weak(format!("{count} подтверждено"));
    });
    if view.mode == Mode::Align {
        return action;
    }
    let angle = view.mode == Mode::Angle;
    let accepted =
        view.accepted_source_frame().is_some() && !angle_action_blocks(view.mode, action);
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                accepted,
                egui::Button::new(if angle { "B IN" } else { "Источник IN" }),
            )
            .clicked()
        {
            action = Some(Action::SourceIn);
        }
        if ui
            .add_enabled(
                accepted && !angle_action_blocks(view.mode, action),
                egui::Button::new(if angle {
                    "B OUT"
                } else {
                    "Источник OUT"
                }),
            )
            .on_hover_text("Показанный кадр станет первым исключённым.")
            .clicked()
        {
            action = Some(Action::SourceOut);
        }
        if ui
            .add_enabled(
                !angle_action_blocks(view.mode, action),
                egui::Button::new("OUT = конец источника"),
            )
            .on_hover_text("Первый исключённый номер сразу после доказанного последнего кадра.")
            .clicked()
        {
            action = Some(Action::SourceEof);
        }
    });
    let name = |bound: Option<u64>| bound.map_or_else(|| "—".into(), |n| format!("#{n}"));
    let bad = view.marks.input.is_some()
        && view.marks.output.is_some()
        && view.marks.range(count).is_none();
    ui.label(
        Rich::new(format!(
            "IN {}   OUT {}{}   · OUT не входит",
            name(view.marks.input),
            name(view.marks.output),
            if view.marks.output == Some(count) {
                " (EOF)"
            } else {
                ""
            },
        ))
        .monospace()
        .small()
        .color(if bad { C::LIGHT_RED } else { design::MINT }),
    );
    action
}

fn draw_overwrite_preview(ui: &mut egui::Ui, plan: &OverwritePlan) {
    let (src, program, target) = (
        plan.source_range(),
        plan.program_range(),
        plan.target_range(),
    );
    let count = program.end - program.start;
    ui.add_space(3.0);
    ui.label(
        Rich::new("Предпросмотр замены · показан кадр Source IN")
            .strong()
            .color(design::MINT),
    );
    ui.label(
        Rich::new(format!(
            "Источник [{}, {})  →  Program [{}, {})  ·  {} кадр. / {} кадр/с",
            src.start,
            src.end,
            program.start,
            program.end,
            count,
            plan.fps(),
        ))
        .monospace()
        .small(),
    );
    ui.label(
        Rich::new(format!(
            "Сохраняются [{}, {}) и [{}, {}). Соседи и отдельные дорожки без сдвига.",
            target.start, program.start, program.end, target.end,
        ))
        .small(),
    );
    ui.label(
        Rich::new(if plan.incoming_media().has_audio {
            "Внутри замены звучит встроенный звук нового источника (1×, усиление 1)."
        } else {
            "Внутри замены вместо встроенного звука — тишина; отдельные дорожки звучат как раньше."
        })
        .small(),
    );
}

fn draw_angle_preview(ui: &mut egui::Ui, plan: &OverwritePlan) {
    let Some((a, b)) = plan.angle_anchors() else {
        return;
    };
    let (source, program, target) = (
        plan.source_range(),
        plan.program_range(),
        plan.target_range(),
    );
    ui.label(
        Rich::new("Проверено · показан физический кадр B IN")
            .strong()
            .color(design::MINT),
    );
    ui.label(
        Rich::new(format!("Синхропара: Program A #{a} ↔ Source B #{b}"))
            .monospace()
            .small(),
    );
    ui.label(
        Rich::new(format!(
            "Source B [{}, {}) → Program [{}, {}) · {} кадр/с",
            source.start,
            source.end,
            program.start,
            program.end,
            plan.fps()
        ))
        .monospace()
        .small(),
    );
    ui.label(
        Rich::new(format!(
            "Ракурс A остаётся в [{}, {}) и [{}, {}). OUT не входит. Сдвига нет.",
            target.start, program.start, program.end, target.end
        ))
        .small(),
    );
    ui.label(
        Rich::new(format!(
            "A1: {} · защищённый мастер без изменений. Звук B не используется.",
            name(&plan.target_media().path)
        ))
        .small(),
    );
}

fn draw_alignment_preview(ui: &mut egui::Ui, plan: &AlignPlan) {
    let (a, b) = plan.anchors();
    let (old, new, program) = (
        plan.old_source_range(),
        plan.source_range(),
        plan.program_range(),
    );
    ui.label(
        Rich::new("Проверено · показан новый кадр B IN")
            .strong()
            .color(design::MINT),
    );
    ui.label(
        Rich::new(format!("Синхропара: Program A #{a} ↔ Source B #{b}"))
            .monospace()
            .small(),
    );
    ui.label(
        Rich::new(format!(
            "Source B: [{}, {}) → [{}, {}) · OUT не входит",
            old.start, old.end, new.start, new.end,
        ))
        .monospace()
        .small(),
    );
    ui.label(
        Rich::new(format!(
            "Program [{}, {}) остаётся на месте. Соседние A не меняются.",
            program.start, program.end,
        ))
        .small(),
    );
    ui.label(
        Rich::new(format!(
            "A1: {} · защищённый мастер без изменений. Звук B не используется.",
            name(&plan.a_media().path),
        ))
        .small(),
    );
}

fn draw_insert_preview(ui: &mut egui::Ui, plan: &InsertPlan, right_id: Option<u64>) {
    let source = plan.source_range();
    let program = plan.program_range();
    let length = program.end - program.start;
    ui.label(
        Rich::new("Предпросмотр вставки · показан кадр Source IN")
            .strong()
            .color(design::MINT),
    );
    ui.label(
        Rich::new(format!(
            "Источник [{}, {})  →  Program [{}, {}) · {} кадр/с",
            source.start,
            source.end,
            program.start,
            program.end,
            plan.fps()
        ))
        .monospace()
        .small(),
    );
    ui.label(
        Rich::new(format!(
            "Длина программы: {} → {} кадр. (+{}). Слева от стыка без сдвига.",
            plan.program_end_before(),
            plan.program_end_after(),
            length
        ))
        .strong()
        .small(),
    );
    ui.label(
        Rich::new(if plan.incoming_media().has_audio {
            "Вставка: встроенный звук нового источника (1×, усиление 1)."
        } else {
            "Вставка: тишина, у нового источника нет встроенного звука."
        })
        .small(),
    );
    ui.separator();
    ui.label(
        Rich::new(format!(
            "Сдвинутся на +{length} кадр. · {} клип.",
            plan.shifted().len()
        ))
        .strong()
        .small(),
    );
    for shift in plan.shifted() {
        ui.label(
            Rich::new(format!(
                "#{}  [{}, {}) → [{}, {}){}",
                shift.id,
                shift.before.start,
                shift.before.end,
                shift.after.start,
                shift.after.end,
                if right_id == Some(shift.id) {
                    "   правый V1"
                } else {
                    ""
                },
            ))
            .monospace()
            .small(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_needs_a_real_nonfirst_gapless_seam() {
        assert!(contiguous_insert_frame(None, 0).is_err());
        assert!(contiguous_insert_frame(Some(11), 12).is_err());
        assert!(contiguous_insert_frame(Some(13), 12).is_err());
        assert_eq!(contiguous_insert_frame(Some(12), 12), Ok(12));
        assert_ne!(Mode::Insert.apply_label(), Mode::Overwrite.apply_label());
        assert_ne!(Mode::Angle.apply_label(), Mode::Overwrite.apply_label());
        assert_ne!(Mode::Angle.apply_label(), Mode::Insert.apply_label());
    }

    #[test]
    fn only_a_displayed_physical_ordinal_can_mark_source() {
        assert_eq!(accepted_source_frame(0, None), None);
        assert_eq!(accepted_source_frame(4, Some(3)), None);
        assert_eq!(accepted_source_frame(4, Some(4)), Some(4));
    }

    #[test]
    fn overwrite_source_bounds_are_half_open_and_allow_proven_eof() {
        let mark = |input, output| SourceMarks { input, output }.range(108);
        assert_eq!(mark(Some(107), Some(108)), Some((107, 108)));
        assert_eq!(mark(Some(107), Some(109)), None);
        assert_eq!(mark(Some(17), Some(17)), None);
        assert_eq!(mark(Some(17), Some(16)), None);
        assert_eq!(mark(Some(17), None), None);
    }

    #[cfg(unix)]
    #[test]
    fn angle_pair_cannot_refresh_an_original_replaced_since_the_displayed_bake() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("A.mov");
        let replacement = dir.path().join("replacement.mov");
        let identical = b"same bytes, another inode";
        std::fs::write(&path, identical)?;
        std::fs::write(&replacement, identical)?;
        let modified = std::fs::metadata(&path)?.modified()?;
        std::fs::File::options()
            .write(true)
            .open(&replacement)?
            .set_times(std::fs::FileTimes::new().set_modified(modified))?;
        let mut cut = Timeline::default();
        cut.base.fps = 24;
        cut.append_video(Media {
            path: path.clone(),
            duration_ms: 1000,
            has_audio: false,
        })?;
        cut.append_video(Media {
            path: path.clone(),
            duration_ms: 1000,
            has_audio: false,
        })?;
        assert!(AngleBakeSources::capture(&cut).original(&path).is_err());
        cut.native_v1 = Some(kadrs::native_v1::NativeV1::from_legacy(&cut)?);
        let mut displayed = AngleBakeSources::capture(&cut);
        displayed.retain_live();
        assert_eq!(displayed.0.len(), 1);
        let at_render = displayed.original(&path)?;
        std::fs::rename(&replacement, &path)?;
        assert_eq!(std::fs::read(&path)?.as_slice(), identical);
        assert_eq!(std::fs::metadata(&path)?.modified()?, modified);
        assert!(displayed.original(&path).is_err());
        assert!(at_render.revalidate().is_err());
        displayed.retain_live();
        assert!(displayed.0.is_empty());
        // A new bake can witness the now-present original. It cannot
        // repair or reauthorize the previously shown copy of Program.
        let mut new_bake = AngleBakeSources::capture(&cut);
        new_bake.retain_live();
        assert!(new_bake.original(&path).is_ok());
        assert!(displayed.original(&path).is_err());
        Ok(())
    }

    #[test]
    fn tune_angle_requires_selected_middle_and_recognizes_only_surviving_a_frames() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let media = |name: &str| Media {
            path: directory.path().join(name),
            duration_ms: 1000,
            has_audio: false,
        };
        let a = media("original-a.mov");
        let b = media("original-b.mov");
        let mut cut = Timeline::default();
        cut.base.fps = 24;
        let left = cut.append_video(a.clone())?;
        let middle = cut.append_video(b.clone())?;
        cut.append_video(a.clone())?;
        for (index, clip) in cut.base.clips.iter_mut().enumerate() {
            clip.in_ms = index as u64 * 250;
            clip.out_ms = clip.in_ms + 250;
        }
        cut.native_v1 = Some(kadrs::native_v1::NativeV1::from_legacy(&cut)?);
        assert_eq!(
            align_middle(&cut, Some(Selection::Video(middle)), &b),
            Some(middle)
        );
        assert_eq!(align_middle(&cut, Some(Selection::Video(left)), &b), None);
        assert_eq!(align_middle(&cut, Some(Selection::Video(middle)), &a), None);
        assert!(is_surviving_a(&cut, 0) && is_surviving_a(&cut, 5));
        assert!(!is_surviving_a(&cut, 6) && !is_surviving_a(&cut, 11));
        assert!(is_surviving_a(&cut, 12) && is_surviving_a(&cut, 17));
        assert!(!is_surviving_a(&cut, 18));
        assert_ne!(Mode::Align.apply_label(), Mode::Angle.apply_label());
        assert!(angle_action_blocks(Mode::Align, Some(Action::AskForget)));
        assert!(angle_action_blocks(Mode::Align, Some(Action::Frame(12))));
        assert!(angle_action_blocks(
            Mode::Insert,
            Some(Action::Mode(Mode::Align))
        ));
        assert!(!angle_action_blocks(Mode::Align, None));
        Ok(())
    }

    #[test]
    fn current_angle_mode_inputs_hold_priority_over_a_coalesced_apply() {
        assert!(angle_action_blocks(Mode::Angle, Some(Action::Frame(12))));
        assert!(angle_action_blocks(Mode::Angle, Some(Action::SourceOut)));
        assert!(angle_action_blocks(Mode::Angle, Some(Action::AngleSync)));
        assert!(angle_action_blocks(
            Mode::Angle,
            Some(Action::Mode(Mode::Insert))
        ));
        assert!(angle_action_blocks(
            Mode::Overwrite,
            Some(Action::Mode(Mode::Angle))
        ));
        assert!(!angle_action_blocks(Mode::Angle, None));
        assert!(!angle_action_blocks(
            Mode::Overwrite,
            Some(Action::SourceIn)
        ));
        assert!(!angle_action_blocks(
            Mode::Insert,
            Some(Action::Mode(Mode::Overwrite))
        ));
    }
}
