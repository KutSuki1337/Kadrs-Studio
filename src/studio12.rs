use super::*;
use kadrs::motion_dna::{
    self, MotionBinding, MotionProfile, MotionQuality, MotionSample, MotionSourceClock,
};
use kadrs::motion_dna_aspect::{fit_xy_factors, fit_xy_to_canvas};
use kadrs::motion_dna_roi::{self, SubjectRoi, SubjectRoiAnchor};
use kadrs::timeline::MAX_MOTION_BINDINGS;
use kadrs::transform::{TransformFx, MAX_ROTATION_DEG, MAX_SCALE, MIN_SCALE};

#[path = "studio_motion_roi.rs"]
mod subject_roi;

const MAX_RANGE_MS: u64 = motion_dna::MAX_MOTION_MS as u64;
const MIN_RANGE_MS: u64 = 167;
const X_COLOR: C = design::MINT;
const Y_COLOR: C = design::VIDEO;
const SKIP_COLOR: C = design::TITLE;
const ZOOM_COLOR: C = design::ALT_TRACK;
const ROLL_COLOR: C = design::AUDIO;
const MIN_ZOOM_PCT: f32 = 50.0;
const MAX_ZOOM_PCT: f32 = 200.0;
const MAX_PROFILE_ROLL: f32 = motion_dna::MAX_ROLL_DEG;
const MAX_OBSERVED_GAP_MS: u32 = 125;

fn source_clock(profile: &MotionProfile) -> Option<&MotionSourceClock> {
    profile.similarity.as_ref()?.source_clock.as_ref()
}

fn profile_label(profile: &MotionProfile) -> &'static str {
    if source_clock(profile).is_some() {
        ".kmotion v3 · исходные PTS"
    } else if profile.similarity.is_some() {
        ".kmotion v2 · расчётная сетка"
    } else {
        ".kmotion v1 · прежний XY"
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum AnalysisMode {
    #[default]
    Translation,
    Similarity,
    Background,
    SubjectRoi,
}
impl AnalysisMode {
    fn can_fit_aspect(self) -> bool {
        matches!(self, Self::Similarity | Self::Background)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Translation => "Смещение XY",
            Self::Similarity => "XY + зум + поворот",
            Self::Background => "Фон по краям (XY/зум/поворот)",
            Self::SubjectRoi => "Область источника XY",
        }
    }

    fn detail(self) -> &'static str {
        match self {
            Self::Translation => "Прежний анализ только горизонтального и вертикального сдвига.",
            Self::Similarity => "Исходные PTS кадров, включая неровные интервалы. Смещение, зум и поворот всего кадра, не слежение за объектом.",
            Self::Background => "Центр не участвует; нужна согласованная фактура по четырём краям. Это не выделение фона: движущийся объект у края может исказить замер.",
            Self::SubjectRoi => "Одна фактурная область на первом кадре образца. Только XY, до 8 с, номинально до 12 кадров/с. Без зума, поворота и повторного захвата.",
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum CurveView {
    #[default]
    XY,
    Zoom,
    Roll,
}
impl CurveView {
    fn label(self) -> &'static str {
        match self {
            Self::XY => "XY",
            Self::Zoom => "Зум",
            Self::Roll => "Поворот",
        }
    }
}

fn measured_points(profile: &MotionProfile) -> usize {
    profile
        .samples
        .iter()
        .filter(|sample| {
            sample.quality == MotionQuality::Measured
                && (profile.similarity.is_none() || sample.confidence > 0.0)
        })
        .count()
}

fn scale_percent(log2: f32) -> f32 {
    100.0 * log2.exp2()
}
fn log2_scale(percent: f32) -> f32 {
    (percent.clamp(MIN_ZOOM_PCT, MAX_ZOOM_PCT) / 100.0).log2()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MotionPacing {
    #[default]
    LayerLength,
    Source,
}

impl MotionPacing {
    fn installed(source_paced: bool) -> Self {
        if source_paced {
            Self::Source
        } else {
            Self::LayerLength
        }
    }

    fn source_paced(self) -> bool {
        self == Self::Source
    }

    fn source_available(profile: &MotionProfile) -> bool {
        source_clock(profile).is_some() && profile.has_measurement() && profile.validate().is_ok()
    }

    fn validate(self, profile: &MotionProfile) -> Result<()> {
        anyhow::ensure!(
            !self.source_paced() || Self::source_available(profile),
            "Для темпа образца нужен профиль v3 с исходными PTS и надёжным замером."
        );
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct MotionDnaUi {
    open: bool,
    reference: Option<PathBuf>,
    start_ms: u64,
    duration_ms: u64,
    target: Option<u64>,
    observed: Option<MotionBinding>,
    observed_pacing: MotionPacing,
    working: Option<MotionBinding>,
    working_pacing: MotionPacing,
    // Draft presets and analysis are reusable when the user selects another layer.
    // An unmodified copy of an attachment instead follows selection and undo.
    reusable: bool,
    // Session-local attribution of this working result, never serialized and
    // never taken from the selector after the analysis has completed.
    analyzed: Option<AnalysisOrigin>,
    aspect: AspectDraft,
    analysis_mode: AnalysisMode,
    curve: CurveView,
    point: usize,
    subject: subject_roi::Subject,
    // Kept independently of the image selection so changing it never erases
    // the previous curve, yet retires its right to be applied.
    subject_draft: Option<SubjectDraft>,
    task: Option<AnalysisTask>,
    status: Option<(String, bool)>,
}

#[derive(Clone, PartialEq, Eq)]
struct AnalysisOrigin {
    source: PathBuf,
    mode: AnalysisMode,
}
#[derive(Clone, PartialEq, Eq)]
struct AnalysisRequest {
    origin: AnalysisOrigin,
    start_ms: u64,
    duration_ms: u64,
}
struct AnalysisTask {
    request: AnalysisRequest,
    subject: Option<SubjectWork>,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<AnalysisOutput>>,
}

#[derive(Clone, PartialEq, Eq)]
struct AspectReceipt {
    request: AnalysisRequest,
    extent: [u32; 2],
    witness: AspectSourceStamp,
}

// Best-effort named file metadata, not a byte hash or an open-file lease.
// Only the measurement worker and an explicit fitted write touch the path.
#[derive(Clone, PartialEq, Eq)]
struct AspectSourceStamp {
    bytes: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    identity_and_ctime: (u64, u64, i64, i64),
    #[cfg(windows)]
    creation: u64,
}

impl AspectSourceStamp {
    fn read(path: &Path) -> Result<Self> {
        let meta =
            std::fs::symlink_metadata(path).context("Не удалось проверить исходник Motion DNA")?;
        anyhow::ensure!(
            meta.is_file() && meta.len() > 0,
            "Для пропорций XY нужен обычный непустой файл."
        );
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(windows)]
        use std::os::windows::fs::MetadataExt;
        #[cfg(windows)]
        anyhow::ensure!(
            meta.file_attributes() & 0x0400 == 0,
            "Для пропорций XY не поддерживается файловая ссылка."
        );
        Ok(Self {
            bytes: meta.len(),
            modified: meta.modified()?,
            #[cfg(unix)]
            identity_and_ctime: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
            #[cfg(windows)]
            creation: meta.creation_time(),
        })
    }

    fn revalidate(&self, path: &Path) -> Result<()> {
        anyhow::ensure!(&Self::read(path)? == self, "Исходник Motion DNA изменился после замера. Измерьте повторно или явно используйте исходную кривую.");
        Ok(())
    }
}

#[derive(Clone)]
struct AspectRaster {
    extent: [u32; 2],
    witness: Option<AspectSourceStamp>,
}

fn measure_aspect(
    path: &Path,
    analyze: impl FnOnce() -> Result<(MotionProfile, [u32; 2])>,
) -> Result<AnalysisOutput> {
    let before = AspectSourceStamp::read(path).ok();
    let (profile, extent) = analyze()?;
    let after = AspectSourceStamp::read(path).ok();
    let witness = match (before, after) {
        (Some(before), Some(after)) => {
            anyhow::ensure!(
                before == after,
                "Исходник Motion DNA изменился во время замера."
            );
            Some(before)
        }
        _ => None, // Keep legacy raw motion when no metadata is available.
    };
    Ok(AnalysisOutput::Profile(
        profile,
        Some(AspectRaster { extent, witness }),
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct AspectChoice {
    canvas: [u32; 2],
    target: Option<u64>,
}

#[derive(Clone, Copy)]
struct AspectContext<'a> {
    source: Option<&'a Path>,
    range: (u64, u64),
    mode: AnalysisMode,
    choice: AspectChoice,
}

#[derive(Default)]
struct AspectDraft {
    receipt: Option<AspectReceipt>,
    active: Option<AspectChoice>,
    reset_notice: bool,
}

impl AspectDraft {
    fn eligibility(
        &self,
        context: AspectContext<'_>,
        profile: &MotionProfile,
    ) -> Option<([u32; 2], [f64; 2])> {
        let receipt = self.receipt.as_ref()?;
        let request = &receipt.request;
        if !request.origin.mode.can_fit_aspect()
            || request.origin.mode != context.mode
            || (request.start_ms, request.duration_ms) != context.range
            || context.source != Some(request.origin.source.as_path())
            || source_clock(profile).is_none()
            || !profile.has_measurement()
            || !profile.similarity.as_ref()?.translation_enabled
            || !profile
                .samples
                .iter()
                .any(|sample| sample.x != 0.0 || sample.y != 0.0)
        {
            return None;
        }
        let factors = fit_xy_factors(receipt.extent, context.choice.canvas).ok()?;
        Some((receipt.extent, factors))
    }

    fn retire_if_stale(&mut self, choice: AspectChoice, enabled: bool) {
        if self
            .active
            .is_some_and(|active| active != choice || !enabled)
        {
            self.active = None;
            self.reset_notice = true;
        }
    }

    fn set_active(&mut self, choice: AspectChoice, active: bool) {
        self.active = active.then_some(choice);
        self.reset_notice = false;
    }

    fn require_explicit_choice(&self) -> Result<()> {
        anyhow::ensure!(
            !self.reset_notice,
            "Выберите «Использовать исходную кривую» или заново включите сохранение пропорций XY."
        );
        Ok(())
    }

    fn profile_to_write(
        &mut self,
        raw: &MotionProfile,
        context: AspectContext<'_>,
    ) -> Result<MotionProfile> {
        self.require_explicit_choice()?;
        let Some(active) = self.active else {
            return Ok(raw.clone());
        };
        let (extent, _) = self
            .eligibility(context, raw)
            .filter(|_| active == context.choice)
            .context(
                "Образец, участок, слой или холст изменились. Проверьте пропорции XY заново.",
            )?;
        let source = self
            .receipt
            .as_ref()
            .context("Нет подтверждения исходника Motion DNA.")?;
        if let Err(error) = source.witness.revalidate(&source.request.origin.source) {
            self.receipt = None;
            self.active = None;
            self.reset_notice = true;
            return Err(error);
        }
        fit_xy_to_canvas(raw, extent, active.canvas)
    }
}

enum SubjectDraft {
    Live(subject_roi::Receipt),
    Stale,
}

#[derive(Clone)]
enum SubjectWork {
    Anchor(subject_roi::Ticket),
    Measure(subject_roi::Receipt),
}

impl SubjectWork {
    fn current(&self, subject: &subject_roi::Subject) -> bool {
        match self {
            Self::Anchor(ticket) => subject.current(ticket),
            Self::Measure(receipt) => subject.matches(receipt),
        }
    }
}

enum AnalysisOutput {
    Profile(MotionProfile, Option<AspectRaster>),
    Anchor(SubjectRoiAnchor),
}

fn analysis_roi(rect: subject_roi::PixelBox) -> SubjectRoi {
    SubjectRoi {
        x0: rect.x,
        y0: rect.y,
        x1: rect.x + rect.width,
        y1: rect.y + rect.height,
    }
}

impl Drop for AnalysisTask {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone)]
struct Target {
    id: u64,
    path: PathBuf,
    start_ms: u64,
    duration_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SourcePaceEnd {
    AnchorOnly,
    Prefix,
    AtLast,
    Hold,
}

// Display describes the authored FPS only. Compare exact relative PTS to the
// last *visible* local output ordinal, not to the integer duration or IN.
fn source_pace_end(clock: &MotionSourceClock, target: &Target, fps: u32) -> Option<SourcePaceEnd> {
    if fps == 0 {
        return None;
    }
    let last_tick = u128::from(*clock.ticks.last()?);
    let ordinal = |ms| (u128::from(ms) * u128::from(fps) + 500) / 1000;
    let start = ordinal(target.start_ms);
    let end = ordinal(target.start_ms.checked_add(target.duration_ms)?);
    let last = end.saturating_sub(start).saturating_sub(1);
    if last == 0 {
        return Some(SourcePaceEnd::AnchorOnly);
    }
    let layer = last * u128::from(clock.time_base_den);
    let source = last_tick * u128::from(clock.time_base_num) * u128::from(fps);
    Some(match layer.cmp(&source) {
        std::cmp::Ordering::Less => SourcePaceEnd::Prefix,
        std::cmp::Ordering::Equal => SourcePaceEnd::AtLast,
        std::cmp::Ordering::Greater => SourcePaceEnd::Hold,
    })
}

#[derive(Clone, Copy)]
enum Action {
    LoadSubjectAnchor,
    Analyze,
    Cancel,
    Import,
    Export,
    Apply,
    Clear,
    Attached,
}

impl MotionDnaUi {
    fn sync_selection(
        &mut self,
        reference: Option<&Media>,
        target: Option<u64>,
        binding: Option<&MotionBinding>,
        source_paced: bool,
    ) {
        if self.reference.as_deref() != reference.map(|media| media.path.as_path()) {
            if let Some(task) = &self.task {
                if reference.is_none_or(|media| media.path != task.request.origin.source) {
                    task.cancel.store(true, Ordering::Release);
                }
            }
            self.reference = reference.map(|media| media.path.clone());
            self.start_ms = 0;
            self.duration_ms = reference.map_or(0, |media| media.duration_ms.min(MAX_RANGE_MS));
        }
        let target_changed = self.target != target;
        let pacing = MotionPacing::installed(binding.is_some() && source_paced);
        if target_changed || self.observed.as_ref() != binding || self.observed_pacing != pacing {
            self.target = target;
            self.observed = binding.cloned();
            self.observed_pacing = pacing;
            if !self.reusable {
                self.copy_attached();
            } else if target_changed {
                // Reusable coefficients can travel to another layer; that
                // layer's timing choice is not part of the detached profile.
                self.working_pacing = MotionPacing::default();
            }
        }
    }

    fn copy_attached(&mut self) {
        self.working = self.observed.clone();
        self.working_pacing = self.observed_pacing;
        self.reusable = false;
        self.analyzed = None;
        self.aspect = AspectDraft::default();
        self.subject_draft = None;
        self.curve = CurveView::XY;
        self.point = 0;
    }

    fn use_profile(&mut self, mut profile: MotionProfile, origin: Option<AnalysisOrigin>) {
        // An explicitly analyzed new segment gets its own measured sample grid.
        // Keep the amount and channel preferences, never import unrelated
        // old sample values into that new timing/evidence grid.
        let previous = if origin.is_some() {
            self.working.as_ref()
        } else {
            None
        };
        if let Some((new, old)) = profile
            .similarity
            .as_mut()
            .zip(previous.and_then(|binding| binding.profile.similarity.as_ref()))
        {
            new.translation_enabled = old.translation_enabled;
            new.zoom_enabled = old.zoom_enabled;
            new.roll_enabled = old.roll_enabled;
        }
        if origin
            .as_ref()
            .is_some_and(|origin| origin.mode == AnalysisMode::SubjectRoi)
        {
            if let Some(similarity) = profile.similarity.as_mut() {
                similarity.translation_enabled = true;
                similarity.zoom_enabled = false;
                similarity.roll_enabled = false;
            }
        }
        let strength = previous.map_or(1.0, |binding| binding.strength);
        self.working = Some(MotionBinding { profile, strength });
        self.working_pacing = MotionPacing::default();
        self.reusable = true;
        self.subject_draft = None;
        self.analyzed = origin;
        self.aspect = AspectDraft::default();
        self.curve = CurveView::XY;
        self.point = 0;
    }

    fn aspect_context<'a>(
        &self,
        reference: Option<&'a Media>,
        canvas: [u32; 2],
        target: Option<u64>,
    ) -> AspectContext<'a> {
        AspectContext {
            source: reference.map(|media| media.path.as_path()),
            range: (self.start_ms, self.duration_ms),
            mode: self.analysis_mode,
            choice: AspectChoice { canvas, target },
        }
    }

    fn sync_subject(
        &mut self,
        reference: Option<&Media>,
        project: Option<&Path>,
        ordinary_active: bool,
    ) {
        let scope = reference
            .filter(|media| {
                ordinary_active
                    && self.open
                    && self.analysis_mode == AnalysisMode::SubjectRoi
                    && (MIN_RANGE_MS..=MAX_RANGE_MS).contains(&self.duration_ms)
                    && self
                        .start_ms
                        .checked_add(self.duration_ms)
                        .is_some_and(|end| end <= media.duration_ms)
            })
            .map(|media| subject_roi::Scope {
                project: project.map(Path::to_path_buf),
                media: media.clone(),
                start_ms: self.start_ms,
                duration_ms: self.duration_ms,
            });
        self.subject.sync(scope);
        self.retire_stale_subject();
    }

    fn retire_stale_subject(&mut self) {
        if matches!(&self.subject_draft, Some(SubjectDraft::Live(receipt)) if !self.subject.matches(receipt))
        {
            self.subject_draft = Some(SubjectDraft::Stale);
        }
        if let Some(task) = self.task.as_ref() {
            if task
                .subject
                .as_ref()
                .is_some_and(|work| !work.current(&self.subject))
            {
                task.cancel.store(true, Ordering::Release);
            }
        }
    }

    fn stale_subject_draft(&self) -> bool {
        matches!(&self.subject_draft, Some(SubjectDraft::Stale))
            || matches!(&self.subject_draft, Some(SubjectDraft::Live(receipt)) if !self.subject.matches(receipt))
    }

    fn check_subject_draft(&mut self) -> Result<()> {
        self.retire_stale_subject();
        let receipt = match &self.subject_draft {
            None => return Ok(()),
            Some(SubjectDraft::Stale) => {
                anyhow::bail!("Образец, участок или область изменились. Измерьте область снова.")
            }
            Some(SubjectDraft::Live(receipt)) => receipt,
        };
        if let Err(error) = receipt.revalidate() {
            self.subject.retire_anchor();
            self.retire_stale_subject();
            return Err(error.context("Исходник области больше не совпадает с проверенным кадром"));
        }
        Ok(())
    }

    fn finish_subject(
        &mut self,
        ctx: &egui::Context,
        origin: AnalysisOrigin,
        work: SubjectWork,
        canceled: bool,
        result: Result<AnalysisOutput>,
    ) {
        if canceled || !self.open || !work.current(&self.subject) {
            self.message("Проверка области отменена или выбор изменился. Прежний профиль и монтаж сохранены.");
            return;
        }
        let completed = (|| {
            match (work, result?) {
                (SubjectWork::Anchor(ticket), AnalysisOutput::Anchor(anchor)) => {
                    self.subject.install(ctx, &ticket, anchor)?;
                    self.message("Загружен первый кадр образца. Выделите область мышью.");
                }
                (SubjectWork::Measure(receipt), AnalysisOutput::Profile(profile, None)) => {
                    receipt.revalidate()?;
                    let clock = source_clock(&profile)
                        .context("В результате нет подтверждённых исходных PTS")?;
                    anyhow::ensure!(
                        (clock.first_pts, clock.time_base_num, clock.time_base_den)
                            == (
                                receipt.anchor.pts,
                                receipt.anchor.time_base_num,
                                receipt.anchor.time_base_den
                            ),
                        "Опорный PTS замера не совпадает с показанным кадром"
                    );
                    anyhow::ensure!(
                        measured_points(&profile) >= 3,
                        "Нужно не меньше трёх подтверждённых измерений"
                    );
                    profile.validate()?;
                    let measured = measured_points(&profile);
                    self.use_profile(profile, Some(origin));
                    self.subject_draft = Some(SubjectDraft::Live(receipt));
                    self.message(format!(
                        "Измерено точек: {measured}. Это черновик XY; монтаж пока не изменён."
                    ));
                }
                _ => anyhow::bail!("Рабочий процесс вернул неверный тип результата"),
            }
            Ok::<_, anyhow::Error>(())
        })();
        if let Err(error) = completed {
            self.error(format!(
                "Область источника не измерена. Прежний профиль сохранён. {error:#}"
            ));
        }
    }

    fn complete_analysis(
        &mut self,
        request: AnalysisRequest,
        current_reference: Option<&Path>,
        canceled: bool,
        result: Result<(MotionProfile, Option<AspectRaster>)>,
    ) {
        let AnalysisRequest {
            ref origin,
            start_ms,
            duration_ms,
        } = request;
        if canceled
            || !self.open
            || current_reference != Some(origin.source.as_path())
            || self.analysis_mode != origin.mode
            || (self.start_ms, self.duration_ms) != (start_ms, duration_ms)
        {
            self.message(
                "Анализ отменён или его настройки изменились. Профиль и монтаж не изменились.",
            );
            return;
        }

        let mode = origin.mode;
        let result = result.and_then(|(profile, raster)| {
            let receipt = if mode.can_fit_aspect() {
                anyhow::ensure!(
                    source_clock(&profile).is_some(),
                    "В результате нет подтверждённых исходных PTS."
                );
                let AspectRaster { extent, witness } =
                    raster.context("В результате нет размера фактического растра анализа.")?;
                fit_xy_factors(extent, [1, 1])?;
                witness.map(|witness| AspectReceipt {
                    request: request.clone(),
                    extent,
                    witness,
                })
            } else {
                anyhow::ensure!(
                    raster.is_none(),
                    "Размер растра не относится к этому режиму."
                );
                None
            };
            Ok((profile, receipt))
        });
        match result {
            Ok((profile, receipt)) => {
                let measured = measured_points(&profile);
                self.use_profile(profile, Some(request.origin));
                self.aspect.receipt = receipt;
                if measured == 0 {
                    self.message("Мало надёжных данных. Профиль можно посмотреть или сохранить, но не применить. Попробуйте более фактурный участок без склейки.");
                } else {
                    self.message(format!("{} · измерено точек: {measured}. До применения монтаж не меняется.", mode.label()));
                }
            }
            Err(error) if mode == AnalysisMode::Background => self.error(format!(
                "Фон по краям не измерен. Прежний профиль сохранён. Проверьте фактуру и движение по краям. {error:#}"
            )),
            Err(error) => self.error(format!(
                "Анализ не выполнен; прежний профиль сохранён: {error:#}"
            )),
        }
    }

    fn message(&mut self, message: impl Into<String>) {
        self.status = Some((message.into(), false));
    }

    fn error(&mut self, message: impl Into<String>) {
        self.status = Some((message.into(), true));
    }
}

impl Studio {
    pub(super) fn motion_dna_open(&mut self) {
        self.motion12.open = true;
    }

    pub(super) fn motion_dna_button(&mut self, ui: &mut egui::Ui) {
        let attached = matches!(self.choice, Some(Selection::Overlay(id)) if self.cut.motion_binding(id).is_some());
        let label = if attached {
            "Motion DNA •"
        } else {
            "Motion DNA"
        };
        if ui
            .button(label)
            .on_hover_text("Измерить движение локального видео и перенести его на слой V2+")
            .clicked()
        {
            self.motion12.open = true;
        }
    }

    pub(super) fn motion_dna_busy(&self) -> bool {
        self.motion12.task.is_some()
    }

    pub(super) fn motion_dna_reset(&mut self) {
        // Retain the one worker slot until the canceled worker actually
        // replies, even if a reset is forced through another app path.
        let task = self.motion12.task.take();
        if let Some(task) = &task {
            task.cancel.store(true, Ordering::Release);
        }
        self.motion12 = MotionDnaUi {
            task,
            ..MotionDnaUi::default()
        };
    }

    fn motion_reference(&self) -> Option<&Media> {
        self.bin_selection
            .and_then(|index| self.assets.get(index))
            .and_then(|asset| match asset {
                Asset::Video(media) => Some(media),
                _ => None,
            })
    }

    pub(super) fn motion_dna_tick(&mut self, ctx: &egui::Context) {
        let reference = self.motion_reference().cloned();
        let closing = self.closing || self.exiting || ctx.input(|i| i.viewport().close_requested());
        if closing
            && (self.motion12.analysis_mode == AnalysisMode::SubjectRoi
                || self
                    .motion12
                    .task
                    .as_ref()
                    .is_some_and(|task| task.subject.is_some()))
        {
            self.motion12.open = false;
        }
        self.motion12.sync_subject(
            reference.as_ref(),
            self.file.as_deref(),
            !closing && self.pending.is_none(),
        );
        let Some(task) = &self.motion12.task else {
            return;
        };
        let result = match task.rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Анализ движения неожиданно остановился"))
            }
        };
        let request = task.request.clone();
        let subject = task.subject.clone();
        let canceled = task.cancel.load(Ordering::Acquire);
        self.motion12.task = None;
        if let Some(work) = subject {
            self.motion12
                .finish_subject(ctx, request.origin, work, canceled, result);
        } else {
            let result = result.and_then(|output| match output {
                AnalysisOutput::Profile(profile, extent) => Ok((profile, extent)),
                AnalysisOutput::Anchor(_) => anyhow::bail!("Ожидался профиль движения"),
            });
            self.motion12.complete_analysis(
                request,
                reference.as_ref().map(|media| media.path.as_path()),
                canceled,
                result,
            );
        }
        ctx.request_repaint();
    }

    pub(super) fn motion_dna_window(&mut self, ctx: &egui::Context) {
        if !self.motion12.open {
            return;
        }
        let reference = self.motion_reference().cloned();
        let project = self.file.clone();
        let target = match self.choice {
            Some(Selection::Overlay(id)) => self
                .cut
                .overlays
                .iter()
                .find(|item| item.id == id)
                .map(|item| Target {
                    id,
                    path: item.media.path.clone(),
                    start_ms: item.start_ms,
                    duration_ms: item.duration_ms(),
                }),
            _ => None,
        };
        let target_id = target.as_ref().map(|item| item.id);
        self.motion12.sync_selection(
            reference.as_ref(),
            target_id,
            target_id.and_then(|id| self.cut.motion_binding(id)),
            target_id.is_some_and(|id| self.cut.motion_source_paced(id)),
        );

        let mut open = self.motion12.open;
        let mut action = None;
        let export_active = self.progress.is_some();
        let bind_limit = self.cut.motion_bindings.len() >= MAX_MOTION_BINDINGS;
        let canvas = [self.cut.base.width, self.cut.base.height];
        let project_fps = self.cut.base.fps;
        egui::Window::new("Motion DNA")
            .id(egui::Id::new("studio-motion-dna"))
            .open(&mut open)
            .default_size([555.0, 478.0])
            .min_size([342.0, 250.0])
            .max_height((ctx.screen_rect().height() - 70.0).max(250.0))
            .resizable(true)
            .vscroll(true)
            .show(ctx, |ui| {
                action = motion_panel(
                    ui,
                    &mut self.motion12,
                    reference.as_ref(),
                    target.as_ref(),
                    project.as_deref(),
                    export_active,
                    bind_limit,
                    canvas,
                    project_fps,
                );
            });
        if !open {
            if let Some(task) = &self.motion12.task {
                task.cancel.store(true, Ordering::Release);
            }
        }
        self.motion12.open = open;
        if !open {
            self.motion12
                .sync_subject(reference.as_ref(), project.as_deref(), false);
        } else if let Some(action) = action {
            self.handle_motion_action(ctx, action, reference, target);
        }
    }

    fn handle_motion_action(
        &mut self,
        ctx: &egui::Context,
        action: Action,
        reference: Option<Media>,
        target: Option<Target>,
    ) {
        match action {
            Action::LoadSubjectAnchor | Action::Analyze => {
                if self.motion12.task.is_some() || !self.motion12.open || self.progress.is_some() {
                    return;
                }
                let Some(media) = reference else { return };
                let mode = self.motion12.analysis_mode;
                if mode != AnalysisMode::SubjectRoi
                    && target
                        .as_ref()
                        .is_some_and(|item| same_source(&media.path, &item.path))
                {
                    self.motion12
                        .error("Для образца и целевого слоя выберите разные видео.");
                    return;
                }
                let tools = match self.tools() {
                    Ok(tools) => tools,
                    Err(error) => {
                        self.motion12.error(format!("{error:#}"));
                        return;
                    }
                };
                self.stop();
                if let Some(token) = &self.draft_cancel {
                    token.store(true, Ordering::Relaxed);
                }
                let (start_ms, duration_ms) = (self.motion12.start_ms, self.motion12.duration_ms);
                let subject = match (mode, action) {
                    (AnalysisMode::SubjectRoi, Action::LoadSubjectAnchor) => {
                        self.motion12.subject.retire_anchor();
                        self.motion12.retire_stale_subject();
                        let Some(ticket) = self.motion12.subject.ticket() else {
                            return;
                        };
                        Some(SubjectWork::Anchor(ticket))
                    }
                    (AnalysisMode::SubjectRoi, Action::Analyze) => {
                        let Some(receipt) = self.motion12.subject.receipt() else {
                            return;
                        };
                        Some(SubjectWork::Measure(receipt))
                    }
                    (_, Action::Analyze) => None,
                    _ => return,
                };
                let worker_subject = subject.clone();
                let (tx, rx) = mpsc::channel();
                let cancel = Arc::new(AtomicBool::new(false));
                let (worker_cancel, worker_ctx) = (cancel.clone(), ctx.clone());
                let request = AnalysisRequest {
                    origin: AnalysisOrigin {
                        source: media.path.clone(),
                        mode,
                    },
                    start_ms,
                    duration_ms,
                };
                match thread::Builder::new()
                    .name("kadrs-motion-dna".into())
                    .spawn(move || {
                        let result = match mode {
                            AnalysisMode::SubjectRoi => match worker_subject {
                                Some(SubjectWork::Anchor(_)) => {
                                    motion_dna_roi::load_subject_roi_anchor(
                                        &tools,
                                        &media,
                                        start_ms,
                                        duration_ms,
                                        &worker_cancel,
                                    )
                                    .map(AnalysisOutput::Anchor)
                                }
                                Some(SubjectWork::Measure(receipt)) => (|| {
                                    receipt.revalidate()?;
                                    let profile = motion_dna_roi::analyze_subject_roi(
                                        &tools,
                                        &media,
                                        start_ms,
                                        duration_ms,
                                        &receipt.anchor,
                                        analysis_roi(receipt.rect),
                                        &worker_cancel,
                                    )?;
                                    receipt.revalidate()?;
                                    Ok(AnalysisOutput::Profile(profile, None))
                                })(
                                ),
                                None => Err(anyhow::anyhow!("Нет подтверждённой области образца")),
                            },
                            _ => match mode {
                                AnalysisMode::Translation => motion_dna::analyze(
                                    &tools,
                                    &media,
                                    start_ms,
                                    duration_ms,
                                    &worker_cancel,
                                )
                                .map(|profile| AnalysisOutput::Profile(profile, None)),
                                AnalysisMode::Similarity => measure_aspect(&media.path, || {
                                    motion_dna::analyze_similarity_pts_with_extent(
                                        &tools,
                                        &media,
                                        start_ms,
                                        duration_ms,
                                        &worker_cancel,
                                    )
                                }),
                                AnalysisMode::Background => measure_aspect(&media.path, || {
                                    motion_dna::analyze_similarity_background_pts_with_extent(
                                        &tools,
                                        &media,
                                        start_ms,
                                        duration_ms,
                                        &worker_cancel,
                                    )
                                }),
                                AnalysisMode::SubjectRoi => {
                                    unreachable!("handled by the typed source worker")
                                }
                            },
                        };
                        let _ = tx.send(result);
                        worker_ctx.request_repaint();
                    }) {
                    Ok(_) => {
                        self.motion12.status = None;
                        self.motion12.task = Some(AnalysisTask {
                            request,
                            subject,
                            cancel,
                            rx,
                        });
                    }
                    Err(error) => self
                        .motion12
                        .error(format!("Не удалось запустить анализ: {error}")),
                }
            }
            Action::Cancel => {
                if let Some(task) = &self.motion12.task {
                    task.cancel.store(true, Ordering::Release);
                }
            }
            Action::Import => {
                if let Some(path) = rfd::FileDialog::new()
                    .set_title("Открыть профиль Motion DNA")
                    .add_filter("Профиль Motion DNA", &["kmotion"])
                    .pick_file()
                {
                    match motion_dna::read(&path) {
                        Ok(profile) => {
                            self.motion12.use_profile(profile, None);
                            self.motion12.message(format!(
                                "Открыт {}. Примените профиль к слою.",
                                name(&path)
                            ));
                        }
                        Err(error) => self
                            .motion12
                            .error(format!("Не удалось открыть Motion DNA: {error:#}")),
                    }
                }
            }
            Action::Export => {
                if let Err(error) = self
                    .motion12
                    .check_subject_draft()
                    .and_then(|_| self.motion12.aspect.require_explicit_choice())
                {
                    self.motion12
                        .error(format!("Профиль не сохранён: {error:#}"));
                    return;
                }
                if let Some(working) = &self.motion12.working {
                    if let Some(path) = rfd::FileDialog::new()
                        .set_title("Сохранить профиль Motion DNA")
                        .set_file_name("Motion-DNA.kmotion")
                        .add_filter("Профиль Motion DNA", &["kmotion"])
                        .save_file()
                    {
                        let path = ext(path, "kmotion");
                        let context = self.motion12.aspect_context(
                            reference.as_ref(),
                            [self.cut.base.width, self.cut.base.height],
                            target.as_ref().map(|item| item.id),
                        );
                        let result = self
                            .motion12
                            .aspect
                            .profile_to_write(&working.profile, context)
                            .and_then(|profile| motion_dna::write_new(&path, &profile));
                        match result {
                            Ok(()) => self
                                .motion12
                                .message(format!("Профиль сохранён отдельно: {}", name(&path))),
                            Err(error) => self
                                .motion12
                                .error(format!("Не удалось сохранить Motion DNA: {error:#}")),
                        }
                    }
                }
            }
            Action::Apply => {
                let Some(target) = target else {
                    return;
                };
                if self.progress.is_some()
                    || self.motion12.task.is_some()
                    || self.choice != Some(Selection::Overlay(target.id))
                    || !self.cut.overlays.iter().any(|item| {
                        item.id == target.id
                            && item.media.path.as_os_str() == target.path.as_os_str()
                            && item.duration_ms() == target.duration_ms
                            && (!self.motion12.working_pacing.source_paced()
                                || item.start_ms == target.start_ms)
                    })
                {
                    self.motion12
                        .error("Целевой слой изменился. Выберите нужный слой V2+.");
                    return;
                }
                self.motion12
                    .sync_subject(reference.as_ref(), self.file.as_deref(), true);
                if let Err(error) = self.motion12.check_subject_draft() {
                    self.motion12
                        .error(format!("Профиль не применён: {error:#}"));
                    return;
                }
                let Some(working) = &self.motion12.working else {
                    return;
                };
                let context = self.motion12.aspect_context(
                    reference.as_ref(),
                    [self.cut.base.width, self.cut.base.height],
                    Some(target.id),
                );
                let used_fit = self.motion12.aspect.active.is_some();
                let profile = match self
                    .motion12
                    .aspect
                    .profile_to_write(&working.profile, context)
                {
                    Ok(profile) => profile,
                    Err(error) => {
                        self.motion12
                            .error(format!("Профиль не применён: {error:#}"));
                        return;
                    }
                };
                let pacing = self.motion12.working_pacing;
                if let Err(error) = pacing.validate(&profile) {
                    self.motion12
                        .error(format!("Профиль не применён: {error:#}"));
                    return;
                }
                let binding = MotionBinding {
                    profile,
                    strength: working.strength,
                };
                if self
                    .motion12
                    .analyzed
                    .as_ref()
                    .is_some_and(|origin| same_source(&origin.source, &target.path))
                {
                    self.motion12.error(
                        "Этот слой использует то же видео, что и образец. Выберите другой слой.",
                    );
                    return;
                }
                if self
                    .mutate(|timeline| {
                        timeline.set_motion_binding_with_pacing(
                            target.id,
                            Some(binding),
                            pacing.source_paced(),
                        )
                    })
                    .is_some()
                {
                    self.motion12.observed = self.cut.motion_binding(target.id).cloned();
                    self.motion12.observed_pacing =
                        MotionPacing::installed(self.cut.motion_source_paced(target.id));
                    self.motion12.working_pacing = self.motion12.observed_pacing;
                    if used_fit {
                        // The installed curve contains the fitted coefficients. It
                        // is now a normal editable v3 binding, not a second fit input.
                        self.motion12.working = self.motion12.observed.clone();
                    }
                    self.motion12.reusable = false;
                    self.motion12.analyzed = None;
                    self.motion12.aspect = AspectDraft::default();
                    self.motion12.subject_draft = None;
                    self.motion12.message("Применено. Проверьте результат в предпросмотре. Отмена вернёт прежний монтаж.");
                    self.note("Motion DNA применён к слою.");
                } else {
                    self.motion12.error(self.note.0.clone());
                }
            }
            Action::Clear => {
                let Some(target) = target else { return };
                if self
                    .mutate(|timeline| timeline.set_motion_binding(target.id, None))
                    .is_some()
                {
                    self.motion12.observed = None;
                    self.motion12.observed_pacing = MotionPacing::default();
                    self.motion12.copy_attached();
                    self.motion12
                        .message("Удалено со слоя. Отмена вернёт привязку.");
                    self.note("Привязка Motion DNA удалена со слоя.");
                }
            }
            Action::Attached => {
                self.motion12.copy_attached();
                self.motion12
                    .message("Редактируется профиль, привязанный к этому слою.");
            }
        }
    }
}

fn same_source(a: &Path, b: &Path) -> bool {
    a == b || same_file::is_same_file(a, b).unwrap_or(false)
}

fn draw_aspect_controls(
    ui: &mut egui::Ui,
    aspect: &mut AspectDraft,
    profile: &MotionProfile,
    context: AspectContext<'_>,
    busy: bool,
    same_input: bool,
) -> Option<[f64; 2]> {
    let eligible = (!same_input)
        .then(|| aspect.eligibility(context, profile))
        .flatten();
    aspect.retire_if_stale(context.choice, eligible.is_some());
    let mut on = aspect.active.is_some();
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                !busy && eligible.is_some(),
                egui::Checkbox::new(&mut on, "Сохранить пропорции XY"),
            )
            .on_disabled_hover_text(
                "Нужен новый замер XY ненулевого движения всего кадра или фона в текущем участке.",
            )
            .on_hover_text(
                "Уменьшает только одну ось при вписывании растра анализа в холст проекта.",
            )
            .changed()
        {
            aspect.set_active(context.choice, on);
        }
        ui.weak(if on {
            "Вписано в холст"
        } else {
            "По осям холста"
        });
    });
    if let Some(([rw, rh], [fx, fy])) = eligible {
        let [cw, ch] = context.choice.canvas;
        ui.monospace(format!(
            "Анализ {rw}×{rh} → холст {cw}×{ch} · X×{fx:.4} · Y×{fy:.4}"
        ))
        .on_hover_text(
            "Растр взят из этого замера, холст — из настроек проекта, не окна предпросмотра.",
        );
    }
    if aspect.reset_notice {
        ui.horizontal_wrapped(|ui| {
            ui.weak("Сохранение пропорций выключено: изменились условия замера или переноса. Показана исходная кривая.");
            if ui.add_enabled(!busy, egui::Button::new("Использовать исходную кривую")).clicked() {
                aspect.set_active(context.choice, false);
            }
        });
    }
    if on {
        ui.weak("После применения сохраняются доли XY. При смене формата кадра или экспорте с другим соотношением сторон они не пересчитываются.");
        eligible.map(|(_, factors)| factors)
    } else {
        None
    }
}

fn aspect_axes(sample: &MotionSample, fit: Option<[f64; 2]>) -> [f32; 2] {
    match fit {
        Some([fx, fy]) => [
            (f64::from(sample.x) * fx) as f32,
            (f64::from(sample.y) * fy) as f32,
        ],
        None => [sample.x, sample.y],
    }
}

fn motion_panel(
    ui: &mut egui::Ui,
    state: &mut MotionDnaUi,
    reference: Option<&Media>,
    target: Option<&Target>,
    project: Option<&Path>,
    export_active: bool,
    bind_limit: bool,
    canvas: [u32; 2],
    project_fps: u32,
) -> Option<Action> {
    let mut action = None;
    section(ui, "ПЕРЕНОС ДВИЖЕНИЯ", design::MINT);
    ui.weak("Переносит движение с локального видео на слой V2+, не меняя его обычные ключи.");
    ui.add_space(design::SPACE);
    ui.horizontal_wrapped(|ui| {
        ui.strong("Образец");
        if let Some(media) = reference {
            ui.label(name(&media.path))
                .on_hover_text(media.path.display().to_string());
            ui.weak(format!("{:.2} с", media.duration_ms as f64 / 1000.0));
        } else {
            ui.weak("Выберите локальный видеоклип в медиатеке.");
        }
    });
    ui.horizontal_wrapped(|ui| {
        ui.strong("Целевой слой");
        if let Some(target) = target {
            ui.label(name(&target.path))
                .on_hover_text(target.path.display().to_string());
            ui.weak(format!("{:.2} s • V2+", target.duration_ms as f64 / 1000.0));
            if state.observed.is_some() {
                ui.label(
                    Rich::new(if state.observed_pacing.source_paced() {
                        "Привязан · темп образца"
                    } else {
                        "Привязан"
                    })
                    .color(design::MINT),
                );
            }
        } else {
            ui.weak("Выберите слой V2 или выше на таймлайне.");
        }
    });

    let busy = state.task.is_some();
    let subject_work = state
        .task
        .as_ref()
        .is_some_and(|task| task.subject.is_some());
    ui.add_enabled_ui(!busy || subject_work, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.strong("Режим анализа");
            for mode in [
                AnalysisMode::Translation,
                AnalysisMode::Similarity,
                AnalysisMode::Background,
                AnalysisMode::SubjectRoi,
            ] {
                ui.selectable_value(&mut state.analysis_mode, mode, mode.label())
                    .on_hover_text(mode.detail());
            }
        });
    });
    if state.analysis_mode == AnalysisMode::Background {
        ui.weak(AnalysisMode::Background.detail());
        ui.weak("Слабые или противоречивые края дают отказ, а не новый профиль.");
    }
    let same_analysis_input = reference
        .zip(target)
        .is_some_and(|(source, target)| source.path == target.path);
    let same_draft_input = state
        .analyzed
        .as_ref()
        .zip(target)
        .is_some_and(|(origin, target)| origin.source == target.path);
    if let Some(media) = reference {
        let instant_range_edits = state.analysis_mode != AnalysisMode::SubjectRoi;
        if media.duration_ms >= MIN_RANGE_MS {
            ui.add_enabled_ui(!busy || subject_work, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Начало");
                    if ui
                        .add(
                            egui::DragValue::new(&mut state.start_ms)
                                .speed(20.0)
                                .update_while_editing(instant_range_edits)
                                .range(0..=media.duration_ms - MIN_RANGE_MS)
                                .suffix(" мс"),
                        )
                        .changed()
                    {
                        state.duration_ms = state.duration_ms.clamp(
                            MIN_RANGE_MS,
                            (media.duration_ms - state.start_ms).min(MAX_RANGE_MS),
                        );
                    }
                    ui.label("Длина");
                    ui.add(
                        egui::DragValue::new(&mut state.duration_ms)
                            .speed(20.0)
                            .update_while_editing(instant_range_edits)
                            .range(
                                MIN_RANGE_MS
                                    ..=(media.duration_ms - state.start_ms).min(MAX_RANGE_MS),
                            )
                            .suffix(" мс"),
                    );
                });
            });
        } else {
            ui.weak("Участок слишком короткий: нужно не меньше двух кадров.");
        }
    }
    state.sync_subject(reference, project, true);
    let aspect_context = state.aspect_context(reference, canvas, target.map(|item| item.id));
    if state.aspect.active.is_some() {
        let still_eligible = !same_draft_input
            && state.working.as_ref().is_some_and(|working| {
                state
                    .aspect
                    .eligibility(aspect_context, &working.profile)
                    .is_some()
            });
        state
            .aspect
            .retire_if_stale(aspect_context.choice, still_eligible);
    }
    let subject_mode = state.analysis_mode == AnalysisMode::SubjectRoi;
    if subject_mode {
        ui.weak(AnalysisMode::SubjectRoi.detail());
        ui.weak("Рамка от 24×24 px, не больше половины кадра. Слабое совпадение, повторяющийся рисунок или выход за край дают отказ.");
    }
    ui.horizontal_wrapped(|ui| {
        if let Some(task) = &state.task {
            ui.spinner();
            let canceling = task.cancel.load(Ordering::Relaxed);
            if canceling {
                ui.label("Отмена…");
            } else {
                match task.subject.as_ref() {
                    Some(SubjectWork::Anchor(_)) => { ui.label("Загружаем первый кадр образца…"); }
                    Some(SubjectWork::Measure(_)) => { ui.label("Измеряем область источника…"); }
                    None => { ui.label(format!("Анализируем кадры: {}…", task.request.origin.mode.label())); }
                }
            }
            if ui
                .add_enabled(!canceling, egui::Button::new("Отменить"))
                .clicked()
            {
                action = Some(Action::Cancel);
            }
        } else {
            if subject_mode && ui
                .add_enabled(!export_active && state.subject.ticket().is_some(),
                    egui::Button::new(if state.subject.has_frame() { "Перезагрузить кадр образца" } else { "Загрузить кадр образца" }))
                .on_disabled_hover_text("Выберите локальное видео и подходящий участок до 8 с; дождитесь окончания экспорта.")
                .clicked()
            {
                action = Some(Action::LoadSubjectAnchor);
            }
            let can_analyze = !export_active && if subject_mode {
                state.subject.receipt().is_some()
            } else {
                !same_analysis_input && reference.is_some_and(|media| {
                    media.duration_ms >= MIN_RANGE_MS && state.duration_ms >= MIN_RANGE_MS
                })
            };
            if ui
                .add_enabled(can_analyze, egui::Button::new("Измерить движение"))
                .on_disabled_hover_text(if export_active {
                    "Подождите окончания экспорта."
                } else if subject_mode {
                    "Загрузите кадр образца, затем выделите допустимую область."
                } else {
                    "Нужен локальный образец длиной от 167 мс, не совпадающий с целевым слоем."
                })
                .clicked()
            {
                action = Some(Action::Analyze);
            }
            if ui.button("Открыть .kmotion").clicked() {
                action = Some(Action::Import);
            }
            if ui
                .add_enabled(
                    state.working.is_some() && !state.stale_subject_draft() && !state.aspect.reset_notice,
                    egui::Button::new("Сохранить .kmotion"),
                )
                .on_hover_text(
                    "Сохраняет кривые и включённые каналы, без исходников, слоя, силы и режима темпа.",
                )
                .clicked()
            {
                action = Some(Action::Export);
            }
        }
    });
    if subject_mode {
        if let Some(error) = state
            .subject
            .draw(ui, |rect, w, h| analysis_roi(rect).validate(w, h))
        {
            state.error(error);
        }
        state.retire_stale_subject();
    }
    if same_analysis_input || same_draft_input {
        ui.label(
            Rich::new("Для применения образец и целевой слой должны использовать разные видео.")
                .color(SKIP_COLOR),
        );
    }
    let stale_subject = state.stale_subject_draft();
    let subject_draft = state.subject_draft.is_some();
    if stale_subject {
        ui.label(Rich::new("Черновик области оставлен для просмотра. Образец, участок или рамка изменились; измерьте область снова.").color(SKIP_COLOR));
    }
    ui.separator();

    if let Some(working) = &mut state.working {
        let points = working.profile.samples.len();
        let measured = measured_points(&working.profile);
        let mut changed = false;
        let has_observed_pts = source_clock(&working.profile).is_some();
        ui.horizontal_wrapped(|ui| {
            section(ui, "ПРОФИЛЬ ДВИЖЕНИЯ", design::MINT);
            ui.label(Rich::new(profile_label(&working.profile)).color(design::MINT));
            ui.weak(format!(
                "Измерено {measured} из {}",
                points.saturating_sub(1)
            ));
        });
        if let Some(origin) = &state.analyzed {
            ui.weak(format!("Получен: {}", origin.mode.label()))
                .on_hover_text("Режим этого чернового замера. Меняется только после успешного нового измерения; не записывается в .kmotion или проект.");
        }
        if let Some(clock) = source_clock(&working.profile) {
            let clock_text = format!(
                "Таймбаза PTS: {}/{} с/тик · первый PTS: {}",
                clock.time_base_num, clock.time_base_den, clock.first_pts
            );
            ui.weak(clock_text).on_hover_text("Это отметки реальных кадров в шкале декодера после точного поиска по образцу. Первый PTS отсчитывается от запрошенного участка, а не от эпохи контейнера.");
        } else if working.profile.similarity.is_some() {
            ui.weak("Исторический профиль: расчётные интервалы без исходных PTS. Для нового профиля измерьте видео заново.");
        } else {
            ui.weak("Прежний профиль XY: без исходных PTS, зума и поворота.");
        }
        if subject_draft {
            state.curve = CurveView::XY;
            ui.weak("Только XY. Уверенность — поддержка совпадения, не вероятность.");
        } else if let Some(similarity) = &mut working.profile.similarity {
            ui.add_enabled_ui(!busy, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Перенести");
                    changed |= ui
                        .checkbox(&mut similarity.translation_enabled, "XY")
                        .changed();
                    changed |= ui.checkbox(&mut similarity.zoom_enabled, "Зум").changed();
                    changed |= ui
                        .checkbox(&mut similarity.roll_enabled, "Поворот")
                        .changed();
                    ui.weak("Выключенные каналы не теряют ключи.");
                });
            });
            ui.horizontal_wrapped(|ui| {
                ui.weak("График");
                for view in [CurveView::XY, CurveView::Zoom, CurveView::Roll] {
                    ui.selectable_value(&mut state.curve, view, view.label());
                }
            });
        } else {
            state.curve = CurveView::XY;
        }
        let fit = draw_aspect_controls(
            ui,
            &mut state.aspect,
            &working.profile,
            aspect_context,
            busy,
            same_draft_input,
        );
        ui.horizontal_wrapped(|ui| {
            match state.curve {
                CurveView::XY => {
                    ui.label(Rich::new("X").color(X_COLOR).strong());
                    ui.label(Rich::new("Y").color(Y_COLOR).strong());
                }
                CurveView::Zoom => {
                    ui.label(Rich::new("Масштаб").color(ZOOM_COLOR).strong());
                }
                CurveView::Roll => {
                    ui.label(Rich::new("Угол").color(ROLL_COLOR).strong());
                }
            }
            ui.label(Rich::new("Склейка").color(SKIP_COLOR));
            ui.weak("Удержано / нет оценки");
        });
        draw_curves(ui, &working.profile, state.curve, &mut state.point, fit);
        ui.add_enabled_ui(!busy, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(state.point > 0, egui::Button::new("Назад"))
                    .clicked()
                {
                    state.point -= 1;
                }
                egui::ComboBox::from_id_salt("motion-dna-point")
                    .width(160.0)
                    .selected_text(point_summary(
                        &working.profile.samples[state.point],
                        has_observed_pts,
                    ))
                    .show_ui(ui, |ui| {
                        for (i, sample) in working.profile.samples.iter().enumerate() {
                            ui.selectable_value(
                                &mut state.point,
                                i,
                                point_summary(sample, has_observed_pts),
                            );
                        }
                    });
                if ui
                    .add_enabled(state.point + 1 < points, egui::Button::new("Вперёд"))
                    .clicked()
                {
                    state.point += 1;
                }
            });
            show_point_clock(ui, &working.profile, state.point);
            let sample = &mut working.profile.samples[state.point];
            let anchored = state.point == 0;
            let uncertain = matches!(
                sample.quality,
                MotionQuality::Unreliable | MotionQuality::Cut
            );
            ui.horizontal_wrapped(|ui| {
                if let Some(factors) = fit {
                    let [x, y] = aspect_axes(sample, Some(factors));
                    ui.monospace(format!("X {x:+.4} · Y {y:+.4}"));
                    ui.weak("Доли ширины и высоты холста. Для правки XY выключите сохранение пропорций.");
                    return;
                }
                ui.label("X");
                changed |= ui
                    .add_enabled(
                        !anchored,
                        egui::DragValue::new(&mut sample.x)
                            .range(-motion_dna::MAX_MOTION_AXIS..=motion_dna::MAX_MOTION_AXIS)
                            .speed(0.005)
                            .fixed_decimals(3),
                    )
                    .changed();
                ui.label("Y");
                changed |= ui
                    .add_enabled(
                        !anchored,
                        egui::DragValue::new(&mut sample.y)
                            .range(-motion_dna::MAX_MOTION_AXIS..=motion_dna::MAX_MOTION_AXIS)
                            .speed(0.005)
                            .fixed_decimals(3),
                    )
                    .changed();
                ui.weak(if anchored {
                    "Неподвижное начало"
                } else {
                    "Доли ширины и высоты кадра"
                });
            });
            if let Some(sample) = (!subject_draft)
                .then_some(&mut working.profile)
                .and_then(|profile| profile.similarity.as_mut())
                .and_then(|similarity| similarity.samples.get_mut(state.point))
            {
                ui.horizontal_wrapped(|ui| {
                    let mut scale = scale_percent(sample.log2_zoom);
                    ui.label("Масштаб, %");
                    if ui
                        .add_enabled(
                            !anchored,
                            egui::DragValue::new(&mut scale)
                                .range(MIN_ZOOM_PCT..=MAX_ZOOM_PCT)
                                .fixed_decimals(2)
                                .speed(0.2),
                        )
                        .on_hover_text(
                            "100% — нейтральный масштаб. Значение используется до общей силы.",
                        )
                        .changed()
                    {
                        sample.log2_zoom = log2_scale(scale);
                        changed = true;
                    }
                    ui.label("Поворот, °");
                    changed |= ui
                        .add_enabled(
                            !anchored,
                            egui::DragValue::new(&mut sample.roll_deg)
                                .range(-MAX_PROFILE_ROLL..=MAX_PROFILE_ROLL)
                                .fixed_decimals(2)
                                .speed(0.15),
                        )
                        .on_hover_text(
                            "Положительный угол — по часовой стрелке, относительно центра слоя.",
                        )
                        .changed();
                });
            }
            if uncertain {
                ui.weak("Анализ удержал позу. Ручная правка не меняет отметку достоверности.");
            }
            let mut percent = (working.strength * 100.0).round() as u16;
            if ui
                .add(
                    egui::Slider::new(&mut percent, 0..=200)
                        .text("Сила")
                        .suffix("%"),
                )
                .changed()
            {
                working.strength = f32::from(percent) / 100.0;
                changed = true;
            }
        });
        if changed {
            state.reusable = true;
        }
    } else {
        ui.weak("Измерьте движение образца или откройте .kmotion, чтобы увидеть кривые.");
    }
    let can_add = !bind_limit || state.observed.is_some();
    let can_apply = !busy
        && !export_active
        && target.is_some()
        && can_add
        && !same_draft_input
        && !stale_subject
        && !state.aspect.reset_notice
        && state
            .working
            .as_ref()
            .is_some_and(|w| w.profile.has_measurement());
    let mut pacing_valid = true;
    if let Some(working) = &state.working {
        let available = MotionPacing::source_available(&working.profile);
        draw_motion_pacing(
            ui,
            &mut state.working_pacing,
            source_clock(&working.profile),
            target,
            project_fps,
            can_apply,
            available,
        );
        pacing_valid = !state.working_pacing.source_paced() || available;
    }
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                can_apply && pacing_valid,
                egui::Button::new(if state.observed.is_some() {
                    "Обновить слой"
                } else {
                    "Применить к слою"
                }),
            )
            .on_disabled_hover_text(if busy {
                "Дождитесь анализа или отмените его."
            } else if export_active {
                "Подождите окончания экспорта."
            } else if !can_add {
                "Достигнут лимит привязок Motion DNA."
            } else if stale_subject {
                "Загрузите актуальный кадр и измерьте область заново."
            } else if state.aspect.reset_notice {
                "Явно выберите исходную кривую или снова включите сохранение пропорций XY."
            } else if same_draft_input || target.is_none() {
                "Выберите слой V2+ с другим исходным видео."
            } else if !pacing_valid {
                "Измерьте профиль с исходными PTS или явно выберите перенос по длине слоя."
            } else {
                "Нужна хотя бы одна надёжно измеренная точка."
            })
            .clicked()
        {
            action = Some(Action::Apply);
        }
        if state.observed.is_some() {
            if ui
                .add_enabled(!busy, egui::Button::new("Загрузить привязку"))
                .clicked()
            {
                action = Some(Action::Attached);
            }
            if ui
                .add_enabled(!busy, egui::Button::new("Удалить со слоя"))
                .clicked()
            {
                action = Some(Action::Clear);
            }
        }
    });
    if !can_add {
        ui.weak(format!(
            "Достигнут лимит привязок на таймлайне: {MAX_MOTION_BINDINGS}."
        ));
    }
    if let Some((status, error)) = &state.status {
        ui.label(Rich::new(status).color(if *error {
            C::from_rgb(252, 144, 139)
        } else {
            design::MUTED
        }));
    }
    ui.add_space(design::SPACE);
    if let Some(binding) = &state.working {
        if binding.profile.similarity.is_some() {
            let version = if state.working_pacing.source_paced() {
                62
            } else if source_clock(&binding.profile).is_some() {
                27
            } else {
                26
            };
            ui.weak(format!("Зум и поворот вокруг центра слоя, затем XY. Привязка требует формат проекта v{version}."));
        } else {
            ui.weak("Прежний профиль переносит только XY по видимой длине слоя. Ключи самого слоя не меняются.");
        }
    }
    action
}

fn draw_motion_pacing(
    ui: &mut egui::Ui,
    pacing: &mut MotionPacing,
    clock: Option<&MotionSourceClock>,
    target: Option<&Target>,
    fps: u32,
    can_apply: bool,
    source_available: bool,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label("Темп переноса");
        let by_layer = egui::Button::new("По длине слоя").selected(*pacing == MotionPacing::LayerLength);
        if ui.add_enabled(can_apply, by_layer)
            .on_hover_text("Вся кривая от первого до последнего видимого кадра слоя; прежнее поведение.")
            .clicked()
        {
            *pacing = MotionPacing::LayerLength;
        }
        let by_source = egui::Button::new("Темп образца").selected(*pacing == MotionPacing::Source);
        if ui.add_enabled(can_apply && source_available, by_source)
            .on_hover_text("Интервалы исходных PTS от первого видимого кадра слоя. Скорость самого видео и звука не меняется.")
            .on_disabled_hover_text(if !source_available {
                "Нужен профиль v3 с исходными PTS и надёжным замером."
            } else {
                "Сначала выберите допустимый слой и закончите текущую проверку."
            })
            .clicked()
        {
            *pacing = MotionPacing::Source;
        }
    });
    if pacing.source_paced() {
        ui.weak("Меняется темп кривой движения, а не видео. Режим хранится у слоя, не в .kmotion.");
        if let Some(end) = clock
            .zip(target)
            .and_then(|(clock, target)| source_pace_end(clock, target, fps))
        {
            let detail = match end {
                SourcePaceEnd::AnchorOnly => "один видимый кадр, только начальная поза.",
                SourcePaceEnd::Prefix => "короткий слой использует начало кривой без ускорения.",
                SourcePaceEnd::AtLast => {
                    "последняя точка кривой совпадает с последним кадром слоя."
                }
                SourcePaceEnd::Hold => "после последней точки её поза удерживается до конца слоя.",
            };
            ui.weak(format!("При {fps} кадр/с проекта: {detail}"));
        }
    }
}

fn show_point_clock(ui: &mut egui::Ui, profile: &MotionProfile, index: usize) {
    let Some(clock) = source_clock(profile) else {
        return;
    };
    let tick = profile.curve_tick(index);
    let text = if index == 0 {
        format!("Отсчёт PTS: +{tick} тиков от первого кадра")
    } else {
        let delta = tick.saturating_sub(profile.curve_tick(index - 1));
        format!("Отсчёт PTS: +{tick} тиков · интервал {delta} тиков")
    };
    let numerator = u128::from(tick) * u128::from(clock.time_base_num);
    ui.weak(text).on_hover_text(format!(
        "Точное время относительно первого выбранного кадра: {numerator}/{} с. Миллисекунды в списке округлены.",
        clock.time_base_den
    ));
    if index > 0 && !profile.gap_at_most_ms(index - 1, index, MAX_OBSERVED_GAP_MS) {
        ui.weak(format!(
            "Разрыв больше {MAX_OBSERVED_GAP_MS} мс. Анализ удерживает позу на таких разрывах."
        ));
    }
}

fn point_summary(sample: &MotionSample, has_observed_pts: bool) -> String {
    let label = match sample.quality {
        MotionQuality::Anchor => "Начало",
        MotionQuality::Measured => "Измерено",
        MotionQuality::Unreliable => "Удержано",
        MotionQuality::Cut => "Склейка",
    };
    let time = if has_observed_pts && sample.at_ms != 0 {
        format!("~{} мс", sample.at_ms)
    } else {
        format!("{} мс", sample.at_ms)
    };
    if sample.quality == MotionQuality::Anchor {
        format!("{time} · {label}")
    } else {
        format!("{time} · {label} · {:.0}%", sample.confidence * 100.0)
    }
}

fn curve_values(
    profile: &MotionProfile,
    index: usize,
    view: CurveView,
) -> [Option<(f32, C, bool)>; 2] {
    let similarity = profile.similarity.as_ref();
    match view {
        CurveView::XY => {
            let sample = &profile.samples[index];
            let enabled = similarity.is_none_or(|profile| profile.translation_enabled);
            [
                Some((sample.x, X_COLOR, enabled)),
                Some((sample.y, Y_COLOR, enabled)),
            ]
        }
        CurveView::Zoom => [
            similarity.and_then(|profile| {
                profile
                    .samples
                    .get(index)
                    .map(|row| (row.log2_zoom, ZOOM_COLOR, profile.zoom_enabled))
            }),
            None,
        ],
        CurveView::Roll => [
            similarity.and_then(|profile| {
                profile
                    .samples
                    .get(index)
                    .map(|row| (row.roll_deg, ROLL_COLOR, profile.roll_enabled))
            }),
            None,
        ],
    }
}

fn draw_curves(
    ui: &mut egui::Ui,
    profile: &MotionProfile,
    view: CurveView,
    selected: &mut usize,
    fit: Option<[f64; 2]>,
) {
    let (outer, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(160.0), 116.0),
        egui::Sense::click(),
    );
    let painter = ui.painter_at(outer);
    painter.rect_filled(outer, design::RADIUS, design::MONITOR);
    let rect = outer.shrink2(egui::vec2(36.0, 14.0));
    let end_ms = profile
        .samples
        .last()
        .map_or(1, |sample| sample.at_ms.max(1));
    let end_tick = profile
        .curve_tick(profile.samples.len().saturating_sub(1))
        .max(1);
    let observed = source_clock(profile).is_some();
    let minimum: f32 = match view {
        CurveView::XY => 0.02,
        CurveView::Zoom => 0.075,
        CurveView::Roll => 2.0,
    };
    let visible_values = |index: usize| {
        let mut values = curve_values(profile, index, view);
        if view == CurveView::XY && fit.is_some() {
            let xy = aspect_axes(&profile.samples[index], fit);
            for (entry, adjusted) in values.iter_mut().zip(xy) {
                if let Some((value, _, _)) = entry {
                    *value = adjusted;
                }
            }
        }
        values
    };
    // Fit only changes the plotted coefficients. Keep the y-domain of the
    // raw draft so switching between A and B cannot rescale the axes.
    let range = (0..profile.samples.len()).fold(minimum, |extent, index| {
        curve_values(profile, index, view)
            .into_iter()
            .flatten()
            .fold(extent, |extent, (value, _, _)| extent.max(value.abs()))
    });
    let x = |index: usize| {
        let tick = profile.curve_tick(index);
        if observed {
            rect.left() + rect.width() * (tick as f64 / end_tick as f64) as f32
        } else {
            rect.left() + rect.width() * tick as f32 / end_tick as f32
        }
    };
    let y = |value: f32| rect.center().y - rect.height() / 2.0 * value / range;
    *selected = (*selected).min(profile.samples.len().saturating_sub(1));
    if response.clicked() {
        if let Some(pointer) = response.interact_pointer_pos() {
            if let Some(index) = (0..profile.samples.len()).min_by(|&a, &b| {
                (x(a) - pointer.x)
                    .abs()
                    .total_cmp(&(x(b) - pointer.x).abs())
            }) {
                *selected = index;
            }
        }
    }
    for i in 0..=4 {
        let tick = rect.left() + rect.width() * i as f32 / 4.0;
        painter.line_segment(
            [
                egui::pos2(tick, rect.top()),
                egui::pos2(tick, rect.bottom()),
            ],
            egui::Stroke::new(1.0_f32, design::LINE),
        );
    }
    painter.line_segment(
        [
            egui::pos2(rect.left(), y(0.0)),
            egui::pos2(rect.right(), y(0.0)),
        ],
        egui::Stroke::new(1.0_f32, design::LINE),
    );
    for (value, align) in [
        (range, egui::Align2::RIGHT_TOP),
        (-range, egui::Align2::RIGHT_BOTTOM),
    ] {
        painter.text(
            egui::pos2(rect.left() - 4.0, y(value)),
            align,
            match view {
                CurveView::XY => format!("{value:+.2}"),
                CurveView::Zoom => format!("{:.0}%", scale_percent(value)),
                CurveView::Roll => format!("{value:+.0}°"),
            },
            egui::FontId::monospace(9.0),
            design::MUTED,
        );
    }
    painter.text(
        egui::pos2(rect.left(), outer.bottom() - 1.0),
        egui::Align2::LEFT_BOTTOM,
        "0 мс",
        egui::FontId::monospace(9.0),
        design::MUTED,
    );
    painter.text(
        egui::pos2(rect.right(), outer.bottom() - 1.0),
        egui::Align2::RIGHT_BOTTOM,
        if observed {
            format!("~{end_ms} мс")
        } else {
            format!("{end_ms} мс")
        },
        egui::FontId::monospace(9.0),
        design::MUTED,
    );
    let skipped = |sample: &MotionSample| {
        matches!(
            sample.quality,
            MotionQuality::Unreliable | MotionQuality::Cut
        )
    };
    for (i, pair) in profile.samples.windows(2).enumerate() {
        let (a, b) = (&pair[0], &pair[1]);
        let weak = skipped(a) || skipped(b);
        for (first, second) in visible_values(i).into_iter().zip(visible_values(i + 1)) {
            let (Some((start, color, enabled)), Some((end, _, _))) = (first, second) else {
                continue;
            };
            painter.line_segment(
                [egui::pos2(x(i), y(start)), egui::pos2(x(i + 1), y(end))],
                egui::Stroke::new(
                    if weak || !enabled { 1.0_f32 } else { 1.8_f32 },
                    if weak {
                        design::MUTED.gamma_multiply(0.58)
                    } else if !enabled {
                        color.gamma_multiply(0.42)
                    } else {
                        color
                    },
                ),
            );
        }
    }
    for (i, sample) in profile.samples.iter().enumerate() {
        let px = x(i);
        let top = egui::pos2(px, rect.top());
        match sample.quality {
            MotionQuality::Cut => {
                painter.line_segment(
                    [top, top + egui::vec2(0.0, 6.0)],
                    egui::Stroke::new(1.65_f32, SKIP_COLOR),
                );
            }
            MotionQuality::Unreliable => {
                painter.circle_stroke(top, 2.0, egui::Stroke::new(1.0_f32, design::MUTED));
            }
            _ => {}
        }
        if i == *selected {
            painter.line_segment(
                [egui::pos2(px, rect.top()), egui::pos2(px, rect.bottom())],
                egui::Stroke::new(1.0_f32, design::TEXT),
            );
            for (channel, value) in visible_values(i).into_iter().enumerate() {
                if let Some((v, color, enabled)) = value {
                    painter.circle_filled(
                        egui::pos2(px, y(v)),
                        if channel == 0 { 3.2 } else { 2.2 },
                        if enabled {
                            color
                        } else {
                            color.gamma_multiply(0.55)
                        },
                    );
                }
            }
        }
    }
    response.on_hover_text("Нажмите на график, чтобы открыть ближайшую точку.");
}

#[cfg(test)]
mod motion_ui_tests {
    use super::*;
    use kadrs::motion_dna::{MotionSimilarity, SimilaritySample};

    fn profile(zoom: f32) -> MotionProfile {
        MotionProfile {
            samples: vec![
                MotionSample {
                    at_ms: 0,
                    x: 0.0,
                    y: 0.0,
                    confidence: 1.0,
                    quality: MotionQuality::Anchor,
                },
                MotionSample {
                    at_ms: 1000,
                    x: 0.2,
                    y: -0.1,
                    confidence: 0.8,
                    quality: MotionQuality::Measured,
                },
            ],
            similarity: Some(MotionSimilarity {
                samples: vec![
                    SimilaritySample {
                        log2_zoom: 0.0,
                        roll_deg: 0.0,
                    },
                    SimilaritySample {
                        log2_zoom: zoom,
                        roll_deg: 7.5,
                    },
                ],
                translation_enabled: true,
                zoom_enabled: true,
                roll_enabled: true,
                source_clock: None,
            }),
        }
    }

    fn observed_profile() -> MotionProfile {
        let mut result = profile(0.2);
        result.similarity.as_mut().unwrap().source_clock = Some(MotionSourceClock {
            time_base_num: 1,
            time_base_den: 1000,
            first_pts: 17,
            ticks: vec![0, 1000],
        });
        result
    }

    #[test]
    fn source_pacing_is_per_layer_and_follows_clock_only_history() -> Result<()> {
        let profile = observed_profile();
        let binding = MotionBinding {
            profile: profile.clone(),
            strength: 0.75,
        };
        let mut ui = MotionDnaUi::default();
        ui.sync_selection(None, Some(1), Some(&binding), true);
        assert_eq!(ui.working_pacing, MotionPacing::Source);
        assert_eq!(ui.working.as_ref(), Some(&binding));
        ui.sync_selection(None, Some(1), Some(&binding), false);
        assert_eq!(ui.working_pacing, MotionPacing::LayerLength);
        ui.sync_selection(None, Some(1), Some(&binding), true);
        assert_eq!(ui.working_pacing, MotionPacing::Source);
        ui.use_profile(profile.clone(), None);
        assert_eq!(ui.working_pacing, MotionPacing::LayerLength);
        assert_eq!(ui.working.as_ref().unwrap().profile, profile);
        ui.working_pacing = MotionPacing::Source;
        ui.sync_selection(None, Some(2), Some(&binding), false);
        assert_eq!(ui.working_pacing, MotionPacing::LayerLength);
        assert_eq!(ui.working.as_ref().unwrap().profile, profile);
        ui.copy_attached();
        assert_eq!(ui.working.as_ref(), Some(&binding));
        assert_eq!(ui.working_pacing, MotionPacing::LayerLength);
        MotionPacing::Source.validate(&profile)?;
        let old_profile = self::profile(0.25);
        assert!(MotionPacing::Source.validate(&old_profile).is_err());
        MotionPacing::LayerLength.validate(&old_profile)?;
        let mut unmeasured = profile;
        unmeasured.samples[1].confidence = 0.0;
        assert!(MotionPacing::Source.validate(&unmeasured).is_err());
        Ok(())
    }

    #[test]
    fn source_pace_tail_uses_visible_frame_and_relative_pts() {
        let profile = observed_profile();
        let clock = source_clock(&profile).unwrap();
        let target = |duration_ms| Target {
            id: 1,
            path: "preview-target.mp4".into(),
            start_ms: 250,
            duration_ms,
        };
        assert_eq!(
            source_pace_end(clock, &target(10), 24),
            Some(SourcePaceEnd::AnchorOnly)
        );
        assert_eq!(
            source_pace_end(clock, &target(500), 24),
            Some(SourcePaceEnd::Prefix)
        );
        assert_eq!(
            source_pace_end(clock, &target(1000), 24),
            Some(SourcePaceEnd::Prefix)
        );
        assert_eq!(
            source_pace_end(clock, &target(1042), 24),
            Some(SourcePaceEnd::AtLast)
        );
        assert_eq!(
            source_pace_end(clock, &target(2000), 24),
            Some(SourcePaceEnd::Hold)
        );
        let mut fractional = clock.clone();
        fractional.time_base_den = 25_001;
        fractional.first_pts = 98_764;
        fractional.ticks[1] = 25_000;
        assert_eq!(
            source_pace_end(&fractional, &target(1042), 24),
            Some(SourcePaceEnd::Hold)
        );
    }

    fn aspect_test_source(dir: &Path, basename: &str) -> Result<(PathBuf, AspectSourceStamp)> {
        let path = dir.join(basename);
        std::fs::write(&path, b"private synthetic test fixture")?;
        Ok((path.clone(), AspectSourceStamp::read(&path)?))
    }

    #[test]
    fn aspect_same_path_replacement_stops_fit_and_preserves_raw_draft() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (source, witness) = aspect_test_source(dir.path(), "reference.mov")?;
        let raw = observed_profile();
        let request = AnalysisRequest {
            origin: AnalysisOrigin {
                source: source.clone(),
                mode: AnalysisMode::Similarity,
            },
            start_ms: 250,
            duration_ms: 1000,
        };
        let context = AspectContext {
            source: Some(source.as_path()),
            range: (250, 1000),
            mode: AnalysisMode::Similarity,
            choice: AspectChoice {
                canvas: [180, 320],
                target: Some(21),
            },
        };
        let mut ui = MotionDnaUi::default();
        ui.use_profile(raw.clone(), Some(request.origin.clone()));
        ui.aspect.receipt = Some(AspectReceipt {
            request,
            extent: [320, 180],
            witness,
        });
        ui.aspect.set_active(context.choice, true);
        assert_ne!(ui.aspect.profile_to_write(&raw, context)?, raw);
        std::fs::rename(&source, dir.path().join("old-reference.mov"))?;
        #[cfg(unix)]
        std::fs::write(&source, b"private synthetic test fixture")?;
        #[cfg(not(unix))]
        std::fs::write(&source, b"replacement fixture of different length")?;
        assert!(ui.aspect.profile_to_write(&raw, context).is_err());
        assert!(
            ui.aspect.receipt.is_none() && ui.aspect.active.is_none() && ui.aspect.reset_notice
        );
        assert_eq!(ui.working.as_ref().unwrap().profile, raw);
        assert!(ui.aspect.profile_to_write(&raw, context).is_err());
        ui.aspect.set_active(context.choice, false);
        assert_eq!(ui.aspect.profile_to_write(&raw, context)?, raw);
        Ok(())
    }

    #[test]
    fn aspect_worker_rejects_replaced_identity_and_keeps_raw_when_stat_is_unavailable() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let (source, _) = aspect_test_source(dir.path(), "reference.mov")?;
        let raw = observed_profile();
        assert!(measure_aspect(&source, || {
            std::fs::rename(&source, dir.path().join("old-reference.mov"))?;
            std::fs::write(&source, b"replacement fixture of different length")?;
            Ok((raw.clone(), [320, 180]))
        })
        .is_err());
        let absent = dir.path().join("unavailable.mov");
        let AnalysisOutput::Profile(unchanged, Some(raster)) =
            measure_aspect(&absent, || Ok((raw.clone(), [320, 180])))?
        else {
            panic!("raw preview should be returned");
        };
        assert_eq!(unchanged, raw);
        assert!(raster.witness.is_none());
        Ok(())
    }

    #[test]
    fn aspect_review_is_opt_in_and_writes_one_copy_of_the_original_curve() -> Result<()> {
        let raw = observed_profile();
        let dir = tempfile::tempdir()?;
        let (source, witness) = aspect_test_source(dir.path(), "landscape.mov")?;
        let request = AnalysisRequest {
            origin: AnalysisOrigin {
                source,
                mode: AnalysisMode::Similarity,
            },
            start_ms: 250,
            duration_ms: 1000,
        };
        let context = AspectContext {
            source: Some(request.origin.source.as_path()),
            range: (250, 1000),
            mode: AnalysisMode::Similarity,
            choice: AspectChoice {
                canvas: [180, 320],
                target: Some(21),
            },
        };
        let mut fit = AspectDraft {
            receipt: Some(AspectReceipt {
                request: request.clone(),
                extent: [320, 180],
                witness,
            }),
            ..Default::default()
        };
        assert_eq!(fit.profile_to_write(&raw, context)?, raw);
        let factors = fit.eligibility(context, &raw).unwrap().1;
        assert_eq!(factors[0], 1.0);
        assert_eq!(factors[1], 81.0 / 256.0);
        fit.set_active(context.choice, true);
        let candidate = fit.profile_to_write(&raw, context)?;
        assert_eq!(candidate.similarity, raw.similarity);
        assert_eq!(candidate.samples[0], raw.samples[0]);
        assert_eq!(
            candidate.samples[1].y,
            aspect_axes(&raw.samples[1], Some(factors))[1]
        );
        assert_eq!(raw.samples[1].y, -0.1);
        assert_eq!(candidate, fit.profile_to_write(&raw, context)?);
        fit.set_active(context.choice, false);
        assert_eq!(fit.profile_to_write(&raw, context)?, raw);
        Ok(())
    }

    #[test]
    fn aspect_receipt_refuses_stale_inputs_and_canvas_and_is_not_inferred_on_copy() -> Result<()> {
        let raw = observed_profile();
        let dir = tempfile::tempdir()?;
        let (source, witness) = aspect_test_source(dir.path(), "landscape.mov")?;
        let request = AnalysisRequest {
            origin: AnalysisOrigin {
                source,
                mode: AnalysisMode::Background,
            },
            start_ms: 250,
            duration_ms: 1000,
        };
        let context = AspectContext {
            source: Some(request.origin.source.as_path()),
            range: (250, 1000),
            mode: AnalysisMode::Background,
            choice: AspectChoice {
                canvas: [180, 320],
                target: Some(21),
            },
        };
        let mut ui = MotionDnaUi::default();
        ui.use_profile(raw.clone(), Some(request.origin.clone()));
        ui.aspect.receipt = Some(AspectReceipt {
            request: request.clone(),
            extent: [320, 180],
            witness,
        });
        ui.aspect.set_active(context.choice, true);
        for stale in [
            AspectContext {
                range: (251, 1000),
                ..context
            },
            AspectContext {
                source: Some(Path::new("other.mov")),
                ..context
            },
            AspectContext {
                mode: AnalysisMode::SubjectRoi,
                ..context
            },
            AspectContext {
                choice: AspectChoice {
                    canvas: [160, 320],
                    ..context.choice
                },
                ..context
            },
            AspectContext {
                choice: AspectChoice {
                    target: Some(22),
                    ..context.choice
                },
                ..context
            },
        ] {
            assert!(ui.aspect.profile_to_write(&raw, stale).is_err());
        }
        let mut disabled = raw.clone();
        disabled.similarity.as_mut().unwrap().translation_enabled = false;
        assert!(ui.aspect.eligibility(context, &disabled).is_none());
        let mut zero = raw.clone();
        zero.samples[1].x = 0.0;
        zero.samples[1].y = 0.0;
        assert!(ui.aspect.eligibility(context, &zero).is_none());
        ui.aspect.retire_if_stale(
            AspectChoice {
                canvas: [160, 320],
                ..context.choice
            },
            true,
        );
        assert!(ui.aspect.active.is_none() && ui.aspect.reset_notice);
        assert!(ui.aspect.receipt.is_some());
        assert!(ui.aspect.profile_to_write(&raw, context).is_err());
        ui.aspect.set_active(context.choice, false);
        assert_eq!(ui.aspect.profile_to_write(&raw, context)?, raw);
        ui.observed = Some(MotionBinding {
            profile: raw.clone(),
            strength: 1.0,
        });
        ui.copy_attached();
        assert!(ui.aspect.eligibility(context, &raw).is_none());
        ui.use_profile(raw, None);
        assert!(ui.aspect.receipt.is_none());
        Ok(())
    }

    #[test]
    fn scale_display_retains_neutral_and_exact_endpoints() {
        for (pct, log2) in [(50.0, -1.0), (100.0, 0.0), (200.0, 1.0)] {
            assert_eq!(log2_scale(pct), log2);
            assert_eq!(scale_percent(log2), pct);
        }
        let pct = 135.0;
        assert!((scale_percent(log2_scale(pct)) - pct).abs() < 1e-4);
    }

    #[test]
    fn historical_label_and_observed_ticks_survive_clip_point_edits() -> Result<()> {
        let mut old = profile(0.2);
        assert_eq!(profile_label(&old), ".kmotion v2 · расчётная сетка");
        assert_eq!(old.curve_tick(1), 1_000);
        let historical = old.clone();
        old.samples[1].at_ms = 83;
        let clock = MotionSourceClock {
            time_base_num: 1,
            time_base_den: 24_000,
            first_pts: 431,
            ticks: vec![0, 2_001],
        };
        old.similarity.as_mut().unwrap().source_clock = Some(clock.clone());
        old.validate()?;
        assert_eq!(profile_label(&old), ".kmotion v3 · исходные PTS");
        assert!(point_summary(&old.samples[1], true).starts_with("~83 мс"));
        assert_eq!(old.curve_tick(1), 2_001);
        assert!(old.gap_at_most_ms(0, 1, 84));
        assert!(!old.gap_at_most_ms(0, 1, 83));
        old.samples[1].x = -0.3;
        let similarity = old.similarity.as_mut().unwrap();
        similarity.samples[1].roll_deg = -10.0;
        similarity.zoom_enabled = false;
        assert_eq!(source_clock(&old), Some(&clock));
        old.validate()?;
        assert!(source_clock(&historical).is_none());
        Ok(())
    }

    #[test]
    fn analysis_selector_is_detached_and_new_fit_preserves_channel_preferences() -> Result<()> {
        let mut ui = MotionDnaUi::default();
        let mut original = profile(0.24);
        original.similarity.as_mut().unwrap().zoom_enabled = false;
        original.validate()?;
        ui.use_profile(original.clone(), None);
        ui.working.as_mut().unwrap().strength = 0.76;
        ui.analysis_mode = AnalysisMode::Similarity;
        assert_eq!(ui.working.as_ref().unwrap().profile, original);
        let next = profile(-0.25);
        next.validate()?;
        ui.use_profile(
            next,
            Some(AnalysisOrigin {
                source: "other-reference.mp4".into(),
                mode: AnalysisMode::Similarity,
            }),
        );
        let working = ui.working.as_ref().unwrap();
        let similarity = working.profile.similarity.as_ref().unwrap();
        assert!(!similarity.zoom_enabled);
        assert_eq!(similarity.samples[1].log2_zoom, -0.25);
        assert_eq!(working.strength, 0.76);
        assert!(working.profile.has_measurement());
        assert_eq!(
            curve_values(&working.profile, 1, CurveView::Zoom)[0],
            Some((-0.25, ZOOM_COLOR, false))
        );
        assert_eq!(similarity.samples[0].log2_zoom, 0.0);
        assert!(ui.observed.is_none());
        Ok(())
    }

    #[test]
    fn subject_profile_never_inherits_zoom_or_roll_switches() -> Result<()> {
        let mut ui = MotionDnaUi::default();
        let mut prior = profile(0.2);
        prior.similarity.as_mut().unwrap().translation_enabled = false;
        ui.use_profile(prior, None);
        ui.working.as_mut().unwrap().strength = 0.79;
        let mut roi = profile(0.0);
        let metadata = roi.similarity.as_mut().unwrap();
        for sample in &mut metadata.samples {
            sample.roll_deg = 0.0;
        }
        metadata.source_clock = Some(MotionSourceClock {
            time_base_num: 1,
            time_base_den: 1000,
            first_pts: 9,
            ticks: vec![0, 1000],
        });
        let clock = metadata.source_clock.clone();
        ui.use_profile(
            roi,
            Some(AnalysisOrigin {
                source: "/roi.mp4".into(),
                mode: AnalysisMode::SubjectRoi,
            }),
        );
        let result = ui.working.as_ref().unwrap();
        let metadata = result.profile.similarity.as_ref().unwrap();
        assert!(metadata.translation_enabled);
        assert!(!metadata.zoom_enabled && !metadata.roll_enabled);
        assert_eq!(metadata.source_clock, clock);
        assert_eq!(result.strength, 0.79);
        result.profile.validate()?;
        Ok(())
    }

    #[test]
    fn background_result_never_overwrites_a_prior_draft_on_refusal_or_stale_work() -> Result<()> {
        let old_mode = AnalysisMode::Similarity;
        let new_mode = AnalysisMode::Background;
        assert!(AnalysisMode::default() == AnalysisMode::Translation);
        let dir = tempfile::tempdir()?;
        let (source, source_stamp) = aspect_test_source(dir.path(), "edge-source.mp4")?;
        let (prior_source, prior_stamp) = aspect_test_source(dir.path(), "prior-sample.mp4")?;
        let raster = AspectRaster {
            extent: [320, 180],
            witness: Some(source_stamp.clone()),
        };
        let prior_origin = AnalysisOrigin {
            source: prior_source,
            mode: old_mode,
        };
        let request = AnalysisRequest {
            origin: AnalysisOrigin {
                source: source.clone(),
                mode: new_mode,
            },
            start_ms: 20,
            duration_ms: 1200,
        };
        let mut ui = MotionDnaUi {
            open: true,
            analysis_mode: new_mode,
            start_ms: 20,
            duration_ms: 1200,
            ..Default::default()
        };
        let mut old = profile(0.25);
        old.similarity.as_mut().unwrap().zoom_enabled = false;
        ui.use_profile(old, Some(prior_origin.clone()));
        let old_aspect = AspectReceipt {
            request: AnalysisRequest {
                origin: prior_origin.clone(),
                start_ms: 0,
                duration_ms: 1000,
            },
            extent: [320, 180],
            witness: prior_stamp,
        };
        ui.aspect.receipt = Some(old_aspect.clone());
        ui.working.as_mut().unwrap().strength = 0.73;
        let before = ui.working.clone();
        let mut update = profile(-0.15);
        update.similarity.as_mut().unwrap().source_clock = Some(MotionSourceClock {
            time_base_num: 1,
            time_base_den: 1000,
            first_pts: 100,
            ticks: vec![0, 1000],
        });
        update.validate()?;

        ui.complete_analysis(
            request.clone(),
            Some(&source),
            false,
            Err(anyhow::anyhow!("no side agreement")),
        );
        assert!(ui
            .status
            .as_ref()
            .is_some_and(|(reason, error)| *error && reason.contains("Фон по краям не измерен")));
        assert_eq!(ui.working, before);
        assert!(ui.analyzed.as_ref() == Some(&prior_origin));
        assert!(ui.aspect.receipt.as_ref() == Some(&old_aspect));

        ui.complete_analysis(
            request.clone(),
            Some(&source),
            true,
            Ok((update.clone(), Some(raster.clone()))),
        );
        assert_eq!(ui.working, before);
        ui.complete_analysis(
            request.clone(),
            None,
            false,
            Ok((update.clone(), Some(raster.clone()))),
        );
        assert_eq!(ui.working, before);
        ui.analysis_mode = old_mode;
        ui.complete_analysis(
            request.clone(),
            Some(&source),
            false,
            Ok((update.clone(), Some(raster.clone()))),
        );
        assert_eq!(ui.working, before);
        assert!(ui.analyzed.as_ref() == Some(&prior_origin));

        ui.analysis_mode = new_mode;
        ui.duration_ms += 1;
        ui.complete_analysis(
            request.clone(),
            Some(&source),
            false,
            Ok((update.clone(), Some(raster.clone()))),
        );
        assert_eq!(ui.working, before);
        assert!(ui.aspect.receipt.as_ref() == Some(&old_aspect));
        ui.duration_ms -= 1;
        ui.complete_analysis(
            request.clone(),
            Some(&source),
            false,
            Ok((update.clone(), Some(raster))),
        );
        assert!(
            ui.aspect.receipt.as_ref()
                == Some(&AspectReceipt {
                    request,
                    extent: [320, 180],
                    witness: source_stamp,
                })
        );
        assert!(ui.aspect.active.is_none());
        let fitted = ui.working.as_ref().unwrap();
        assert_eq!(fitted.strength, 0.73);
        assert!(!fitted.profile.similarity.as_ref().unwrap().zoom_enabled);
        assert_eq!(source_clock(&fitted.profile), source_clock(&update));
        ui.analysis_mode = AnalysisMode::Translation;
        assert!(ui
            .analyzed
            .as_ref()
            .is_some_and(|origin| origin.mode == new_mode));
        ui.use_profile(update, None);
        assert!(ui.analyzed.is_none());
        Ok(())
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum InspectorTab {
    #[default]
    Video,
    Speed,
    Animation,
}

pub(super) fn inspector_tabs(
    ui: &mut egui::Ui,
    selection: Option<Selection>,
    route: Option<&str>,
) -> InspectorTab {
    let primary = matches!(selection, Some(Selection::Video(_)));
    let overlay = matches!(selection, Some(Selection::Overlay(_)));
    let id = egui::Id::new("kadrs12.inspector-tab");
    let (previous, mut current) = ui.ctx().data(|d| {
        d.get_temp::<(Option<Selection>, InspectorTab)>(id)
            .unwrap_or_default()
    });
    if previous != selection {
        current = InspectorTab::Video;
    }
    current = match route {
        Some("animation") if overlay => InspectorTab::Animation,
        Some("blur" | "transition" | "color") => InspectorTab::Video,
        _ => current,
    };
    if primary || overlay {
        ui.horizontal_wrapped(|ui| {
            for (tab, label, enabled, tip) in [
                (InspectorTab::Video, "Видео", true, ""),
                (
                    InspectorTab::Speed,
                    "Скорость",
                    primary,
                    "Скорость редактируется на основной дорожке V1.",
                ),
                (
                    InspectorTab::Animation,
                    "Анимация",
                    overlay,
                    "Анимация доступна для видеослоёв V2 и выше.",
                ),
            ] {
                let active = tab == current;
                let text = Rich::new(label).strong().color(if active {
                    design::MINT
                } else {
                    design::TEXT
                });
                let button = egui::Button::new(text)
                    .frame(false)
                    .min_size(egui::vec2(60.0, 27.0));
                let response = ui.add_enabled(enabled, button).on_disabled_hover_text(tip);
                if active {
                    let rect = response.rect.shrink2(egui::vec2(4.0, 1.0));
                    ui.painter().line_segment(
                        [rect.left_bottom(), rect.right_bottom()],
                        egui::Stroke::new(2.0_f32, design::MINT),
                    );
                }
                if response.clicked() {
                    current = tab;
                }
            }
        });
        ui.separator();
    }
    ui.ctx()
        .data_mut(|d| d.insert_temp(id, (selection, current)));
    current
}

pub(super) fn inspector_section<R>(
    ui: &mut egui::Ui,
    label: &str,
    id: u64,
    default_open: bool,
    route_here: bool,
    body: impl FnOnce(&mut egui::Ui) -> R,
) {
    let response = egui::CollapsingHeader::new(Rich::new(label).strong())
        .id_salt((id, label))
        .default_open(default_open)
        .open(route_here.then_some(true))
        .show(ui, body);
    if route_here {
        response
            .header_response
            .scroll_to_me(Some(egui::Align::Min));
    }
}

pub(super) fn reveal_grade(ui: &mut egui::Ui, id: u64) {
    let (_, anchor) = ui.allocate_space(egui::Vec2::ZERO);
    ui.scroll_to_rect(anchor, Some(egui::Align::Min));
    let id = ui.make_persistent_id(egui::Id::new(("grade", id)));
    let mut state =
        egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, true);
    state.set_open(true);
    state.store(ui.ctx());
}

/// Static transform edits use the same validated transform key as animation,
/// but never collapse existing animated keys into a single pose.
pub(super) fn overlay_affine(ui: &mut egui::Ui, fx: &mut TransformFx, crop: bool) {
    if fx.keys.len() > 1 {
        ui.weak(if crop {
            "Кадрирование задано ключами на вкладке «Анимация»."
        } else {
            "Масштаб и поворот заданы ключами на вкладке «Анимация»."
        });
        return;
    }
    let initial = fx.keys.first().copied().unwrap_or_default();
    let mut key = initial;
    if crop {
        ui.label("Кадрирование • прозрачный край");
        let max_left = (0.99 - key.crop.right).max(0.0);
        let max_top = (0.99 - key.crop.bottom).max(0.0);
        ui.add(egui::Slider::new(&mut key.crop.left, 0.0..=max_left).text("Слева"));
        ui.add(egui::Slider::new(&mut key.crop.top, 0.0..=max_top).text("Сверху"));
        let max_right = (0.99 - key.crop.left).max(0.0);
        let max_bottom = (0.99 - key.crop.top).max(0.0);
        ui.add(egui::Slider::new(&mut key.crop.right, 0.0..=max_right).text("Справа"));
        ui.add(egui::Slider::new(&mut key.crop.bottom, 0.0..=max_bottom).text("Снизу"));
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.label("Масштаб");
            let mut percent = key.scale * 100.0;
            if ui
                .add(
                    egui::DragValue::new(&mut percent)
                        .range(MIN_SCALE * 100.0..=MAX_SCALE * 100.0)
                        .speed(1.0)
                        .fixed_decimals(0)
                        .suffix("%"),
                )
                .changed()
            {
                key.scale = percent / 100.0;
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Поворот");
            ui.add(
                egui::DragValue::new(&mut key.rotation_deg)
                    .range(-MAX_ROTATION_DEG..=MAX_ROTATION_DEG)
                    .speed(1.0)
                    .fixed_decimals(0)
                    .suffix("°"),
            );
        });
    }
    if key != initial {
        if let Err(error) = fx.set_key(key) {
            ui.colored_label(C::LIGHT_RED, format!("{error:#}"));
        }
    }
}
