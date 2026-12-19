use super::*;
use kadrs::impact::{
    ImpactPreset, ImpactPulse, BUILTIN_IMPACT_PRESETS, IMPACT_SAMPLE_RATE, MAX_IMPACT_PULSES,
    MAX_IMPACT_SAMPLE, MAX_IMPACT_SPAN_SAMPLES,
};

use kadrs::impact_catalog::CATALOG;
use kadrs::impact_catalog_draft::CatalogDraft;
use kadrs::impact_duck_offset::{ImpactDuckOffset, MAX_IMPACT_DUCK_OFFSET_SAMPLES};
use kadrs::impact_flash_offset::{ImpactFlashOffset, MAX_IMPACT_FLASH_OFFSET_SAMPLES};
use kadrs::impact_preview::{
    impact_x_has_visible_frames, render_impact_ab, render_impact_catalog_ab, render_impact_x_ab,
    ImpactAbFrame, ImpactXAb,
};
use kadrs::impact_v2::{
    plan_impact_from_beats, plan_impact_from_motion, read_impact_manual_preset,
    write_impact_manual_preset_new, write_impact_preset_fx_new, ImpactBeatDraft, ImpactBeatRequest,
    ImpactChroma, ImpactChromaDirection, ImpactManualPreset, ImpactMotionDraft,
    ImpactMotionRequest, ImpactPresetFx,
};
use kadrs::impact_x_displacement::{ImpactXDisplacement, MAX_IMPACT_X_PERMILLE};
use kadrs::motion_impact::DEFAULT_ACCELERATION_THRESHOLD;

const MODAL_ID: &str = "kadrs.impact.v14";
const SAMPLES_PER_MS: u64 = IMPACT_SAMPLE_RATE as u64 / 1000;
const FLASH_COLOR: C = design::TITLE;
const SHIFTED_FLASH_PLOT_COLOR: C = C::from_rgb(255, 157, 63);
const DUCK_COLOR: C = design::VIDEO;

#[derive(Default)]
pub(super) struct ImpactUi {
    open: bool,
    editing: Option<Draft>,
    manual_stamp: Option<Stamp>,
    selected: Option<u64>,
    status: Option<(String, bool)>,
    mode: Mode,
    beat: BeatControls,
    motion: MotionControls,
    motion_scope: Option<(Stamp, Option<u64>)>,
    review: Option<Review>,
    catalog: Option<CatalogEdit>,
    x_edit: Option<XEdit>,
    preview_job: Option<PreviewJob>,
    serial: u64,
}

impl Drop for ImpactUi {
    fn drop(&mut self) {
        self.cancel_preview();
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Manual,
    Beats,
    Motion,
    Catalog,
    X,
}

#[derive(Clone, Copy, PartialEq)]
struct ChromaControls {
    amount: u8,
    direction: ImpactChromaDirection,
    offset_samples: i32,
}
impl Default for ChromaControls {
    fn default() -> Self {
        Self {
            amount: 0,
            direction: ImpactChromaDirection::Right,
            offset_samples: 0,
        }
    }
}
impl ChromaControls {
    fn from_effect(effect: Option<ImpactChroma>) -> Self {
        effect.map_or_else(Self::default, |effect| Self {
            amount: effect.amount,
            direction: effect.direction,
            offset_samples: effect.offset_samples,
        })
    }

    fn effect(self) -> Option<ImpactChroma> {
        (self.amount > 0).then_some(ImpactChroma {
            amount: self.amount,
            direction: self.direction,
            offset_samples: self.offset_samples,
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
struct BeatControls {
    start_ms: u64,
    end_ms: u64,
    stride: u8,
    shape_index: usize,
    chroma: ChromaControls,
    confirmed: bool,
}
impl Default for BeatControls {
    fn default() -> Self {
        Self::new(0)
    }
}
impl BeatControls {
    fn new(duration_ms: u64) -> Self {
        Self {
            start_ms: 0,
            end_ms: duration_ms,
            stride: 1,
            shape_index: 0,
            chroma: ChromaControls::default(),
            confirmed: false,
        }
    }

    fn request(self) -> Result<ImpactBeatRequest> {
        anyhow::ensure!(self.confirmed, "Сначала подтвердите сохранённые маркеры.");
        anyhow::ensure!(
            self.start_ms < self.end_ms,
            "Начало диапазона должно быть раньше конца."
        );
        Ok(ImpactBeatRequest {
            start_sample: samples_for_ms(self.start_ms),
            end_sample: samples_for_ms(self.end_ms),
            stride: self.stride,
            preset: ImpactPresetFx {
                shape: BUILTIN_IMPACT_PRESETS[self.shape_index].1,
                chroma: self.chroma.effect(),
            },
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
struct MotionControls {
    acceleration: f64,
    separation_ms: u64,
    shape_index: usize,
    chroma: ChromaControls,
    confirmed: bool,
}
impl Default for MotionControls {
    fn default() -> Self {
        Self {
            acceleration: DEFAULT_ACCELERATION_THRESHOLD,
            separation_ms: 300,
            shape_index: 0,
            chroma: ChromaControls::default(),
            confirmed: false,
        }
    }
}

impl MotionControls {
    fn request(self, overlay_id: u64) -> Result<ImpactMotionRequest> {
        anyhow::ensure!(
            self.confirmed,
            "Сначала подтвердите текущую кривую Motion DNA."
        );
        anyhow::ensure!(
            (0.1..=30.0).contains(&self.acceleration),
            "Порог ускорения: от 0,1 до 30."
        );
        anyhow::ensure!(
            (100..=1000).contains(&self.separation_ms),
            "Расстояние между пиками: от 100 до 1000 мс."
        );
        Ok(ImpactMotionRequest {
            overlay_id,
            min_acceleration: self.acceleration,
            min_separation_samples: samples_for_ms(self.separation_ms),
            preset: ImpactPresetFx {
                shape: BUILTIN_IMPACT_PRESETS[self.shape_index].1,
                chroma: self.chroma.effect(),
            },
        })
    }
}

struct MotionSource {
    overlay_id: Option<u64>,
    title: Option<String>,
    issue: Option<String>,
}

struct Stamp {
    rev: u64,
    file: Option<PathBuf>,
}
impl Stamp {
    fn of(app: &Studio) -> Self {
        Self {
            rev: app.rev,
            file: app.file.clone(),
        }
    }
    fn matches(&self, app: &Studio) -> bool {
        self.rev == app.rev && self.file == app.file
    }
}

struct Review {
    stamp: Stamp,
    draft: ReviewDraft,
    chosen: usize,
    frame: Option<PaintedPair>,
}
impl Review {
    fn peak(&self) -> u64 {
        self.draft.peak(self.chosen)
    }

    fn matches(&self, app: &Studio) -> bool {
        self.stamp.matches(app)
            && match &self.draft {
                ReviewDraft::Beats(_) => true,
                ReviewDraft::Motion { overlay_id, .. } => {
                    app.impact_selected_overlay() == Some(*overlay_id)
                }
            }
    }
}

enum ReviewDraft {
    Beats(ImpactBeatDraft),
    Motion {
        overlay_id: u64,
        draft: ImpactMotionDraft,
    },
}
impl ReviewDraft {
    fn len(&self) -> usize {
        match self {
            Self::Beats(draft) => draft.picked_peaks.len(),
            Self::Motion { draft, .. } => draft.picked_peaks.len(),
        }
    }

    fn peak(&self, index: usize) -> u64 {
        match self {
            Self::Beats(draft) => draft.picked_peaks[index],
            Self::Motion { draft, .. } => draft.picked_peaks[index].sample,
        }
    }

    fn preview_timeline(&self, timeline: &Timeline) -> Result<Timeline> {
        match self {
            Self::Beats(draft) => draft.preview_timeline(timeline),
            Self::Motion { draft, .. } => draft.preview_timeline(timeline),
        }
    }

    fn apply(&self, timeline: &mut Timeline) -> Result<usize> {
        match self {
            Self::Beats(draft) => draft.apply(timeline),
            Self::Motion { draft, .. } => draft.apply(timeline),
        }
    }
}

struct PaintedPair {
    peak: u64,
    ordinal: u64,
    fps: u32,
    before: egui::TextureHandle,
    after: egui::TextureHandle,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreviewKind {
    Planned,
    Catalog,
    X,
}

enum PreviewInput {
    Planned(Timeline),
    Catalog(CatalogValues),
    X {
        after: Timeline,
        binding: ImpactXDisplacement,
    },
}

enum PreviewOutput {
    Planned(ImpactAbFrame),
    Catalog {
        values: CatalogValues,
        draft: CatalogDraft,
        frame: Option<ImpactAbFrame>,
    },
    X {
        binding: ImpactXDisplacement,
        result: ImpactXAb,
    },
}

struct XEdit {
    stamp: Stamp,
    marker: Option<u64>,
    text: String,
    review: Option<XReview>,
}

impl XEdit {
    fn new(stamp: Stamp, marker: Option<u64>, current: Option<ImpactXDisplacement>) -> Self {
        let text = current
            .filter(|binding| Some(binding.pulse_id()) == marker)
            .map_or_else(|| "0".into(), |binding| signed_x(binding.permille()));
        Self {
            stamp,
            marker,
            text,
            review: None,
        }
    }

    fn accepts(&self, binding: ImpactXDisplacement) -> bool {
        self.marker == Some(binding.pulse_id())
            && parse_x(&self.text).ok() == Some(binding.permille())
    }
}

struct XReview {
    binding: ImpactXDisplacement,
    pair: PaintedPair,
    source: ImpactXAb,
    same_pixels: bool,
}

fn signed_x(permille: i16) -> String {
    if permille > 0 {
        format!("+{permille}")
    } else {
        permille.to_string()
    }
}

fn parse_x(raw: &str) -> Result<i16> {
    let (negative, digits) =
        if let Some(digits) = raw.strip_prefix('-').or_else(|| raw.strip_prefix('−')) {
            (true, digits)
        } else {
            (false, raw.strip_prefix('+').unwrap_or(raw))
        };
    anyhow::ensure!(
        (1..=3).contains(&digits.len()) && digits.bytes().all(|byte| byte.is_ascii_digit()),
        "Введите целое число от −100 до +100 ‰ ширины."
    );
    let n: i16 = digits.parse()?;
    anyhow::ensure!(
        n <= MAX_IMPACT_X_PERMILLE,
        "Смещение вне диапазона −100…+100 ‰ ширины."
    );
    Ok(if negative { -n } else { n })
}

/// The lock protects this picture channel's envelope, not independent Flash,
/// Chroma, or Duck values. The model additionally enforces it at publication.
fn impact_x_locked(cut: &Timeline) -> bool {
    cut.track_locks.v1_edit || !cut.track_locks.video_edit.is_empty()
}

fn changes_x_envelope(before: ImpactPulse, after: ImpactPulse) -> bool {
    before.peak_sample != after.peak_sample
        || before.attack_samples != after.attack_samples
        || before.hold_samples != after.hold_samples
        || before.decay_samples != after.decay_samples
        || before.intensity != after.intensity
}

struct PreviewJob {
    serial: u64,
    peak: u64,
    kind: PreviewKind,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<PreviewOutput>>,
}

/// Current authenticated, visibly stopped Program, not the rounded ruler time.
#[derive(Clone, PartialEq)]
struct CatalogAnchor {
    rev: u64,
    file: Option<PathBuf>,
    bake: PathBuf,
    frame: u64,
    clock: ProgramClock,
    at_ms: u64,
    quality: PreviewQuality,
}

impl CatalogAnchor {
    fn sample(&self) -> Result<u64> {
        catalog_frame_sample(self.frame, self.clock.fps())
    }
}

fn catalog_frame_sample(frame: u64, fps: u32) -> Result<u64> {
    anyhow::ensure!(
        matches!(fps, 24 | 60 | 120),
        "Для каталога нужны 24, 60 или 120 кадр/с."
    );
    let offset = frame
        .checked_mul(u64::from(IMPACT_SAMPLE_RATE / fps))
        .context("Точная позиция кадра вышла за пределы.")?;
    anyhow::ensure!(
        offset < MAX_IMPACT_SAMPLE,
        "Кадр за пределами шкалы Impact."
    );
    Ok(offset)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct CatalogValues {
    peak: u64,
    preset: ImpactPresetFx,
}

struct CatalogEdit {
    anchor: CatalogAnchor,
    entry: usize,
    draft: Draft,
    review: Option<CatalogReview>,
}

impl CatalogEdit {
    fn values(&self) -> Result<CatalogValues> {
        let peak = self
            .draft
            .parsed_peak()
            .context("Введите целый неотрицательный номер сэмпла 48 кГц.")?;
        let preset = self.draft.preset_fx();
        preset.validate()?;
        Ok(CatalogValues { peak, preset })
    }
}

struct CatalogReview {
    values: CatalogValues,
    draft: CatalogDraft,
    verified: CatalogEvidence,
}

enum CatalogEvidence {
    Visual {
        pair: PaintedPair,
        same_pixels: bool,
    },
    AudioOnly,
}

struct Draft {
    pulse: ImpactPulse,
    peak_text: String,
    existing: bool,
    chroma: ChromaControls,
    duck_text: String,
    original_duck: Option<ImpactDuckOffset>,
    flash_text: String,
    original_flash: Option<ImpactFlashOffset>,
}

#[derive(Clone, Copy, Default)]
struct OffsetLocks {
    duck: bool,
    flash: bool,
}

const DUCK_EDIT_LOCKED: &str =
    "Снимите блокировку редактирования аудиодорожек, чтобы сдвинуть приглушение.";
const FLASH_EDIT_LOCKED: &str =
    "Снимите блокировку редактирования V1 и видеодорожек PiP, чтобы сдвинуть вспышку.";

impl OffsetLocks {
    fn for_timeline(cut: &Timeline) -> Self {
        Self {
            duck: !cut.track_locks.audio_edit.is_empty(),
            flash: cut.track_locks.v1_edit || !cut.track_locks.video_edit.is_empty(),
        }
    }

    fn permits_removal(
        self,
        duck: Option<ImpactDuckOffset>,
        flash: Option<ImpactFlashOffset>,
    ) -> bool {
        !(self.duck && duck.is_some() || self.flash && flash.is_some())
    }
}

impl Draft {
    fn new(pulse: ImpactPulse, existing: bool) -> Self {
        Self {
            peak_text: pulse.peak_sample.to_string(),
            pulse,
            existing,
            chroma: ChromaControls::default(),
            duck_text: "0".into(),
            original_duck: None,
            flash_text: "0".into(),
            original_flash: None,
        }
    }

    fn set_peak(&mut self, peak: u64) {
        self.pulse.peak_sample = peak;
        self.peak_text = peak.to_string();
    }

    fn parsed_peak(&self) -> Option<u64> {
        self.peak_text.trim().parse().ok()
    }

    fn apply_preset(&mut self, preset: ImpactPreset) {
        self.pulse.attack_samples = preset.attack_samples;
        self.pulse.hold_samples = preset.hold_samples;
        self.pulse.decay_samples = preset.decay_samples;
        self.pulse.intensity = preset.intensity;
        self.pulse.flash = preset.flash;
        self.pulse.duck = preset.duck;
    }

    fn preset_fx(&self) -> ImpactPresetFx {
        ImpactPresetFx {
            shape: self.pulse.preset(),
            chroma: self.chroma.effect(),
        }
    }

    fn set_preset_fx(&mut self, preset: ImpactPresetFx) {
        self.apply_preset(preset.shape);
        self.chroma = ChromaControls::from_effect(preset.chroma);
    }

    fn manual_preset(&self) -> Result<ImpactManualPreset> {
        let fx = self.preset_fx();
        fx.validate()?;
        Ok(ImpactManualPreset {
            fx,
            duck_offset: parse_duck_offset(&self.duck_text)?,
            flash_offset: parse_flash_offset(&self.flash_text)?,
        })
    }

    fn set_manual_preset(&mut self, preset: ImpactManualPreset) {
        self.set_preset_fx(preset.fx);
        self.duck_text = preset
            .duck_offset
            .map_or(0, ImpactDuckOffset::samples)
            .to_string();
        self.flash_text = preset
            .flash_offset
            .map_or(0, ImpactFlashOffset::samples)
            .to_string();
    }

    fn checked(&self, locks: OffsetLocks) -> Result<(ImpactPulse, ImpactManualPreset)> {
        let peak = self
            .parsed_peak()
            .context("Пик в сэмплах должен быть целым неотрицательным числом.")?;
        let pulse = ImpactPulse {
            peak_sample: peak,
            ..self.pulse
        };
        pulse.validate()?;
        let preset = self.manual_preset()?;
        anyhow::ensure!(
            !locks.duck || preset.duck_offset == self.original_duck,
            "{DUCK_EDIT_LOCKED}"
        );
        anyhow::ensure!(
            !locks.flash || preset.flash_offset == self.original_flash,
            "{FLASH_EDIT_LOCKED}"
        );
        Ok((pulse, preset))
    }
}

/// Parse only a signed integer number of 48 kHz sample pairs, not milliseconds.
fn parse_offset_samples(raw: &str, channel: &str, limit: i32) -> Result<i32> {
    let (negative, digits) =
        if let Some(digits) = raw.strip_prefix('-').or_else(|| raw.strip_prefix('−')) {
            (true, digits)
        } else {
            (false, raw.strip_prefix('+').unwrap_or(raw))
        };
    anyhow::ensure!(
        (1..=4).contains(&digits.len()) && digits.bytes().all(|byte| byte.is_ascii_digit()),
        "Введите целое смещение {channel} от -{limit} до +{limit} сэмплов."
    );
    let magnitude = digits.parse::<i32>()?;
    anyhow::ensure!(
        magnitude <= limit,
        "Смещение {channel} вне диапазона -{limit}…+{limit} сэмплов."
    );
    Ok(if negative { -magnitude } else { magnitude })
}

fn parse_duck_offset(raw: &str) -> Result<Option<ImpactDuckOffset>> {
    let sample = parse_offset_samples(raw, "приглушения", MAX_IMPACT_DUCK_OFFSET_SAMPLES)?;
    (sample != 0)
        .then(|| ImpactDuckOffset::new(sample))
        .transpose()
}

fn parse_flash_offset(raw: &str) -> Result<Option<ImpactFlashOffset>> {
    let sample = parse_offset_samples(raw, "вспышки", MAX_IMPACT_FLASH_OFFSET_SAMPLES)?;
    (sample != 0)
        .then(|| ImpactFlashOffset::new(sample))
        .transpose()
}

#[derive(Clone, Copy)]
enum Action {
    Close,
    New,
    Select(u64),
    Remove(u64),
    Jump(u64),
    Apply,
    Import,
    Export,
    Mode(Mode),
    ReviewBeats,
    ReviewMotion,
    SelectPeak(usize),
    RenderReview,
    CancelReviewRender,
    RejectReview,
    ApplyReview,
    ChooseCatalog(usize),
    ReviewCatalog,
    CancelCatalogReview,
    RejectCatalog,
    ApplyCatalog,
    ExportCatalog,
    XSelect(u64),
    XRefresh,
    XReview,
    XCancel,
    XApply,
    XClear,
}

impl ImpactUi {
    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    pub(super) fn preview_busy(&self) -> bool {
        self.preview_job.is_some()
    }

    fn cancel_preview(&mut self) {
        self.serial = self.serial.wrapping_add(1);
        if let Some(job) = &self.preview_job {
            job.cancel.store(true, Ordering::Release);
        }
    }

    fn discard_review(&mut self) {
        self.review = None;
        self.cancel_preview();
    }

    fn discard_catalog(&mut self) {
        self.catalog = None;
        if self
            .preview_job
            .as_ref()
            .is_some_and(|job| job.kind == PreviewKind::Catalog)
        {
            self.cancel_preview();
        }
    }

    fn discard_catalog_review(&mut self) {
        if let Some(edit) = &mut self.catalog {
            edit.review = None;
        }
        if self
            .preview_job
            .as_ref()
            .is_some_and(|job| job.kind == PreviewKind::Catalog)
        {
            self.cancel_preview();
        }
    }

    fn discard_x_review(&mut self) {
        if let Some(edit) = &mut self.x_edit {
            edit.review = None;
        }
        if self
            .preview_job
            .as_ref()
            .is_some_and(|job| job.kind == PreviewKind::X)
        {
            self.cancel_preview();
        }
    }

    fn discard_x(&mut self) {
        self.discard_x_review();
        self.x_edit = None;
    }

    fn select(
        &mut self,
        pulse: ImpactPulse,
        chroma: Option<ImpactChroma>,
        duck: Option<ImpactDuckOffset>,
        flash: Option<ImpactFlashOffset>,
        stamp: Stamp,
    ) {
        self.selected = Some(pulse.id);
        let mut draft = Draft::new(pulse, true);
        draft.chroma = ChromaControls::from_effect(chroma);
        draft.duck_text = duck.map_or(0, ImpactDuckOffset::samples).to_string();
        draft.original_duck = duck;
        draft.flash_text = flash.map_or(0, ImpactFlashOffset::samples).to_string();
        draft.original_flash = flash;
        self.editing = Some(draft);
        self.manual_stamp = Some(stamp);
    }

    fn close(&mut self) {
        self.discard_review();
        self.discard_catalog();
        self.discard_x();
        self.motion_scope = None;
        self.motion.confirmed = false;
        self.open = false;
        self.editing = None;
        self.manual_stamp = None;
        self.status = None;
    }

    fn info(&mut self, message: impl Into<String>) {
        self.status = Some((message.into(), false));
    }

    fn error(&mut self, message: impl Into<String>) {
        self.status = Some((message.into(), true));
    }
}

impl Studio {
    fn select_impact_manual(&mut self, pulse: ImpactPulse) {
        let stamp = Stamp::of(self);
        let chroma = self.cut.impact_chroma.get(&pulse.id).copied();
        let duck = self.cut.impact_duck_offsets.get(&pulse.id).copied();
        let flash = self.cut.impact_flash_offsets.get(&pulse.id).copied();
        self.impact14.select(pulse, chroma, duck, flash, stamp);
    }

    pub(super) fn impact_open(&mut self, ctx: &egui::Context) {
        if self.impact14.open {
            return;
        }
        let cursor = cursor_sample(self.at, self.len());
        let next = self
            .impact14
            .selected
            .and_then(|id| self.cut.impact_pulses.iter().find(|pulse| pulse.id == id))
            .or_else(|| {
                self.cut
                    .impact_pulses
                    .iter()
                    .min_by_key(|pulse| pulse.peak_sample.abs_diff(cursor))
            })
            .copied();
        self.impact14.discard_catalog();
        self.impact14.discard_x();
        self.impact14.open = true;
        self.impact14.mode = Mode::Manual;
        self.impact14.beat = BeatControls::new(self.len());
        self.impact14.motion = MotionControls::default();
        self.impact14.motion_scope = None;
        self.impact14.status = None;
        self.impact14.editing = None;
        self.impact14.manual_stamp = None;
        if let Some(pulse) = next {
            self.select_impact_manual(pulse);
        }
        ctx.request_repaint();
    }

    pub(super) fn impact_open_at(&mut self, ctx: &egui::Context, id: u64) {
        if let Some(pulse) = self.cut.impact_pulses.iter().find(|pulse| pulse.id == id) {
            if !self.impact14.open {
                self.impact14.beat = BeatControls::new(self.len());
                self.impact14.motion = MotionControls::default();
            }
            self.impact14.motion_scope = None;
            self.impact14.motion.confirmed = false;
            self.impact14.discard_review();
            self.impact14.discard_catalog();
            self.impact14.discard_x();
            self.impact14.open = true;
            self.impact14.mode = Mode::Manual;
            self.impact14.status = None;
            self.select_impact_manual(*pulse);
            ctx.request_repaint();
        }
    }

    pub(super) fn impact_window(&mut self, ctx: &egui::Context) {
        let catalog_anchor = (self.impact14.mode == Mode::Catalog)
            .then(|| self.impact_catalog_anchor())
            .flatten();
        if self
            .impact14
            .catalog
            .as_ref()
            .is_some_and(|edit| catalog_anchor.as_ref() != Some(&edit.anchor))
        {
            self.impact14.discard_catalog();
            self.impact14
                .error("Показанный Program или проект изменился. Снова выберите рецепт на паузе.");
        }
        if self
            .impact14
            .x_edit
            .as_ref()
            .is_some_and(|edit| !edit.stamp.matches(self))
        {
            self.impact14.discard_x();
            self.impact14
                .error("Проект изменился. Обновите маркер для X и проверьте его снова.");
        }
        self.poll_impact_preview(ctx);
        if self
            .impact14
            .review
            .as_ref()
            .is_some_and(|review| !review.matches(self))
        {
            self.impact14.discard_review();
            self.impact14
                .error("Проект изменился. Проверьте план ещё раз.");
        }
        if !self.impact14.open {
            return;
        }
        let motion_source = if self.impact14.mode == Mode::Motion {
            let overlay_id = self.impact_selected_overlay();
            if !self
                .impact14
                .motion_scope
                .as_ref()
                .is_some_and(|(stamp, id)| stamp.matches(self) && *id == overlay_id)
            {
                self.impact14.motion_scope = Some((Stamp::of(self), overlay_id));
                self.impact14.motion.confirmed = false;
            }
            Some(self.impact_motion_source())
        } else {
            None
        };
        let duration = samples_for_ms(self.len());
        let cursor = cursor_sample(self.at, self.len());
        let pulses = &self.cut.impact_pulses;
        let offset_locks = OffsetLocks::for_timeline(&self.cut);
        let x_current = self.cut.impact_x_displacement;
        let x_locked = impact_x_locked(&self.cut);
        let x_exporting = self.progress.is_some();
        let manual_current = self
            .impact14
            .manual_stamp
            .as_ref()
            .is_some_and(|stamp| stamp.matches(self));
        let screen = ctx.screen_rect();
        let width = (screen.width() - 52.0).clamp(
            280.0,
            if self.impact14.mode != Mode::Manual {
                844.0
            } else {
                550.0
            },
        );
        let max_body = (screen.height() - 190.0).clamp(150.0, 635.0);
        let frame = egui::Frame::popup(&ctx.style())
            .fill(design::PANEL)
            .stroke(egui::Stroke::new(1.0_f32, design::LINE))
            .corner_radius(6_u8)
            .inner_margin(16);
        let response = egui::Modal::new(egui::Id::new(MODAL_ID))
            .frame(frame)
            .backdrop_color(C::from_black_alpha(154))
            .show(ctx, |ui| {
                ui.set_width(width);
                show_impact(
                    ui,
                    &mut self.impact14,
                    pulses,
                    self.cut.beat_markers.len(),
                    motion_source.as_ref(),
                    catalog_anchor.as_ref(),
                    duration,
                    cursor,
                    max_body,
                    offset_locks,
                    manual_current,
                    x_current,
                    x_locked,
                    x_exporting,
                )
            });
        let close = response.should_close();
        let action = if close && matches!(self.impact14.mode, Mode::Catalog | Mode::X) {
            Some(Action::Close)
        } else {
            response.inner.or_else(|| close.then_some(Action::Close))
        };
        if let Some(action) = action {
            self.impact_action(ctx, action);
        }
    }

    fn review_impact_beats(&mut self) {
        self.impact14.discard_review();
        let result = self
            .impact14
            .beat
            .request()
            .and_then(|request| plan_impact_from_beats(&self.cut, request));
        match result {
            Ok(draft) if !draft.picked_peaks.is_empty() => {
                self.impact14.review = Some(Review {
                    stamp: Stamp::of(self),
                    draft: ReviewDraft::Beats(draft),
                    chosen: 0,
                    frame: None,
                });
                self.impact14.status = None;
            }
            Ok(_) => self
                .impact14
                .error("Нет подходящих пиков. Таймлайн не изменён."),
            Err(error) => self
                .impact14
                .error(format!("Не удалось проверить план: {error:#}")),
        }
    }

    fn impact_selected_overlay(&self) -> Option<u64> {
        if let Some(Selection::Overlay(id)) = self.choice {
            Some(id)
        } else {
            None
        }
    }

    fn impact_motion_source(&self) -> MotionSource {
        let overlay_id = self.impact_selected_overlay();
        let overlay = overlay_id.and_then(|id| self.cut.overlays.iter().find(|clip| clip.id == id));
        let title = overlay.map(|clip| format!("V2+ #{} · {}", clip.id, name(&clip.media.path)));
        let issue = match overlay {
            Some(clip) => motion_source_issue(&self.cut, clip.id),
            None => Some("Выберите клип V2+ на таймлайне, затем откройте Impact.".into()),
        };
        MotionSource {
            overlay_id,
            title,
            issue,
        }
    }

    fn review_impact_motion(&mut self) {
        self.impact14.discard_review();
        let source = self.impact_motion_source();
        if let Some(issue) = source.issue {
            self.impact14.error(issue);
            return;
        }
        let Some(overlay_id) = source.overlay_id else {
            return;
        };
        let result = self
            .impact14
            .motion
            .request(overlay_id)
            .and_then(|request| plan_impact_from_motion(&self.cut, request));
        match result {
            Ok(draft) if !draft.picked_peaks.is_empty() => {
                self.impact14.review = Some(Review {
                    stamp: Stamp::of(self),
                    draft: ReviewDraft::Motion { overlay_id, draft },
                    chosen: 0,
                    frame: None,
                });
                self.impact14.status = None;
            }
            Ok(_) => self
                .impact14
                .error("Нет подходящих пиков ускорения. Таймлайн не изменён."),
            Err(error) => self
                .impact14
                .error(format!("Не удалось проверить движение: {error:#}")),
        }
    }

    fn render_impact_review(&mut self, ctx: &egui::Context) {
        if self.impact14.preview_job.is_some() {
            return;
        }
        let Some(review) = self.impact14.review.as_ref() else {
            return;
        };
        if !review.matches(self) {
            self.impact14.discard_review();
            self.impact14
                .error("Проект изменился. Проверьте план ещё раз.");
            return;
        }
        let peak = review.peak();
        let after = match review.draft.preview_timeline(&self.cut) {
            Ok(timeline) => timeline,
            Err(error) => {
                self.impact14
                    .error(format!("Не удалось подготовить кадр: {error:#}"));
                return;
            }
        };
        self.spawn_impact_preview(ctx, peak, PreviewInput::Planned(after));
    }

    fn spawn_impact_preview(&mut self, ctx: &egui::Context, peak: u64, input: PreviewInput) {
        if self.impact14.preview_job.is_some() {
            return;
        }
        let tools = match self.tools() {
            Ok(tools) => tools,
            Err(error) => {
                self.impact14
                    .error(format!("Нет доступа к рендереру: {error:#}"));
                return;
            }
        };
        let kind = match &input {
            PreviewInput::Planned(_) => PreviewKind::Planned,
            PreviewInput::Catalog(_) => PreviewKind::Catalog,
            PreviewInput::X { .. } => PreviewKind::X,
        };
        if kind == PreviewKind::Catalog {
            if let Err(error) = CatalogDraft::preflight_capture(&self.cut) {
                self.impact14
                    .error(format!("Не удалось проверить рецепт: {error:#}"));
                return;
            }
        }
        let before = self.cut.clone();
        // Retire a completed plan picture only when starting its new render.
        if kind == PreviewKind::Planned {
            if let Some(review) = &mut self.impact14.review {
                review.frame = None;
            }
        }
        if let Some(cancel) = &self.draft_cancel {
            cancel.store(true, Ordering::Release);
        }
        let gate = self.render_gate.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.impact14.status = None;
        match thread::Builder::new()
            .name("kadrs-impact-ab".into())
            .spawn(move || {
                let result = (|| {
                    let _held = impact_render_gate(&gate, &token)?;
                    match input {
                        PreviewInput::Planned(after) => {
                            render_impact_ab(&tools, &before, &after, peak, &token)
                                .map(PreviewOutput::Planned)
                        }
                        PreviewInput::X { after, binding } => {
                            let result = render_impact_x_ab(&tools, &before, &after, &token)?;
                            Ok(PreviewOutput::X { binding, result })
                        }
                        PreviewInput::Catalog(values) => {
                            let draft = CatalogDraft::new(&before, values.peak, values.preset)?;
                            let after = draft.preview_timeline(&before)?;
                            let frame = render_impact_catalog_ab(
                                &tools,
                                &before,
                                &after,
                                draft.pulse().id,
                                &token,
                            )?;
                            Ok(PreviewOutput::Catalog {
                                values,
                                draft,
                                frame,
                            })
                        }
                    }
                })();
                let _ = tx.send(result);
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.impact14.preview_job = Some(PreviewJob {
                    serial: self.impact14.serial,
                    peak,
                    kind,
                    cancel,
                    rx,
                })
            }
            Err(error) => self.impact14.error(format!("Кадр A/B не запущен: {error}")),
        }
    }

    fn poll_impact_preview(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.impact14.preview_job else {
            return;
        };
        let result = match job.rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Рендерер завершился без кадра"))
            }
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            }
        };
        let job = self
            .impact14
            .preview_job
            .take()
            .expect("polled Impact frame");
        if job.cancel.load(Ordering::Acquire)
            || job.serial != self.impact14.serial
            || !self.impact14.open
        {
            return;
        }
        if job.kind == PreviewKind::Catalog {
            self.finish_catalog_review(ctx, job.peak, result);
            return;
        }
        if job.kind == PreviewKind::X {
            self.finish_x_review(ctx, job.peak, result);
            return;
        }
        let valid = self
            .impact14
            .review
            .as_ref()
            .is_some_and(|review| review.matches(self) && review.peak() == job.peak);
        if !valid {
            return;
        }
        match result.and_then(|output| match output {
            PreviewOutput::Planned(frame) => painted_pair(ctx, job.peak, frame),
            _ => bail!("Получен результат другого режима Impact."),
        }) {
            Ok(pair) => {
                if let Some(review) = &mut self.impact14.review {
                    review.frame = Some(pair);
                }
            }
            Err(error) => self
                .impact14
                .error(format!("Кадр A/B не построен: {error:#}")),
        }
    }

    fn apply_impact_review(&mut self) {
        if self.impact14.preview_job.is_some() {
            return;
        }
        let Some(review) = self.impact14.review.take() else {
            return;
        };
        if !review.matches(self) {
            self.impact14
                .error("Проект изменился. Проверьте план ещё раз.");
            return;
        }
        if !review
            .frame
            .as_ref()
            .is_some_and(|frame| frame.peak == review.peak())
        {
            self.impact14.review = Some(review);
            self.impact14
                .error("Сначала постройте кадр A/B выбранного пика.");
            return;
        }
        match self.mutate(|cut| review.draft.apply(cut)) {
            Some(count) => {
                self.impact14.editing = None;
                self.impact14.selected = None;
                self.impact14.info(format!("Добавлено маркеров: {count}. Закройте окно, чтобы отменить всю правку за один шаг."));
                self.note(format!("Kadrs Impact: маркеров добавлено {count}."));
            }
            None => self.impact14.error(self.note.0.clone()),
        }
    }

    fn refresh_x_edit(&mut self, chosen: Option<u64>) {
        self.impact14.discard_x();
        let current = self.cut.impact_x_displacement;
        let marker = chosen
            .or_else(|| current.map(ImpactXDisplacement::pulse_id))
            .or(self.impact14.selected)
            .filter(|id| self.cut.impact_pulses.iter().any(|pulse| pulse.id == *id))
            .or_else(|| self.cut.impact_pulses.first().map(|pulse| pulse.id));
        self.impact14.x_edit = Some(XEdit::new(Stamp::of(self), marker, current));
        self.impact14.status = None;
    }

    fn x_candidate(&self) -> Result<ImpactXDisplacement> {
        let edit = self
            .impact14
            .x_edit
            .as_ref()
            .context("Обновите маркер для X.")?;
        anyhow::ensure!(
            self.impact14.mode == Mode::X && edit.stamp.matches(self),
            "Проект изменился. Обновите маркер для X."
        );
        anyhow::ensure!(
            !impact_x_locked(&self.cut),
            "Редактирование видеодорожек заблокировано."
        );
        let id = edit
            .marker
            .context("Сначала выберите существующий маркер.")?;
        let binding = ImpactXDisplacement::new(id, parse_x(&edit.text)?)?;
        if let Some(current) = self.cut.impact_x_displacement {
            anyhow::ensure!(
                current.pulse_id() == id,
                "Сначала снимите X с другого маркера."
            );
            anyhow::ensure!(current != binding, "Смещение X уже применено.");
        }
        Ok(binding)
    }

    fn review_impact_x(&mut self, ctx: &egui::Context) {
        if self.impact14.preview_job.is_some() || self.progress.is_some() {
            return;
        }
        let setup: Result<_> = (|| {
            let binding = self.x_candidate()?;
            let peak = self
                .cut
                .impact_pulses
                .iter()
                .find(|pulse| pulse.id == binding.pulse_id())
                .context("Этот маркер больше не существует.")?
                .peak_sample;
            let mut after = self.cut.clone();
            after.set_impact_x_displacement(Some(binding))?;
            anyhow::ensure!(
                impact_x_has_visible_frames(&after)?,
                "На холсте нет физического двухпиксельного сдвига для этой огибающей и значения X."
            );
            Ok((binding, peak, after))
        })();
        match setup {
            Ok((binding, peak, after)) => {
                self.impact14.discard_x_review();
                self.spawn_impact_preview(ctx, peak, PreviewInput::X { after, binding });
            }
            Err(error) => self
                .impact14
                .error(format!("Не удалось проверить X: {error:#}")),
        }
    }

    fn finish_x_review(&mut self, ctx: &egui::Context, peak: u64, output: Result<PreviewOutput>) {
        let Ok(current_candidate) = self.x_candidate() else {
            return;
        };
        let result: Result<_> = (|| {
            let PreviewOutput::X {
                binding,
                mut result,
            } = output?
            else {
                bail!("Получен результат другого режима Impact.");
            };
            anyhow::ensure!(
                binding == current_candidate,
                "Черновик X изменился. Проверьте его снова."
            );
            result.revalidate()?;
            let frame = &mut result.frame;
            let same_pixels = frame.before == frame.after;
            let image = ImpactAbFrame {
                width: frame.width,
                height: frame.height,
                fps: frame.fps,
                frame: frame.frame,
                before: std::mem::take(&mut frame.before),
                after: std::mem::take(&mut frame.after),
            };
            Ok(XReview {
                binding,
                pair: painted_pair(ctx, peak, image)?,
                source: result,
                same_pixels,
            })
        })();
        match result {
            Ok(review) => {
                if let Some(edit) = &mut self.impact14.x_edit {
                    edit.review = Some(review);
                }
            }
            Err(error) => self
                .impact14
                .error(format!("Кадр A/B для X не построен: {error:#}")),
        }
    }

    fn apply_impact_x(&mut self) {
        if self.impact14.preview_job.is_some() || self.progress.is_some() {
            return;
        }
        let check: Result<_> = (|| {
            let binding = self.x_candidate()?;
            let review = self
                .impact14
                .x_edit
                .as_ref()
                .and_then(|edit| edit.review.as_ref())
                .filter(|review| review.binding == binding)
                .context("Сначала проверьте текущий X по кадру A/B.")?;
            review.source.revalidate()?;
            Ok(binding)
        })();
        match check {
            Ok(binding) => self.publish_impact_x(Some(binding), binding.pulse_id()),
            Err(error) => {
                self.impact14.discard_x_review();
                self.impact14
                    .error(format!("Смещение X не применено: {error:#}"));
            }
        }
    }

    fn clear_impact_x(&mut self) {
        if self.impact14.preview_job.is_some() || self.progress.is_some() {
            return;
        }
        let selected = self
            .impact14
            .x_edit
            .as_ref()
            .filter(|edit| edit.stamp.matches(self))
            .and_then(|edit| edit.marker);
        if let Some(binding) = self
            .cut
            .impact_x_displacement
            .filter(|binding| Some(binding.pulse_id()) == selected)
        {
            if self.impact14.mode == Mode::X && !impact_x_locked(&self.cut) {
                self.publish_impact_x(None, binding.pulse_id());
                return;
            }
        }
        self.impact14
            .error("Смещение X не снято: проверьте маркер и блокировку V1.");
    }

    fn publish_impact_x(&mut self, value: Option<ImpactXDisplacement>, marker: u64) {
        if self
            .mutate(|cut| cut.set_impact_x_displacement(value))
            .is_some()
        {
            self.refresh_x_edit(Some(marker));
            let info = if value.is_some() {
                "Смещение X применено."
            } else {
                "Смещение X снято."
            };
            self.impact14.info(format!(
                "{info} Другие каналы не изменены. Отмена вернёт прежнее состояние."
            ));
            self.note(info);
        } else {
            self.impact14.discard_x_review();
            self.impact14.error(self.note.0.clone());
        }
    }

    fn impact_catalog_anchor(&self) -> Option<CatalogAnchor> {
        if !self.impact14.open
            || self.impact14.mode != Mode::Catalog
            || self.stream.is_some()
            || self.autoplay
            || self.pending.is_some()
            || self.closing
            || self.exiting
            || self.progress.is_some()
            || self.program_texture().is_none()
        {
            return None;
        }
        let draft = self.program_draft()?;
        let (rev, frame) = self.paused_goal()?;
        let clock = draft.clock;
        if clock.fps() != self.cut.base.fps
            || frame >= clock.frames()
            || catalog_frame_sample(frame, clock.fps()).is_err()
        {
            return None;
        }
        Some(CatalogAnchor {
            rev,
            file: self.file.clone(),
            bake: draft.media.path.clone(),
            frame,
            clock,
            at_ms: self.at,
            quality: self.preview_quality,
        })
    }

    fn choose_impact_catalog(&mut self, index: usize) {
        let Some(entry) = CATALOG.get(index) else {
            return;
        };
        let Some(anchor) = self.impact_catalog_anchor() else {
            self.impact14
                .error("Нужен фактически показанный кадр Program на паузе.");
            return;
        };
        if self.cut.impact_pulses.len() >= MAX_IMPACT_PULSES {
            self.impact14.error(format!(
                "На таймлайне уже {MAX_IMPACT_PULSES} маркеров Impact."
            ));
            return;
        }
        let result = anchor.sample().and_then(|sample| {
            // The temporary editor ID is never applied. CatalogDraft assigns the
            // real fresh marker ID against the exact timeline snapshot.
            ImpactPulse::from_preset(1, sample, entry.preset.shape)
        });
        match result {
            Ok(pulse) => {
                self.impact14.discard_catalog();
                let mut draft = Draft::new(pulse, false);
                draft.set_preset_fx(entry.preset);
                self.impact14.catalog = Some(CatalogEdit {
                    anchor,
                    entry: index,
                    draft,
                    review: None,
                });
                self.impact14.status = None;
            }
            Err(error) => self
                .impact14
                .error(format!("Не удалось создать копию рецепта: {error:#}")),
        }
    }

    fn review_impact_catalog(&mut self, ctx: &egui::Context) {
        if self.impact14.preview_busy() {
            return;
        }
        let Some(edit) = self.impact14.catalog.as_ref() else {
            return;
        };
        if self.impact_catalog_anchor().as_ref() != Some(&edit.anchor) {
            self.impact14.discard_catalog();
            self.impact14
                .error("Кадр Program изменился. Выберите рецепт заново на паузе.");
            return;
        }
        match edit.values() {
            Ok(values) => {
                self.impact14.discard_catalog_review();
                self.spawn_impact_preview(ctx, values.peak, PreviewInput::Catalog(values));
            }
            Err(error) => {
                self.impact14.discard_catalog_review();
                self.impact14
                    .error(format!("Не удалось проверить рецепт: {error:#}"));
            }
        }
    }

    fn finish_catalog_review(
        &mut self,
        ctx: &egui::Context,
        peak: u64,
        result: Result<PreviewOutput>,
    ) {
        let anchor = self.impact_catalog_anchor();
        let Some(edit) = self.impact14.catalog.as_mut() else {
            return;
        };
        if anchor.as_ref() != Some(&edit.anchor) {
            return;
        }
        let result = result.and_then(|output| {
            let PreviewOutput::Catalog {
                values,
                draft,
                frame,
            } = output
            else {
                bail!("Получен результат другого режима Impact.");
            };
            if edit.values().ok() != Some(values)
                || values.peak != peak
                || draft.pulse().peak_sample != peak
                || draft.preset() != values.preset
            {
                bail!("Параметры изменились: проверьте этот рецепт заново.");
            }
            let verified = match frame {
                Some(frame) => {
                    let same_pixels = frame.before == frame.after;
                    let pair = painted_pair(ctx, peak, frame)?;
                    CatalogEvidence::Visual { pair, same_pixels }
                }
                None => {
                    anyhow::ensure!(
                        values.preset.shape.flash == 0.0
                            && values.preset.chroma.is_none()
                            && values.preset.shape.duck > 0.0,
                        "Нет подтверждённого результата для визуального рецепта."
                    );
                    CatalogEvidence::AudioOnly
                }
            };
            Ok(CatalogReview {
                values,
                draft,
                verified,
            })
        });
        match result {
            Ok(review) => {
                edit.review = Some(review);
                self.impact14.status = None;
            }
            Err(error) => self
                .impact14
                .error(format!("Проверка каталога не завершена: {error:#}")),
        }
    }

    fn apply_impact_catalog(&mut self) {
        if self.impact14.preview_busy() {
            return;
        }
        let Some(edit) = self.impact14.catalog.take() else {
            return;
        };
        if self.impact_catalog_anchor().as_ref() != Some(&edit.anchor) {
            self.impact14
                .error("Кадр Program изменился. Выберите рецепт заново на паузе.");
            return;
        }
        let Some(review) = edit.review.as_ref() else {
            self.impact14.catalog = Some(edit);
            return;
        };
        if edit.values().ok() != Some(review.values) {
            self.impact14.catalog = Some(edit);
            self.impact14
                .error("Сначала проверьте именно текущий черновик.");
            return;
        }
        match self.mutate(|cut| review.draft.apply(cut)) {
            Some(id) => {
                self.impact14.mode = Mode::Manual;
                if let Some(pulse) = self.cut.impact_pulses.iter().find(|pulse| pulse.id == id) {
                    self.select_impact_manual(*pulse);
                }
                self.impact14.info(format!(
                    "Маркер #{id} добавлен из каталога. После закрытия окна можно отменить правку."
                ));
                self.note(format!("Kadrs Impact: добавлен отдельный маркер #{id}."));
            }
            None => {
                self.impact14.catalog = Some(edit);
                self.impact14.discard_catalog_review();
                self.impact14.error(self.note.0.clone());
            }
        }
    }

    fn export_impact_shape(&mut self, preset: ImpactPresetFx) {
        self.export_impact_using(|path| write_impact_preset_fx_new(path, &preset));
    }

    fn export_impact_using(&mut self, write: impl FnOnce(&Path) -> Result<()>) {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Сохранить шаблон Kadrs Impact")
            .set_file_name("Impact.kimpact")
            .add_filter("Шаблон Impact", &["kimpact"])
            .save_file()
        {
            let path = ext(path, "kimpact");
            match write(&path) {
                Ok(()) => self.impact14.info(format!(
                    "Шаблон {} сохранён без времени маркера и медиа.",
                    name(&path)
                )),
                Err(error) => self
                    .impact14
                    .error(format!("Не удалось сохранить шаблон: {error:#}")),
            }
        }
    }

    fn impact_new_draft(&self, preset: ImpactPreset) -> Result<Draft> {
        anyhow::ensure!(
            self.cut.impact_pulses.len() < MAX_IMPACT_PULSES,
            "На таймлайне уже {MAX_IMPACT_PULSES} маркеров Impact."
        );
        let id = fresh_pulse_id(&self.cut.impact_pulses)?;
        let peak = cursor_sample(self.at, self.len()).min(
            MAX_IMPACT_SAMPLE
                .saturating_sub(u64::from(preset.hold_samples) + u64::from(preset.decay_samples)),
        );
        Ok(Draft::new(
            ImpactPulse::from_preset(id, peak, preset)?,
            false,
        ))
    }

    fn impact_action(&mut self, ctx: &egui::Context, action: Action) {
        match action {
            Action::Mode(mode) => {
                self.impact14.discard_review();
                self.impact14.discard_catalog();
                self.impact14.discard_x();
                self.impact14.mode = mode;
                self.impact14.motion_scope = None;
                self.impact14.motion.confirmed = false;
                self.impact14.status = None;
                if mode == Mode::X {
                    self.refresh_x_edit(None);
                }
            }
            Action::XSelect(id) => self.refresh_x_edit(Some(id)),
            Action::XRefresh => self.refresh_x_edit(None),
            Action::XReview => self.review_impact_x(ctx),
            Action::XCancel => {
                self.impact14.discard_x_review();
                self.impact14
                    .info("Проверка X остановлена. Таймлайн не изменился.");
            }
            Action::XApply => self.apply_impact_x(),
            Action::XClear => self.clear_impact_x(),
            Action::ReviewBeats => self.review_impact_beats(),
            Action::ReviewMotion => self.review_impact_motion(),
            Action::SelectPeak(index) => {
                if let Some(review) = &mut self.impact14.review {
                    if index != review.chosen && index < review.draft.len() {
                        review.chosen = index;
                        review.frame = None;
                        self.impact14.cancel_preview();
                    }
                }
            }
            Action::RenderReview => self.render_impact_review(ctx),
            Action::CancelReviewRender => self.impact14.cancel_preview(),
            Action::RejectReview => {
                self.impact14.discard_review();
                self.impact14.info("План отклонён. Таймлайн не изменился.");
            }
            Action::ApplyReview => self.apply_impact_review(),
            Action::ChooseCatalog(index) => self.choose_impact_catalog(index),
            Action::ReviewCatalog => self.review_impact_catalog(ctx),
            Action::CancelCatalogReview => {
                self.impact14.discard_catalog_review();
                self.impact14
                    .info("Проверка остановлена. Таймлайн не изменился.");
            }
            Action::RejectCatalog => {
                self.impact14.discard_catalog();
                self.impact14
                    .info("Черновик каталога отклонён. Таймлайн не изменился.");
            }
            Action::ApplyCatalog => self.apply_impact_catalog(),
            Action::ExportCatalog => {
                let preset = self
                    .impact14
                    .catalog
                    .as_ref()
                    .map(|edit| edit.draft.preset_fx());
                if let Some(preset) = preset {
                    self.export_impact_shape(preset);
                }
            }
            Action::Close => self.impact14.close(),
            Action::Select(id) => {
                if let Some(pulse) = self.cut.impact_pulses.iter().find(|pulse| pulse.id == id) {
                    self.select_impact_manual(*pulse);
                    self.impact14.status = None;
                }
            }
            Action::New => match self.impact_new_draft(ImpactPreset::default()) {
                Ok(draft) => {
                    self.impact14.manual_stamp = Some(Stamp::of(self));
                    self.impact14.editing = Some(draft);
                    self.impact14
                        .info("Новый маркер ещё не добавлен. Нажмите «Добавить маркер».");
                }
                Err(error) => self.impact14.error(format!("{error:#}")),
            },
            Action::Jump(sample) => {
                self.seek(sample.saturating_add(SAMPLES_PER_MS / 2) / SAMPLES_PER_MS);
            }
            Action::Apply => {
                if !self
                    .impact14
                    .manual_stamp
                    .as_ref()
                    .is_some_and(|stamp| stamp.matches(self))
                {
                    self.impact14
                        .error("Монтаж изменился. Снова выберите маркер.");
                    return;
                }
                let Some(draft) = &self.impact14.editing else {
                    return;
                };
                let (pulse, preset) = match draft.checked(OffsetLocks::for_timeline(&self.cut)) {
                    Ok(edit) => edit,
                    Err(error) => {
                        self.impact14.error(format!("{error:#}"));
                        return;
                    }
                };
                if impact_x_locked(&self.cut)
                    && self
                        .cut
                        .impact_x_displacement
                        .is_some_and(|binding| binding.pulse_id() == pulse.id)
                    && self
                        .cut
                        .impact_pulses
                        .iter()
                        .find(|old| old.id == pulse.id)
                        .is_some_and(|old| changes_x_envelope(*old, pulse))
                {
                    self.impact14.error(
                        "Снимите блокировку V1, чтобы менять огибающую маркера со смещением X.",
                    );
                    return;
                }
                let mut next = self.cut.impact_pulses.clone();
                if draft.existing {
                    if let Some(slot) = next.iter_mut().find(|slot| slot.id == pulse.id) {
                        *slot = pulse;
                    } else {
                        self.impact14.error("Этот маркер больше не существует.");
                        return;
                    }
                } else {
                    next.push(pulse);
                }
                let mut chroma = self.cut.impact_chroma.clone();
                if let Some(effect) = preset.fx.chroma {
                    chroma.insert(pulse.id, effect);
                } else {
                    chroma.remove(&pulse.id);
                }
                let mut duck_offsets = self.cut.impact_duck_offsets.clone();
                if let Some(duck) = preset.duck_offset {
                    duck_offsets.insert(pulse.id, duck);
                } else {
                    duck_offsets.remove(&pulse.id);
                }
                let mut flash_offsets = self.cut.impact_flash_offsets.clone();
                if let Some(flash) = preset.flash_offset {
                    flash_offsets.insert(pulse.id, flash);
                } else {
                    flash_offsets.remove(&pulse.id);
                }
                if self
                    .mutate(move |cut| {
                        cut.set_impact_state_with_offsets(next, chroma, duck_offsets, flash_offsets)
                    })
                    .is_some()
                {
                    self.select_impact_manual(pulse);
                    self.impact14
                        .info("Маркер на таймлайне. После закрытия окна можно отменить правку.");
                    self.note("Маркер Kadrs Impact сохранён.");
                } else {
                    self.impact14.error(self.note.0.clone());
                }
            }
            Action::Remove(id) => {
                if !self
                    .impact14
                    .manual_stamp
                    .as_ref()
                    .is_some_and(|stamp| stamp.matches(self))
                    || !self
                        .impact14
                        .editing
                        .as_ref()
                        .is_some_and(|draft| draft.existing && draft.pulse.id == id)
                {
                    self.impact14
                        .error("Монтаж изменился. Снова выберите маркер.");
                    return;
                }
                if (impact_x_locked(&self.cut)
                    && self
                        .cut
                        .impact_x_displacement
                        .is_some_and(|binding| binding.pulse_id() == id))
                    || !OffsetLocks::for_timeline(&self.cut).permits_removal(
                        self.cut.impact_duck_offsets.get(&id).copied(),
                        self.cut.impact_flash_offsets.get(&id).copied(),
                    )
                {
                    self.impact14
                        .error("Снимите блокировку дорожек, связанных со смещениями маркера.");
                    return;
                }
                let linked_brush = self
                    .cut
                    .temporal_impacts
                    .values()
                    .flat_map(|strokes| strokes.values())
                    .any(|binding| binding.pulse_id == id);
                let mut next = self.cut.impact_pulses.clone();
                next.retain(|pulse| pulse.id != id);
                if self
                    .mutate(move |cut| cut.set_impact_pulses(next))
                    .is_some()
                {
                    let cursor = cursor_sample(self.at, self.len());
                    self.impact14.editing = None;
                    self.impact14.manual_stamp = None;
                    self.impact14.selected = None;
                    if let Some(pulse) = self
                        .cut
                        .impact_pulses
                        .iter()
                        .min_by_key(|pulse| pulse.peak_sample.abs_diff(cursor))
                    {
                        self.select_impact_manual(*pulse);
                    }
                    self.impact14.info(if linked_brush {
                        "Маркер удалён. Связанные мазки вернулись к обычной силе. Отмена восстановит и маркер, и связи."
                    } else {
                        "Маркер удалён. Отмена вернёт его."
                    });
                    self.note("Маркер Kadrs Impact удалён.");
                } else {
                    self.impact14.error(self.note.0.clone());
                }
            }
            Action::Import => {
                if let Some(path) = rfd::FileDialog::new()
                    .set_title("Открыть шаблон Kadrs Impact")
                    .add_filter("Шаблон Impact", &["kimpact"])
                    .pick_file()
                {
                    let result = read_impact_manual_preset(&path).and_then(|preset| {
                        if self.impact14.editing.is_none() {
                            self.impact14.editing = Some(self.impact_new_draft(preset.fx.shape)?);
                            self.impact14.manual_stamp = Some(Stamp::of(self));
                        }
                        if let Some(draft) = &mut self.impact14.editing {
                            draft.set_manual_preset(preset);
                        }
                        Ok(())
                    });
                    match result {
                        Ok(()) => self
                            .impact14
                            .info(format!("Шаблон {} загружен в черновик.", name(&path))),
                        Err(error) => self
                            .impact14
                            .error(format!("Не удалось открыть шаблон: {error:#}")),
                    }
                }
            }
            Action::Export => {
                let Some(draft) = &self.impact14.editing else {
                    return;
                };
                match draft.manual_preset() {
                    Ok(preset) => self
                        .export_impact_using(|path| write_impact_manual_preset_new(path, &preset)),
                    Err(error) => self.impact14.error(format!("{error:#}")),
                }
            }
        }
    }
}

fn impact_render_gate<'a>(
    gate: &'a Mutex<()>,
    cancel: &AtomicBool,
) -> Result<std::sync::MutexGuard<'a, ()>> {
    loop {
        anyhow::ensure!(!cancel.load(Ordering::Acquire), "Кадр A/B отменён");
        match gate.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(12)),
            Err(std::sync::TryLockError::Poisoned(_)) => bail!("Общий рендерер недоступен"),
        }
    }
}

fn painted_pair(ctx: &egui::Context, peak: u64, frame: ImpactAbFrame) -> Result<PaintedPair> {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let bytes = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(4))
        .context("Размер кадра A/B вышел за пределы")?;
    anyhow::ensure!(
        w > 0 && h > 0 && frame.before.len() == bytes && frame.after.len() == bytes,
        "Кадр A/B неполный"
    );
    let texture = |id, bytes| {
        ctx.load_texture(
            id,
            egui::ColorImage::from_rgba_unmultiplied([w, h], bytes),
            egui::TextureOptions::LINEAR,
        )
    };
    Ok(PaintedPair {
        peak,
        ordinal: frame.frame,
        fps: frame.fps,
        before: texture("Impact before", &frame.before),
        after: texture("Impact after", &frame.after),
    })
}

fn show_impact(
    ui: &mut egui::Ui,
    state: &mut ImpactUi,
    pulses: &[ImpactPulse],
    beat_count: usize,
    motion_source: Option<&MotionSource>,
    catalog_anchor: Option<&CatalogAnchor>,
    duration: u64,
    cursor: u64,
    max_body: f32,
    offset_locks: OffsetLocks,
    manual_current: bool,
    x_current: Option<ImpactXDisplacement>,
    x_locked: bool,
    x_exporting: bool,
) -> Option<Action> {
    let mut action = None;
    ui.horizontal(|ui| {
        ui.heading(Rich::new("Kadrs Impact").strong().size(21.0));
        ui.label(Rich::new("48 кГц").small().monospace().color(design::MINT));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .button("×")
                .on_hover_text("Закрыть без сохранения черновика")
                .clicked()
            {
                action = Some(Action::Close);
            }
        });
    });
    ui.horizontal_wrapped(|ui| {
        for (mode, title) in [
            (Mode::Manual, "Вручную"),
            (Mode::Beats, "По битам"),
            (Mode::Motion, "По движению"),
            (Mode::Catalog, "Каталог"),
            (Mode::X, "Смещение X"),
        ] {
            if ui.selectable_label(mode == state.mode, title).clicked() && mode != state.mode {
                action = Some(Action::Mode(mode));
            }
        }
    });
    ui.separator();
    if action.is_some() {
        return action;
    }
    match state.mode {
        Mode::Beats => return show_beats(ui, state, beat_count, duration, max_body),
        Mode::Motion => return show_motion(ui, state, motion_source, max_body),
        Mode::Catalog => {
            return show_impact_catalog(ui, state, catalog_anchor, pulses.len(), max_body)
        }
        Mode::X => {
            return show_impact_x(
                ui,
                state,
                pulses,
                duration,
                max_body,
                x_current,
                x_locked,
                x_exporting,
            )
        }
        Mode::Manual => {}
    }
    ui.weak("Исходный пик маркера остаётся на месте. Смещения вспышки, приглушения и цветности независимы.");
    egui::ScrollArea::vertical()
        .id_salt("kadrs.impact.body")
        .max_height(max_body)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            section(ui, "МАРКЕРЫ ТАЙМЛАЙНА", design::MINT);
            ui.horizontal_wrapped(|ui| {
                let summary = match &state.editing {
                    Some(draft) if !draft.existing => "Новый черновик".to_owned(),
                    Some(draft) => pulses
                        .iter()
                        .find(|pulse| pulse.id == draft.pulse.id)
                        .map_or_else(
                            || "Выберите маркер".to_owned(),
                            |pulse| pulse_label(pulse, duration),
                        ),
                    None => "Нет маркеров".to_owned(),
                };
                egui::ComboBox::from_id_salt("kadrs.impact.markers")
                    .width(165.0)
                    .selected_text(summary)
                    .show_ui(ui, |ui| {
                        for pulse in pulses {
                            let selected = state
                                .editing
                                .as_ref()
                                .is_some_and(|draft| draft.existing && draft.pulse.id == pulse.id);
                            if ui
                                .selectable_label(selected, pulse_label(pulse, duration))
                                .clicked()
                            {
                                action = Some(Action::Select(pulse.id));
                            }
                        }
                    });
                if ui
                    .add_enabled(
                        pulses.len() < MAX_IMPACT_PULSES,
                        egui::Button::new("+ Маркер на курсоре"),
                    )
                    .on_disabled_hover_text(format!(
                        "Лимит: {MAX_IMPACT_PULSES} маркеров на таймлайне."
                    ))
                    .clicked()
                {
                    action = Some(Action::New);
                }
                ui.weak(format!("{}/{}", pulses.len(), MAX_IMPACT_PULSES));
            });
            ui.separator();
            if let Some(draft) = &mut state.editing {
                let effect = show_draft(ui, draft, duration, cursor, offset_locks);
                if effect.is_some() {
                    action = effect;
                }
            } else {
                ui.weak("Добавьте маркер на курсоре или загрузите локальный .kimpact в черновик.");
            }
            ui.add_space(design::SPACE);
            section(ui, "ШАБЛОНЫ", design::MINT);
            ui.horizontal_wrapped(|ui| {
                if let Some(draft) = &mut state.editing {
                    egui::ComboBox::from_id_salt("kadrs.impact.shapes")
                        .width(128.0)
                        .selected_text("Готовые импульсы")
                        .show_ui(ui, |ui| {
                            for (label, preset) in BUILTIN_IMPACT_PRESETS {
                                if ui
                                    .selectable_label(draft.pulse.preset() == preset, label)
                                    .on_hover_text("Меняет форму импульса; ваши смещения вспышки и приглушения сохраняются.")
                                    .clicked()
                                {
                                    draft.apply_preset(preset);
                                }
                            }
                        });
                }
                if ui
                    .add_enabled(
                        state.editing.is_some() || pulses.len() < MAX_IMPACT_PULSES,
                        egui::Button::new("Открыть .kimpact"),
                    )
                    .on_hover_text("Загружает параметры эффекта в черновик. Смещение X из таймлайна не загружается и не сбрасывается.")
                    .clicked()
                {
                    action = Some(Action::Import);
                }
                if ui
                    .add_enabled(
                        state
                            .editing
                            .as_ref()
                            .is_some_and(|draft| draft.manual_preset().is_ok()),
                        egui::Button::new("Сохранить .kimpact"),
                    )
                    .on_hover_text("Сохраняет параметры черновика без времени, исходников и смещения X.")
                    .clicked()
                {
                    action = Some(Action::Export);
                }
            });
        });
    ui.separator();
    if let Some((text, error)) = &state.status {
        ui.label(Rich::new(text).color(if *error { C::LIGHT_RED } else { design::MUTED }));
    }
    if let Some(draft) = &state.editing {
        if !manual_current {
            ui.label(Rich::new("Монтаж изменился. Снова выберите маркер.").color(C::LIGHT_RED));
        } else if let Err(error) = draft.checked(offset_locks) {
            ui.label(Rich::new(format!("Проверьте параметры: {error:#}")).color(C::LIGHT_RED));
        }
    }
    ui.horizontal_wrapped(|ui| {
        if ui
            .button("Закрыть")
            .on_hover_text("Не применённый черновик будет отброшен.")
            .clicked()
        {
            action = Some(Action::Close);
        }
        if let Some(draft) = &state.editing {
            let text = if draft.existing {
                "Применить маркер"
            } else {
                "Добавить маркер"
            };
            let x_keeps_envelope = !x_locked
                || !x_current.is_some_and(|binding| binding.pulse_id() == draft.pulse.id)
                || (draft.checked(offset_locks).ok().is_some_and(|(next, _)|
                    pulses.iter().find(|old| old.id == next.id).is_some_and(|old| !changes_x_envelope(*old, next))));
            let valid = manual_current && x_keeps_envelope && draft.checked(offset_locks).is_ok();
            let button = if valid {
                egui::Button::new(Rich::new(text).strong().color(design::BACKGROUND))
                    .fill(design::MINT)
            } else {
                egui::Button::new(text)
            };
            if ui.add_enabled(valid, button)
                .on_disabled_hover_text(if x_keeps_envelope { "Проверьте параметры маркера." } else { "Снимите блокировку V1, чтобы менять огибающую маркера со смещением X." })
                .clicked() {
                action = Some(Action::Apply);
            }
            if draft.existing
                && ui
                    .add_enabled(manual_current && (!x_locked || !x_current.is_some_and(|binding| binding.pulse_id() == draft.pulse.id)) && offset_locks.permits_removal(draft.original_duck, draft.original_flash), egui::Button::new("Удалить маркер"))
                    .on_hover_text("Удаляет маркер, его смещения и связи с Temporal Brush. Можно отменить.")
                    .on_disabled_hover_text("Обновите выбранный маркер или снимите блокировку дорожек, связанных со смещениями.")
                    .clicked()
            {
                action = Some(Action::Remove(draft.pulse.id));
            }
        }
    });
    action
}

fn show_impact_x(
    ui: &mut egui::Ui,
    state: &mut ImpactUi,
    pulses: &[ImpactPulse],
    duration: u64,
    max_body: f32,
    current: Option<ImpactXDisplacement>,
    locked: bool,
    exporting: bool,
) -> Option<Action> {
    let mut action = None;
    let busy = state.preview_job.is_some() || exporting;
    let mut edited = false;
    let mut can_review = false;
    let mut can_apply = false;
    let mut can_clear = false;
    egui::ScrollArea::vertical().id_salt("kadrs.impact.x.body")
        .max_height(max_body.min(565.0)).auto_shrink([false, true]).show(ui, |ui| {
        section(ui, "ГОРИЗОНТАЛЬНОЕ СМЕЩЕНИЕ КАДРА", design::MINT);
        ui.weak("Один существующий маркер Impact: исходные пик, огибающая и сила. Звук и другие каналы не меняются.");
        ui.weak("Только один обычный V1 целиком, без переходов и других слоёв изображения: H.264, SDR BT.709, 8 бит, 24/60/120 кадр/с, до 8 с. Активный X: черновой просмотр использует оригинал; экспорт — размер и частоту кадров проекта.");
        ui.weak("Смещение X хранится в проекте, не в шаблонах .kimpact v1–4.");
        if locked { ui.label("Редактирование видеодорожек заблокировано."); }
        if exporting { ui.weak("Дождитесь окончания экспорта."); }
        if let Some(binding) = current {
            ui.label(format!("В монтаже: маркер #{} · {} ‰ ширины", binding.pulse_id(), signed_x(binding.permille())));
        } else { ui.weak("В монтаже: X выключен."); }
        let Some(edit) = &mut state.x_edit else {
            if ui.button("Обновить X").clicked() { action = Some(Action::XRefresh); }
            return;
        };
        ui.horizontal_wrapped(|ui| {
            ui.label("Маркер");
            let label = edit.marker.and_then(|id| pulses.iter().find(|p| p.id == id))
                .map_or_else(|| "Нет маркеров".to_owned(), |p| format!("#{} · {}", p.id, pulse_label(p, duration)));
            egui::ComboBox::from_id_salt("kadrs.impact.x.marker").width(190.0).selected_text(label)
                .show_ui(ui, |ui| {
                    for p in pulses {
                        if ui.selectable_label(edit.marker == Some(p.id), format!("#{} · {}", p.id, pulse_label(p, duration))).clicked()
                            && edit.marker != Some(p.id) {
                            action = Some(Action::XSelect(p.id));
                            edited = true;
                        }
                    }
                });
        });
        let owns = current.is_some_and(|b| Some(b.pulse_id()) == edit.marker);
        let foreign = current.is_some() && !owns;
        if foreign { ui.weak("X уже привязан к другому маркеру. Выберите его и снимите X, чтобы привязать новый."); }
        let enabled = edit.marker.is_some() && !locked && !foreign;
        ui.horizontal_wrapped(|ui| {
            ui.label("Смещение X");
            edited |= ui.add_enabled(enabled, egui::TextEdit::singleline(&mut edit.text)
                .id_salt("kadrs.impact.x.value").desired_width(68.0).char_limit(16).font(egui::TextStyle::Monospace))
                .on_hover_text("Целое от −100 до +100. Минус влево, плюс вправо.").changed();
            ui.weak("‰ ширины · − влево, + вправо; 0 выключает");
        });
        match parse_x(&edit.text) {
            Ok(value) => {
                can_review = !busy && enabled && value != 0 && current.map(ImpactXDisplacement::permille) != Some(value);
                can_clear = !busy && enabled && owns;
                if value == 0 && owns { ui.weak("Чтобы сохранить 0, нажмите «Снять X»."); }
            }
            Err(error) => {
                ui.label(Rich::new(error.to_string()).small().color(C::LIGHT_RED));
                can_clear = !busy && enabled && owns;
            }
        }
        if !edited && !busy {
            if let Some(ready) = edit.review.as_ref().filter(|r| can_review && edit.accepts(r.binding)) {
                can_apply = true;
                ui.separator();
                ui.label(Rich::new(format!("Кадр A/B #{} · {} кадр/с · пик {} сэмпл.",
                    ready.pair.ordinal, ready.pair.fps, ready.pair.peak)).small().monospace());
                compare_pair(ui, &ready.pair);
                if ready.same_pixels { ui.weak("На этом материале показанный кадр до и после совпал."); }
                ui.weak("Один кадр без звука, не измерение сдвига по содержимому.");
            }
        }
    });
    if edited {
        let discarded = state
            .x_edit
            .as_ref()
            .is_some_and(|edit| edit.review.is_some())
            || state
                .preview_job
                .as_ref()
                .is_some_and(|job| job.kind == PreviewKind::X);
        state.discard_x_review();
        state.status = None;
        if discarded && action.is_none() {
            state.info("Смещение X изменилось. Проверьте новый черновик по кадру A/B.");
        }
        can_apply = false;
    }
    ui.separator();
    if let Some((text, error)) = &state.status {
        ui.label(Rich::new(text).color(if *error { C::LIGHT_RED } else { design::MUTED }));
    }
    ui.horizontal_wrapped(|ui| {
        if ui.button("Закрыть").clicked() {
            action = Some(Action::Close);
        }
        if let Some(job) = state
            .preview_job
            .as_ref()
            .filter(|job| job.kind == PreviewKind::X)
        {
            ui.spinner();
            if ui
                .add_enabled(
                    !job.cancel.load(Ordering::Acquire),
                    egui::Button::new("Отменить A/B"),
                )
                .clicked()
            {
                action = Some(Action::XCancel);
            }
        }
        if ui
            .add_enabled(can_review, egui::Button::new("Проверить X · A/B"))
            .clicked()
        {
            action = Some(Action::XReview);
        }
        if ui
            .add_enabled(can_apply, egui::Button::new("Применить X"))
            .clicked()
        {
            action = Some(Action::XApply);
        }
        if ui
            .add_enabled(can_clear, egui::Button::new("Снять X"))
            .on_hover_text("Выключает X без проверки исходника. Другие каналы остаются на месте.")
            .clicked()
        {
            action = Some(Action::XClear);
        }
    });
    action
}

fn show_impact_catalog(
    ui: &mut egui::Ui,
    state: &mut ImpactUi,
    anchor: Option<&CatalogAnchor>,
    marker_count: usize,
    max_body: f32,
) -> Option<Action> {
    let mut action = None;
    let mut values_changed = false;
    let busy = state.preview_job.is_some();
    let can_choose = anchor.is_some() && marker_count < MAX_IMPACT_PULSES;
    egui::ScrollArea::vertical()
        .id_salt("kadrs59.impact-catalog")
        .max_height(max_body)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            section(ui, "ОРИГИНАЛЬНЫЕ РЕЦЕПТЫ KADRS", design::MINT);
            ui.weak("Ручной маркер из параметров. Без скачивания, звуков и изображений из каталога.");
            if let Some((anchor, sample)) = anchor.and_then(|a| a.sample().ok().map(|sample| (a, sample))) {
                ui.label(Rich::new(format!(
                    "Показан Program #{} · {} кадр/с · начало {} сэмпл.",
                    anchor.frame, anchor.clock.fps(), sample
                )).small().monospace().color(design::MINT));
            } else {
                ui.weak("Покажите в Program кадр на паузе при 24, 60 или 120 кадр/с. Если нужно переместить курсор, закройте Impact.");
            }
            if marker_count >= MAX_IMPACT_PULSES {
                ui.weak(format!("Достигнут лимит {MAX_IMPACT_PULSES} маркеров."));
            }
            let current = state.catalog.as_ref().map(|edit| edit.entry);
            ui.add_enabled_ui(can_choose, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (index, entry) in CATALOG.iter().enumerate() {
                        if ui.selectable_label(current == Some(index), entry.name_ru)
                            .on_hover_text(format!("{} · {}\n{}\n{}", entry.id, entry.name_en, entry.description_ru, entry.description_en))
                            .clicked() && current != Some(index)
                        {
                            action = Some(Action::ChooseCatalog(index));
                        }
                    }
                });
            });

            if let Some(edit) = &mut state.catalog {
                let entry = &CATALOG[edit.entry];
                let prior = edit.values().ok();
                ui.separator();
                section(ui, "РЕДАКТИРУЕМАЯ КОПИЯ", design::MINT);
                ui.label(entry.description_ru);
                ui.horizontal_wrapped(|ui| {
                    ui.label("Пик, сэмпл. 48 кГц");
                    ui.add(egui::TextEdit::singleline(&mut edit.draft.peak_text)
                        .id_salt("kadrs59.catalog.peak")
                        .char_limit(20)
                        .desired_width(103.0).font(egui::TextStyle::Monospace))
                        .on_hover_text("Точный номер сэмпла с нуля. Ввод не округляется до мс или кадра.");
                    if ui.small_button("Кадр Program → пик").clicked() {
                        if let Ok(peak) = edit.anchor.sample() {
                            edit.draft.set_peak(peak);
                        }
                    }
                    if ui.small_button("Сбросить к рецепту").clicked() {
                        action = Some(Action::ChooseCatalog(edit.entry));
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    catalog_span(ui, "Атака", &mut edit.draft.pulse.attack_samples, 0);
                    catalog_span(ui, "Удержание", &mut edit.draft.pulse.hold_samples, 0);
                    catalog_span(ui, "Спад", &mut edit.draft.pulse.decay_samples, 1);
                });
                ui.horizontal_wrapped(|ui| {
                    catalog_channel(ui, "Сила", &mut edit.draft.pulse.intensity);
                    catalog_channel(ui, "Вспышка", &mut edit.draft.pulse.flash);
                    catalog_channel(ui, "Приглушение", &mut edit.draft.pulse.duck);
                });
                show_chroma(ui, &mut edit.draft.chroma, "impact-catalog");
                let now = edit.values();
                values_changed = now.as_ref().ok().copied() != prior;
                if let Err(error) = &now {
                    ui.label(Rich::new(format!("{error:#}")).small().color(C::LIGHT_RED));
                }
                if !values_changed {
                    if let Some(review) = edit.review.as_ref().filter(|review| now.as_ref().ok() == Some(&review.values)) {
                        ui.separator();
                        section(ui, "ПРОВЕРКА РЕЦЕПТА", design::MINT);
                        match &review.verified {
                            CatalogEvidence::Visual { pair, same_pixels } => {
                                ui.label(Rich::new(format!(
                                    "Кадр A/B #{} · {} кадр/с · пик {} сэмпл.",
                                    pair.ordinal, pair.fps, pair.peak
                                )).small().monospace());
                                compare_pair(ui, pair);
                                if *same_pixels {
                                    ui.weak("На выбранном материале этот кадр до и после совпал.");
                                }
                                ui.weak("Один кадр без звука. Он не проверяет приглушение.");
                            }
                            CatalogEvidence::AudioOnly => {
                                ui.label(Rich::new("Меняется только звук").strong().color(design::MINT));
                                ui.weak("Картинка не меняется, A/B кадра нет. Звук здесь не воспроизводится.");
                            }
                        }
                    }
                }
            } else {
                ui.weak("Выберите рецепт. Его копию можно изменить перед проверкой и добавлением.");
            }
        });

    if values_changed {
        let was_reviewed_or_running = state
            .catalog
            .as_ref()
            .is_some_and(|edit| edit.review.is_some())
            || state
                .preview_job
                .as_ref()
                .is_some_and(|job| job.kind == PreviewKind::Catalog);
        state.discard_catalog_review();
        if was_reviewed_or_running {
            state.info("Параметры изменились. Проверьте черновик заново.");
        } else {
            state.status = None;
        }
    }
    ui.separator();
    if let Some((text, error)) = &state.status {
        let text = Rich::new(text).color(if *error { C::LIGHT_RED } else { design::MUTED });
        ui.label(text);
    }
    if let Some(job) = &state.preview_job {
        ui.horizontal_wrapped(|ui| {
            ui.spinner();
            let cancelled = job.cancel.load(Ordering::Acquire);
            ui.weak(if cancelled {
                "Останавливаем проверку…"
            } else {
                "Проверяем в общем рендерере…"
            });
            if ui
                .add_enabled(!cancelled, egui::Button::new("Отменить проверку"))
                .clicked()
            {
                action = Some(Action::CancelCatalogReview);
            }
        });
    }
    let valid = state
        .catalog
        .as_ref()
        .and_then(|edit| edit.values().ok())
        .is_some();
    let verified = can_choose
        && !busy
        && state.catalog.as_ref().is_some_and(|edit| {
            edit.review
                .as_ref()
                .is_some_and(|review| edit.values().ok() == Some(review.values))
        });
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                can_choose && !busy && valid && !verified,
                egui::Button::new("Проверить"),
            )
            .on_disabled_hover_text(
                "Нужен выбранный рецепт, правильный пик и актуальный кадр Program.",
            )
            .clicked()
        {
            action = Some(Action::ReviewCatalog);
        }
        if ui
            .add_enabled(
                verified,
                egui::Button::new("Применить из каталога").fill(design::MINT_DARK),
            )
            .on_disabled_hover_text("Сначала завершите проверку этой копии.")
            .clicked()
        {
            action = Some(Action::ApplyCatalog);
        }
        if state.catalog.is_some() && ui.button("Отклонить черновик").clicked() {
            action = Some(Action::RejectCatalog);
        }
        if ui
            .add_enabled(
                !busy
                    && state
                        .catalog
                        .as_ref()
                        .is_some_and(|edit| edit.draft.preset_fx().validate().is_ok()),
                egui::Button::new("Сохранить .kimpact"),
            )
            .on_hover_text("Сохраняет параметры копии без времени, медиа и правки проекта.")
            .clicked()
        {
            action = Some(Action::ExportCatalog);
        }
        if ui.button("Закрыть").clicked() {
            action = Some(Action::Close);
        }
    });
    action
}

fn catalog_span(ui: &mut egui::Ui, label: &str, samples: &mut u32, minimum: u32) {
    ui.label(label);
    ui.add(
        egui::DragValue::new(samples)
            .range(minimum..=MAX_IMPACT_SPAN_SAMPLES)
            .speed(48.0)
            .update_while_editing(false)
            .suffix(" сэмпл."),
    );
}

fn catalog_channel(ui: &mut egui::Ui, label: &str, value: &mut f32) {
    ui.label(label);
    let prior = f64::from(*value) * 100.0;
    let mut next = prior;
    ui.add(
        egui::DragValue::new(&mut next)
            .range(0.0..=100.0)
            .fixed_decimals(1)
            .suffix("%")
            .speed(1.0)
            .update_while_editing(false),
    );
    if next != prior {
        *value = (next / 100.0) as f32;
    }
}

fn show_chroma(ui: &mut egui::Ui, controls: &mut ChromaControls, salt: &'static str) {
    ui.push_id(salt, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label("Сдвиг цветности");
            ui.add(
                egui::DragValue::new(&mut controls.amount)
                    .range(0..=12)
                    .speed(1.0),
            )
            .on_hover_text("Количество сэмплов цветности YUV420. 0 выключает сдвиг.");
            ui.weak("0 — выкл.");
        });
        ui.add_enabled_ui(controls.amount > 0, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("Направление");
                ui.selectable_value(
                    &mut controls.direction,
                    ImpactChromaDirection::Left,
                    "Влево",
                );
                ui.selectable_value(
                    &mut controls.direction,
                    ImpactChromaDirection::Right,
                    "Вправо",
                );
                ui.label("Смещение пика");
                ui.add(
                    egui::DragValue::new(&mut controls.offset_samples)
                        .range(-9600..=9600)
                        .speed(24.0)
                        .suffix(" сэмпл."),
                )
                .on_hover_text(
                    "Сдвиг огибающей относительно пика маркера. Допустимо от −200 до +200 мс.",
                );
                ui.weak(format!(
                    "{:+.3} мс",
                    f64::from(controls.offset_samples) / SAMPLES_PER_MS as f64
                ));
            });
        });
        ui.weak("Только цветность Cb/Cr, без разбиения RGB и без сдвига яркости.");
    });
}

fn show_beats(
    ui: &mut egui::Ui,
    state: &mut ImpactUi,
    beat_count: usize,
    duration: u64,
    max_body: f32,
) -> Option<Action> {
    let mut action = None;
    let old = state.beat;
    let max_ms = duration / SAMPLES_PER_MS;
    let scroll = egui::ScrollArea::vertical()
        .id_salt("kadrs.impact.beats")
        .max_height(max_body)
        .auto_shrink([false, true]);
    scroll.show(ui, |ui| {
        section(ui, "ПЛАН ПО СОХРАНЁННЫМ БИТАМ", design::MINT);
        ui.weak("Источник: маркеры Rhythm на таймлайне. Здесь звук повторно не анализируется.");
        ui.horizontal_wrapped(|ui| {
            ui.label("Начало, мс");
            ui.add(
                egui::DragValue::new(&mut state.beat.start_ms)
                    .range(0..=max_ms)
                    .speed(5.0)
                    .clamp_existing_to_range(false),
            );
            ui.label("Конец, мс");
            ui.add(
                egui::DragValue::new(&mut state.beat.end_ms)
                    .range(0..=max_ms)
                    .speed(5.0)
                    .clamp_existing_to_range(false),
            );
            ui.label("Каждый N-й бит");
            ui.add(egui::DragValue::new(&mut state.beat.stride).range(1..=16));
        });
        ui.weak("Конец диапазона не включён. Пики сохраняют точный номер сэмпла 48 кГц.");
        ui.horizontal_wrapped(|ui| {
            ui.label("Шаблон");
            egui::ComboBox::from_id_salt("kadrs.impact.beat.shape")
                .selected_text(BUILTIN_IMPACT_PRESETS[state.beat.shape_index].0)
                .width(142.0)
                .show_ui(ui, |ui| {
                    for (index, (label, _)) in BUILTIN_IMPACT_PRESETS.iter().enumerate() {
                        ui.selectable_value(&mut state.beat.shape_index, index, *label);
                    }
                });
            let (_, shape) = BUILTIN_IMPACT_PRESETS[state.beat.shape_index];
            ui.weak(format!(
                "Вспышка {:.0}% / приглушение {:.0}%",
                shape.flash * 100.0,
                shape.duck * 100.0
            ));
        });
        show_chroma(ui, &mut state.beat.chroma, "impact-beats");
        ui.separator();
        if beat_count == 0 {
            ui.label(
                Rich::new(
                    "Нет сохранённых маркеров Rhythm. Добавьте или подтвердите их на таймлайне.",
                )
                .color(design::TITLE),
            );
        } else {
            ui.checkbox(
                &mut state.beat.confirmed,
                format!("Сохранённые маркеры проверены ({beat_count})"),
            );
        }
        if state.beat != old {
            let had_review = state.review.is_some();
            state.discard_review();
            if had_review {
                state.info("Параметры изменены. Проверьте план заново.");
            }
        }
        if ui
            .add_enabled(
                state.beat.confirmed && beat_count != 0,
                egui::Button::new("Проверить план"),
            )
            .on_disabled_hover_text("Нужны сохранённые и подтверждённые маркеры Rhythm.")
            .clicked()
        {
            action = Some(Action::ReviewBeats);
        }
        if let Some(review) = &state.review {
            let ReviewDraft::Beats(draft) = &review.draft else {
                return;
            };
            ui.separator();
            section(ui, "ПРОВЕРКА ПИКОВ", design::MINT);
            ui.label(format!(
                "В диапазоне: {} · в плане: {} · пропуск у края: {}",
                draft.in_range_count,
                draft.picked_peaks.len(),
                draft.skipped_edges
            ));
            ui.weak("Нажмите пик, чтобы выбрать кадр для сравнения.");
            ui.horizontal_wrapped(|ui| {
                for (index, sample) in draft.picked_peaks.iter().enumerate() {
                    if ui
                        .selectable_label(index == review.chosen, format!("{sample} сэмпл."))
                        .on_hover_text(format!(
                            "{} мс • точный отсчёт при 48 кГц",
                            ms_text(*sample)
                        ))
                        .clicked()
                    {
                        action = Some(Action::SelectPeak(index));
                    }
                }
            });
            review_frame_controls(ui, review, state.preview_job.as_ref(), &mut action);
        }
    });
    review_footer(ui, state, "Применить по битам", action)
}

fn motion_source_issue(timeline: &Timeline, overlay_id: u64) -> Option<String> {
    use kadrs::timeline::TrackKind;
    let lane = timeline.overlay_track(overlay_id);
    let message = if !matches!(timeline.base.fps, 24 | 30 | 60 | 120) {
        "По движению пока доступны проекты с частотой 24, 30, 60 или 120 кадр/с."
    } else if !timeline.is_track_enabled(TrackKind::Video, lane) {
        "Дорожка выбранного слоя скрыта. Включите её на таймлайне."
    } else if timeline.track_locks.is_edit_locked(EditLane::Video(lane)) {
        "Дорожка выбранного слоя защищена EDIT LOCK."
    } else if let Some(binding) = timeline.motion_binding(overlay_id) {
        if let Some(similarity) = &binding.profile.similarity {
            if !similarity.translation_enabled {
                "В привязанной Motion DNA выключен канал XY. Включите его и обновите слой."
            } else if binding.strength <= 0.0 {
                "Сила привязанной Motion DNA равна нулю."
            } else {
                return None;
            }
        } else {
            "На слое старый профиль Motion DNA (только XY). Нужен расширенный профиль (v2 или v3)."
        }
    } else {
        "На выбранном слое нет привязки Motion DNA. Сначала примените расширенный профиль (v2 или v3)."
    };
    Some(message.into())
}

fn show_motion(
    ui: &mut egui::Ui,
    state: &mut ImpactUi,
    source: Option<&MotionSource>,
    max_body: f32,
) -> Option<Action> {
    let mut action = None;
    let old = state.motion;
    egui::ScrollArea::vertical()
        .id_salt("kadrs.impact.motion")
        .max_height(max_body)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            section(ui, "ПИКИ УСКОРЕНИЯ XY", design::MINT);
            if let Some(title) = source.and_then(|source| source.title.as_ref()) {
                ui.label(Rich::new(title).strong().color(design::TEXT));
            }
            ui.weak("Источник — текущий привязанный профиль Motion DNA (XY). Зум, поворот, биты и само видео здесь не анализируются.");
            let issue = source.and_then(|source| source.issue.as_deref());
            if let Some(issue) = issue {
                ui.label(Rich::new(issue).color(design::TITLE));
            }
            let ready = source.is_some_and(|source| source.overlay_id.is_some() && source.issue.is_none());
            ui.add_enabled_ui(ready, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Порог ускорения");
                    ui.add(egui::DragValue::new(&mut state.motion.acceleration)
                        .range(0.1..=30.0).speed(0.05).fixed_decimals(2));
                    ui.weak("доли оси/с²");
                    ui.label("Мин. расстояние, мс");
                    ui.add(egui::DragValue::new(&mut state.motion.separation_ms)
                        .range(100..=1000).speed(10.0));
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label("Шаблон");
                    egui::ComboBox::from_id_salt("kadrs.impact.motion.shape")
                        .selected_text(BUILTIN_IMPACT_PRESETS[state.motion.shape_index].0)
                        .width(142.0)
                        .show_ui(ui, |ui| {
                            for (index, (label, _)) in BUILTIN_IMPACT_PRESETS.iter().enumerate() {
                                ui.selectable_value(&mut state.motion.shape_index, index, *label);
                            }
                        });
                    let (_, shape) = BUILTIN_IMPACT_PRESETS[state.motion.shape_index];
                    ui.weak(format!("Вспышка {:.0}% / приглушение {:.0}%", shape.flash * 100.0, shape.duck * 100.0));
                });
                show_chroma(ui, &mut state.motion.chroma, "impact-motion");
                ui.separator();
                ui.weak("Текущая кривая может содержать ручные правки. Это пики этой кривой, а не проверка движения камеры.");
                ui.checkbox(&mut state.motion.confirmed, "Проверил текущую кривую Motion DNA");
            });
            if state.motion != old {
                let had_review = state.review.is_some();
                state.discard_review();
                if had_review { state.info("Параметры изменились. Проверьте план заново."); }
            }
            if ui.add_enabled(ready && state.motion.confirmed, egui::Button::new("Проверить план"))
                .on_disabled_hover_text("Нужен подходящий слой V2+ и подтверждение его текущей кривой.")
                .clicked()
            {
                action = Some(Action::ReviewMotion);
            }
            if let Some(review) = &state.review {
                let ReviewDraft::Motion { draft, .. } = &review.draft else { return };
                ui.separator();
                section(ui, "ПРОВЕРКА ПИКОВ", design::MINT);
                ui.label(format!("В плане: {} · ненадёжные интервалы: {} · пропуск у края: {}",
                    draft.picked_peaks.len(), draft.insufficient_windows, draft.skipped_edges));
                ui.weak("Выберите пик для кадра A/B. После применения пульсы можно править вручную.");
                ui.horizontal_wrapped(|ui| {
                    for (index, peak) in draft.picked_peaks.iter().enumerate() {
                        if ui.selectable_label(index == review.chosen, format!(
                            "{} сэмпл. · {:.2} доли оси/с² · мин. доверие {:.0}%",
                            peak.sample, peak.acceleration, peak.min_confidence * 100.0
                        ))
                        .on_hover_text(format!("{} мс на таймлайне (48 кГц); {} мс от начала профиля.", ms_text(peak.sample), peak.source_at_ms))
                        .clicked() {
                            action = Some(Action::SelectPeak(index));
                        }
                    }
                });
                review_frame_controls(ui, review, state.preview_job.as_ref(), &mut action);
            }
        });
    review_footer(ui, state, "Применить по движению", action)
}

fn review_frame_controls(
    ui: &mut egui::Ui,
    review: &Review,
    job: Option<&PreviewJob>,
    action: &mut Option<Action>,
) {
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(job.is_none(), egui::Button::new("Кадр до и после"))
            .clicked()
        {
            *action = Some(Action::RenderReview);
        }
        if let Some(job) = job {
            ui.spinner();
            let cancelled = job.cancel.load(Ordering::Acquire);
            ui.weak(if cancelled {
                "Останавливаем…"
            } else {
                "Строим A/B в общем рендерере…"
            });
            if ui
                .add_enabled(!cancelled, egui::Button::new("Отменить рендер"))
                .clicked()
            {
                *action = Some(Action::CancelReviewRender);
            }
        }
    });
    ui.weak("Один кадр A/B без звука. Он показывает изображение, но не проверяет приглушение. Рендер: до 30 с / 40 элементов проекта.");
    if let Some(frame) = &review.frame {
        ui.weak(format!(
            "Кадр №{} от нуля, {} кадр/с · пик {} сэмпл.",
            frame.ordinal, frame.fps, frame.peak
        ));
        compare_pair(ui, frame);
    }
}

fn review_footer(
    ui: &mut egui::Ui,
    state: &ImpactUi,
    apply_label: &str,
    mut action: Option<Action>,
) -> Option<Action> {
    ui.separator();
    if let Some((text, error)) = &state.status {
        ui.label(Rich::new(text).color(if *error { C::LIGHT_RED } else { design::MUTED }));
    }
    ui.horizontal_wrapped(|ui| {
        if ui.button("Закрыть").clicked() {
            action = Some(Action::Close);
        }
        if state.review.is_some() && ui.button("Отклонить план").clicked() {
            action = Some(Action::RejectReview);
        }
        let verified = state.preview_job.is_none()
            && state.review.as_ref().is_some_and(|review| {
                review
                    .frame
                    .as_ref()
                    .is_some_and(|frame| frame.peak == review.peak())
            });
        if ui
            .add_enabled(
                verified,
                egui::Button::new(Rich::new(apply_label).strong().color(if verified {
                    design::BACKGROUND
                } else {
                    design::MUTED
                }))
                .fill(if verified {
                    design::MINT
                } else {
                    design::PANEL
                }),
            )
            .on_disabled_hover_text("Сначала проверьте план и дождитесь кадра A/B.")
            .clicked()
        {
            action = Some(Action::ApplyReview);
        }
    });
    action
}

fn compare_pair(ui: &mut egui::Ui, frame: &PaintedPair) {
    let available = ui.available_width();
    let tile = |ui: &mut egui::Ui, title, texture: &egui::TextureHandle, width: f32| {
        section(ui, title, design::TITLE);
        let native = texture.size_vec2();
        let scale = (width / native.x).min(184.0 / native.y).min(1.0);
        ui.add(egui::Image::new((texture.id(), native * scale)));
    };
    if available >= 406.0 {
        let width = (available - ui.spacing().item_spacing.x) * 0.5;
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| tile(ui, "ДО", &frame.before, width));
            ui.vertical(|ui| tile(ui, "ПОСЛЕ", &frame.after, width));
        });
    } else {
        tile(ui, "ДО", &frame.before, available);
        tile(ui, "ПОСЛЕ", &frame.after, available);
    }
}

fn show_draft(
    ui: &mut egui::Ui,
    draft: &mut Draft,
    duration: u64,
    cursor: u64,
    offset_locks: OffsetLocks,
) -> Option<Action> {
    let mut action = None;
    section(
        ui,
        if draft.existing {
            "ПАРАМЕТРЫ МАРКЕРА"
        } else {
            "НОВЫЙ МАРКЕР · ЧЕРНОВИК"
        },
        design::MINT,
    );
    ui.horizontal_wrapped(|ui| {
        let mut milliseconds = draft.pulse.peak_sample as f64 / SAMPLES_PER_MS as f64;
        ui.label("Пик");
        if ui
            .add(
                egui::DragValue::new(&mut milliseconds)
                    .speed(2.0)
                    .fixed_decimals(3)
                    .range(0.0..=MAX_IMPACT_SAMPLE as f64 / SAMPLES_PER_MS as f64)
                    .suffix(" мс"),
            )
            .changed()
        {
            draft.set_peak(ms_to_samples(milliseconds));
        }
        ui.label("Точно");
        let edit = egui::TextEdit::singleline(&mut draft.peak_text)
            .id_salt("kadrs.impact.exact_peak")
            .desired_width(84.0)
            .font(egui::TextStyle::Monospace);
        if ui
            .add(edit)
            .on_hover_text("Целый номер сэмпла 48 кГц от начала таймлайна.")
            .changed()
        {
            if let Some(peak) = draft.parsed_peak() {
                draft.pulse.peak_sample = peak;
            }
        }
        ui.weak("сэмпл");
        if ui.small_button("Курсор → пик").clicked() {
            draft.set_peak(cursor);
        }
        if ui
            .add_enabled(
                draft.pulse.peak_sample < duration,
                egui::Button::new("К пику"),
            )
            .on_disabled_hover_text("Пик вне текущей длины проекта.")
            .clicked()
        {
            action = Some(Action::Jump(draft.pulse.peak_sample));
        }
    });
    match draft.parsed_peak() {
        Some(peak) if peak >= duration => {
            ui.label(
                Rich::new(
                    "Пик вне текущей длины проекта: маркер сохранится, но не попадёт в рендер.",
                )
                .color(design::TITLE),
            );
        }
        Some(_) if draft.pulse.intensity == 0.0 => {
            ui.weak("Сила 0%: маркер выключен, эффекта не будет.");
        }
        Some(_)
            if draft.pulse.flash == 0.0 && draft.pulse.duck == 0.0 && draft.chroma.amount == 0 =>
        {
            ui.weak("Каналы эффекта выключены: маркер не меняет кадр или звук.");
        }
        Some(_) if draft.pulse.peak_sample < u64::from(draft.pulse.attack_samples) => {
            ui.weak("Часть атаки до нуля таймлайна не попадёт в рендер.");
        }
        _ => {}
    }
    let duck_hint = parse_duck_offset(&draft.duck_text)
        .ok()
        .map(|offset| offset.map_or(0, ImpactDuckOffset::samples));
    let peak_valid = draft.parsed_peak().is_some() && draft.pulse.validate().is_ok();
    let flash_hint = peak_valid
        .then(|| parse_flash_offset(&draft.flash_text).ok())
        .flatten()
        .map(|offset| offset.map_or(0, ImpactFlashOffset::samples));
    draw_envelope(ui, &draft.pulse, duration, duck_hint, flash_hint);
    ui.horizontal_wrapped(|ui| {
        span(ui, "Атака", &mut draft.pulse.attack_samples, 0);
        span(ui, "Удержание", &mut draft.pulse.hold_samples, 0);
        span(ui, "Спад", &mut draft.pulse.decay_samples, 1);
    });
    ui.horizontal_wrapped(|ui| {
        channel(ui, "Сила", &mut draft.pulse.intensity);
        ui.weak("0% выключает маркер.");
    });
    ui.horizontal_wrapped(|ui| {
        channel(ui, "Вспышка", &mut draft.pulse.flash);
        channel(ui, "Приглушение", &mut draft.pulse.duck);
    });
    flash_offset_form(
        ui,
        &mut draft.flash_text,
        &draft.pulse,
        duration,
        peak_valid,
        offset_locks.flash,
    );
    duck_offset_form(
        ui,
        &mut draft.duck_text,
        &draft.pulse,
        duration,
        offset_locks.duck,
    );
    ui.separator();
    section(ui, "ЦВЕТНОСТЬ Cb/Cr", design::MINT);
    show_chroma(ui, &mut draft.chroma, "impact-manual");
    if draft.chroma.amount != 0 {
        ui.weak(
            "Сдвиг использует ту же огибающую со смещением; график выше показывает вспышку и звук.",
        );
    }
    ui.weak(
        "Кривые показывают один маркер. При наложении берётся максимум отдельно для видео и звука.",
    );
    action
}

fn flash_offset_form(
    ui: &mut egui::Ui,
    raw: &mut String,
    pulse: &ImpactPulse,
    duration: u64,
    peak_valid: bool,
    locked: bool,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label("Смещение вспышки");
        let size = egui::vec2(104.0, ui.spacing().interact_size.y);
        ui.add_enabled_ui(!locked, |ui| {
            ui.add_sized(
                size,
                egui::TextEdit::singleline(raw)
                    .id_salt("kadrs.impact.flash_offset")
                    .font(egui::TextStyle::Monospace)
                    .min_size(size)
                    .char_limit(16),
            )
            .on_hover_text("Целое число сэмплов 48 кГц. Плюс позже, минус раньше.");
            ui.weak("сэмпл.");
            if ui
                .small_button("Обнулить")
                .on_hover_text("Обнулить только смещение вспышки.")
                .clicked()
            {
                raw.clear();
                raw.push('0');
            }
        })
        .response
        .on_disabled_hover_text(FLASH_EDIT_LOCKED);
    });
    ui.weak(format!(
        "-{0}…+{0} · плюс позже, минус раньше. Смещение не меняет маркер или звук.",
        MAX_IMPACT_FLASH_OFFSET_SAMPLES
    ));
    match parse_flash_offset(raw) {
        Ok(None) => {
            ui.weak("0: вспышка без смещения.");
        }
        Ok(Some(_)) if !peak_valid => {
            ui.weak("Сначала укажите корректный исходный пик маркера.");
        }
        Ok(Some(offset)) => {
            let peak = offset.shifted_peak(pulse.peak_sample);
            ui.label(
                Rich::new(format!(
                    "Пик вспышки: {peak} сэмпл. · смещение {:+.3} мс",
                    f64::from(offset.samples()) / SAMPLES_PER_MS as f64,
                ))
                .small()
                .color(FLASH_COLOR),
            );
            if pulse.peak_sample >= duration {
                ui.weak("Исходный пик вне проекта: сдвиг не включает вспышку.");
            } else if pulse.flash == 0.0 || pulse.intensity == 0.0 {
                ui.weak("Смещение можно сохранить, но сейчас вспышка выключена.");
            } else if peak < 0 || peak >= i128::from(duration) {
                ui.weak("Пик вне монтажного окна. Видна только часть огибающей, попавшая в него.");
            }
        }
        Err(error) => {
            ui.label(Rich::new(format!("{error:#}")).small().color(C::LIGHT_RED));
        }
    }
}

fn duck_offset_form(
    ui: &mut egui::Ui,
    raw: &mut String,
    pulse: &ImpactPulse,
    duration: u64,
    locked: bool,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label("Смещение приглушения");
        let size = egui::vec2(104.0, ui.spacing().interact_size.y);
        ui.add_enabled_ui(!locked, |ui| {
            ui.add_sized(
                size,
                egui::TextEdit::singleline(raw)
                    .id_salt("kadrs.impact.duck_offset")
                    .font(egui::TextStyle::Monospace)
                    .min_size(size)
                    .char_limit(16),
            )
            .on_hover_text("Целое число стереопар 48 кГц. Плюс позже, минус раньше.");
            ui.weak("сэмпл.");
            if ui.small_button("Обнулить").clicked() {
                *raw = "0".into();
            }
        })
        .response
        .on_disabled_hover_text(
            "Смещение меняет общую громкость. Снимите блокировки редактирования аудиодорожек.",
        );
    });
    ui.weak(format!(
        "-{0}…+{0} · плюс позже, минус раньше. Сдвигается только приглушение.",
        MAX_IMPACT_DUCK_OFFSET_SAMPLES
    ));
    match parse_duck_offset(raw) {
        Ok(None) => {
            ui.weak("0: приглушение без смещения.");
        }
        Ok(Some(offset)) => {
            let audio_peak = i128::from(pulse.peak_sample) + i128::from(offset.samples());
            ui.label(
                Rich::new(format!(
                    "Пик приглушения: {audio_peak} сэмпл. · смещение {:+.3} мс",
                    f64::from(offset.samples()) / SAMPLES_PER_MS as f64,
                ))
                .small()
                .color(DUCK_COLOR),
            );
            if pulse.peak_sample >= duration {
                ui.weak("Маркер вне проекта: звук не меняется, даже если сдвинутый пик попадает внутрь.");
            } else if pulse.duck == 0.0 || pulse.intensity == 0.0 {
                ui.weak("Смещение можно сохранить, но сейчас приглушение выключено.");
            } else if audio_peak < 0 || audio_peak >= i128::from(duration) {
                ui.weak(
                    "Пик вне монтажного окна. Может остаться часть атаки, удержания или спада.",
                );
            }
        }
        Err(error) => {
            ui.label(Rich::new(format!("{error:#}")).small().color(C::LIGHT_RED));
        }
    }
}

fn channel(ui: &mut egui::Ui, label: &str, value: &mut f32) {
    ui.label(label);
    let mut percent = *value * 100.0;
    if ui
        .add(
            egui::DragValue::new(&mut percent)
                .range(0.0..=100.0)
                .speed(1.0)
                .fixed_decimals(1)
                .suffix("%"),
        )
        .changed()
    {
        *value = percent / 100.0;
    }
}

fn span(ui: &mut egui::Ui, label: &str, value: &mut u32, min: u32) {
    ui.label(label);
    let mut ms = f64::from(*value) / SAMPLES_PER_MS as f64;
    let ev = ui.add(
        egui::DragValue::new(&mut ms)
            .range(
                f64::from(min) / SAMPLES_PER_MS as f64
                    ..=f64::from(MAX_IMPACT_SPAN_SAMPLES) / SAMPLES_PER_MS as f64,
            )
            .speed(2.0)
            .fixed_decimals(3)
            .suffix(" мс"),
    );
    if ev.changed() {
        *value = (ms_to_samples(ms) as u32).clamp(min, MAX_IMPACT_SPAN_SAMPLES);
    }
    ev.on_hover_text(format!("{} сэмплов при 48 кГц", *value));
}

fn fresh_pulse_id(pulses: &[ImpactPulse]) -> Result<u64> {
    pulses
        .iter()
        .map(|pulse| pulse.id)
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .context("Не осталось свободных ID маркеров Impact.")
}

fn samples_for_ms(ms: u64) -> u64 {
    ms.saturating_mul(SAMPLES_PER_MS)
}

fn ms_to_samples(ms: f64) -> u64 {
    (ms * SAMPLES_PER_MS as f64).round() as u64
}

fn cursor_sample(at_ms: u64, duration_ms: u64) -> u64 {
    samples_for_ms(at_ms).min(samples_for_ms(duration_ms).saturating_sub(1))
}

fn ms_text(sample: u64) -> String {
    let whole = sample / SAMPLES_PER_MS;
    let frac = ((sample % SAMPLES_PER_MS) * 1000 + SAMPLES_PER_MS / 2) / SAMPLES_PER_MS;
    format!("{whole}.{frac:03}")
}

fn pulse_label(pulse: &ImpactPulse, duration: u64) -> String {
    let status = if pulse.peak_sample >= duration {
        " • вне проекта"
    } else if pulse.intensity == 0.0 {
        " • выкл."
    } else {
        ""
    };
    format!("{} мс · #{}{status}", ms_text(pulse.peak_sample), pulse.id)
}

/// Visual guidance only. Shift the curve, then intersect it with Program;
/// don't clip the legacy *local* attack first (it may move into Program).
fn shifted_channel_hint(
    pulse: &ImpactPulse,
    program_sample: f64,
    duration: u64,
    shift: i32,
    channel: f32,
) -> f32 {
    if pulse.peak_sample >= duration || program_sample < 0.0 || program_sample >= duration as f64 {
        return 0.0;
    }
    let local = program_sample - (pulse.peak_sample as f64 + f64::from(shift));
    let attack = f64::from(pulse.attack_samples);
    let hold = f64::from(pulse.hold_samples);
    let decay = f64::from(pulse.decay_samples);
    let shape = if local < 0.0 {
        if -local >= attack {
            0.0
        } else {
            1.0 + local / attack
        }
    } else if local <= hold {
        1.0
    } else if local >= hold + decay {
        0.0
    } else {
        (hold + decay - local) / decay
    };
    (shape * f64::from(pulse.intensity) * f64::from(channel)) as f32
}

fn draw_envelope(
    ui: &mut egui::Ui,
    pulse: &ImpactPulse,
    duration: u64,
    duck_offset: Option<i32>,
    flash_offset: Option<i32>,
) {
    let active_flash = flash_offset.filter(|offset| {
        *offset != 0 && pulse.peak_sample < duration && pulse.flash > 0.0 && pulse.intensity > 0.0
    });
    ui.horizontal_wrapped(|ui| {
        ui.label(
            Rich::new("ОГИБАЮЩАЯ ЧЕРНОВИКА")
                .small()
                .strong()
                .color(design::MINT),
        );
        ui.label(Rich::new("Сила").small().color(design::MINT));
        ui.label(Rich::new("Вспышка").small().color(FLASH_COLOR));
        ui.label(Rich::new("Приглушение").small().color(DUCK_COLOR));
        if active_flash.is_some() {
            ui.weak("Оранжевый штрих: пик вспышки в пределах проекта");
        }
        if duck_offset.is_some_and(|offset| offset != 0) {
            ui.weak("Синий штрих: пик приглушения");
        }
    });
    let (outer, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(168.0), 112.0),
        egui::Sense::hover(),
    );
    let painter = ui.painter_at(outer);
    painter.rect_filled(outer, design::RADIUS, design::MONITOR);
    let rect = outer.shrink2(egui::vec2(34.0, 14.0));
    let peak = pulse.peak_sample as f64;
    let attack_start = (peak - f64::from(pulse.attack_samples)).max(0.0);
    let hold_end = peak + f64::from(pulse.hold_samples);
    let decay_end = hold_end + f64::from(pulse.decay_samples);
    let shifted_duck = duck_offset
        .filter(|offset| *offset != 0)
        .map(|offset| peak + f64::from(offset));
    let shifted_flash = active_flash.map(|offset| peak + f64::from(offset));
    let (union_start, union_end) = [shifted_duck, shifted_flash].into_iter().flatten().fold(
        (attack_start, decay_end),
        |(start, end), at| {
            let next_start = (at - f64::from(pulse.attack_samples)).max(0.0);
            let next_end = at + f64::from(pulse.hold_samples) + f64::from(pulse.decay_samples);
            (start.min(next_start), end.max(next_end))
        },
    );
    let pad = ((union_end - union_start) * 0.06).max(SAMPLES_PER_MS as f64 * 8.0);
    let start = (union_start - pad).max(0.0);
    let end = union_end + pad;
    let span = (end - start).max(1.0);
    let x = |sample: f64| rect.left() + rect.width() * ((sample - start) / span) as f32;
    let y = |value: f32| rect.bottom() - rect.height() * value.clamp(0.0, 1.0);
    for step in 0..=4 {
        let grid_y = y((step as f32) / 4.0);
        painter.line_segment(
            [
                egui::pos2(rect.left(), grid_y),
                egui::pos2(rect.right(), grid_y),
            ],
            egui::Stroke::new(1.0_f32, design::LINE),
        );
    }
    if (duration as f64) < end {
        let cut = x((duration as f64).max(start).min(end));
        painter.rect_filled(
            egui::Rect::from_min_max(egui::pos2(cut, rect.top()), rect.right_bottom()),
            0.0,
            design::TITLE.gamma_multiply(0.08),
        );
    }
    let peak_x = x(peak);
    painter.line_segment(
        [
            egui::pos2(peak_x, rect.top()),
            egui::pos2(peak_x, rect.bottom()),
        ],
        egui::Stroke::new(1.0_f32, design::MUTED),
    );
    // Alternate the stroke rows so simultaneous independent peaks remain
    // distinguishable even if their x-coordinates coincide.
    for (shifted, color, first_row) in [
        (shifted_duck, DUCK_COLOR, 0),
        (
            shifted_flash.filter(|at| (0.0..duration as f64).contains(at)),
            SHIFTED_FLASH_PLOT_COLOR,
            1,
        ),
    ] {
        let Some(at) = shifted.filter(|at| (start..=end).contains(at)) else {
            continue;
        };
        let px = x(at);
        for row in (first_row..17).step_by(2) {
            let top = rect.top() + rect.height() * row as f32 / 17.0;
            let bottom = rect.top() + rect.height() * (row + 1) as f32 / 17.0;
            painter.line_segment(
                [egui::pos2(px, top), egui::pos2(px, bottom)],
                egui::Stroke::new(1.0_f32, color),
            );
        }
    }
    let tick_font = egui::FontId::monospace(9.0);
    painter.text(
        egui::pos2(peak_x, outer.top() + 2.0),
        egui::Align2::CENTER_TOP,
        "ПИК",
        tick_font.clone(),
        design::MUTED,
    );
    painter.text(
        egui::pos2(rect.left(), outer.bottom() - 1.0),
        egui::Align2::LEFT_BOTTOM,
        format!("{} мс", ms_text(start.round() as u64)),
        tick_font.clone(),
        design::MUTED,
    );
    painter.text(
        egui::pos2(rect.right(), outer.bottom() - 1.0),
        egui::Align2::RIGHT_BOTTOM,
        format!("{} мс", ms_text(end.round() as u64)),
        tick_font,
        design::MUTED,
    );
    let mut samples: Vec<_> = (0..=96)
        .map(|i| start + span * f64::from(i) / 96.0)
        .collect();
    samples.extend([
        attack_start,
        (peak - 0.001).max(0.0),
        peak,
        hold_end,
        decay_end,
    ]);
    for ap in [shifted_duck, shifted_flash].into_iter().flatten() {
        samples.extend([
            (ap - f64::from(pulse.attack_samples)).max(start),
            (ap - 0.001).max(start),
            ap.max(start),
            (ap + f64::from(pulse.hold_samples)).max(start),
            (ap + f64::from(pulse.hold_samples) + f64::from(pulse.decay_samples)).max(start),
            (duration as f64 - 0.001).clamp(start, end),
            (duration as f64).clamp(start, end),
        ]);
    }
    samples.sort_by(f64::total_cmp);

    // Use the exact shared shape and weighted-channel calculations.
    let mut envelope = Vec::with_capacity(samples.len());
    let mut flash = Vec::with_capacity(samples.len());
    let mut duck = Vec::with_capacity(samples.len());
    for sample in samples {
        let at_x = x(sample);
        let strength = pulse.weight_at_sample(sample) as f32 * pulse.intensity;
        let (plain_flash, plain_duck) = pulse.effect_at_sample(sample);
        envelope.push(egui::pos2(at_x, y(strength)));
        if let Some(offset) = flash_offset {
            let level = if offset == 0 {
                plain_flash
            } else {
                shifted_channel_hint(pulse, sample, duration, offset, pulse.flash)
            };
            flash.push(egui::pos2(at_x, y(level)));
        }
        if let Some(offset) = duck_offset {
            let level = if offset == 0 {
                plain_duck
            } else {
                shifted_channel_hint(pulse, sample, duration, offset, pulse.duck)
            };
            duck.push(egui::pos2(at_x, y(level)));
        }
    }
    painter.add(egui::Shape::line(
        envelope,
        egui::Stroke::new(2.0_f32, design::MINT),
    ));
    if !flash.is_empty() {
        let plot_color = if active_flash.is_some() {
            SHIFTED_FLASH_PLOT_COLOR
        } else {
            FLASH_COLOR
        };
        painter.add(egui::Shape::line(
            flash,
            egui::Stroke::new(1.6_f32, plot_color),
        ));
    }
    if !duck.is_empty() {
        painter.add(egui::Shape::line(
            duck,
            egui::Stroke::new(1.5_f32, DUCK_COLOR),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x_input_is_exact_signed_width_not_time() -> Result<()> {
        for (text, value) in [
            ("+100", 100),
            ("−73", -73),
            ("-100", -100),
            ("−0", 0),
            ("001", 1),
        ] {
            assert_eq!(parse_x(text)?, value);
        }
        for bad in ["+101", "-101", "1.0", " 50", "50‰", "", "++3", "0001", "−"] {
            assert!(parse_x(bad).is_err(), "accepted {bad:?}");
        }
        let binding = ImpactXDisplacement::new(19, -73)?;
        let mut edit = XEdit::new(Stamp { rev: 5, file: None }, Some(19), Some(binding));
        assert_eq!(edit.text, "-73");
        assert!(edit.accepts(binding));
        edit.marker = Some(20);
        assert!(!edit.accepts(binding));
        edit.marker = Some(19);
        edit.text = "+73".into();
        assert!(!edit.accepts(binding));
        Ok(())
    }

    #[test]
    fn x_lock_classifies_envelope_only_and_keeps_legacy_channel_edits() -> Result<()> {
        let original = ImpactPulse::from_preset(19, 36000, ImpactPreset::default())?;
        let mut edited = original;
        edited.flash *= 0.5;
        edited.duck *= 0.5;
        assert!(!changes_x_envelope(original, edited));
        for edit in [
            ImpactPulse {
                peak_sample: 36001,
                ..original
            },
            ImpactPulse {
                attack_samples: original.attack_samples + 1,
                ..original
            },
            ImpactPulse {
                hold_samples: original.hold_samples + 1,
                ..original
            },
            ImpactPulse {
                decay_samples: original.decay_samples + 1,
                ..original
            },
            ImpactPulse {
                intensity: 0.2,
                ..original
            },
        ] {
            assert!(changes_x_envelope(original, edit));
        }
        Ok(())
    }

    #[test]
    fn catalogue_frame_authority_uses_exact_48k_not_the_ruler_milliseconds() -> Result<()> {
        assert_eq!(catalog_frame_sample(13, 24)?, 26_000);
        assert_eq!(catalog_frame_sample(13, 60)?, 10_400);
        assert_eq!(catalog_frame_sample(13, 120)?, 5_200);
        assert_ne!(catalog_frame_sample(13, 120)?, samples_for_ms(108));
        assert!(catalog_frame_sample(13, 30).is_err());
        assert!(catalog_frame_sample(u64::MAX, 120).is_err());
        Ok(())
    }

    #[test]
    fn catalogue_controls_edit_a_detached_copy_with_exact_peak() -> Result<()> {
        let anchor = CatalogAnchor {
            rev: 4,
            file: None,
            bake: PathBuf::from("/program.mp4"),
            frame: 13,
            clock: ProgramClock::new(120, 240)?,
            at_ms: 108,
            quality: PreviewQuality::Draft,
        };
        let recipe = CATALOG[0].preset;
        let mut edit = CatalogEdit {
            draft: Draft::new(
                ImpactPulse::from_preset(1, anchor.sample()?, recipe.shape)?,
                false,
            ),
            anchor,
            entry: 0,
            review: None,
        };
        edit.draft.set_preset_fx(recipe);
        let prior = edit.values()?;
        edit.draft.peak_text = "5201".into();
        edit.draft.pulse.flash /= 2.0;
        assert_ne!(edit.values()?, prior);
        assert_eq!(edit.values()?.peak, 5_201);
        assert_eq!(CATALOG[0].preset, recipe);
        edit.draft.peak_text = "5.201".into();
        assert!(edit.values().is_err());
        Ok(())
    }

    #[test]
    fn exact_peak_text_preserves_individual_samples_and_eof_targets_the_last_sample() {
        let mut draft = Draft::new(
            ImpactPulse::from_preset(3, 24_001, ImpactPreset::default()).unwrap(),
            true,
        );
        assert_eq!(ms_text(24_001), "500.021");
        assert_eq!(
            draft.checked(OffsetLocks::default()).unwrap().0.peak_sample,
            24_001
        );
        assert_eq!(ms_to_samples(500.021), 24_001);
        assert_eq!(cursor_sample(500, 500), 23_999);
        draft.peak_text = "24002".into();
        assert_eq!(
            draft.checked(OffsetLocks::default()).unwrap().0.peak_sample,
            24_002
        );
        draft.peak_text = "oops".into();
        assert!(draft.checked(OffsetLocks::default()).is_err());
    }

    #[test]
    fn beat_review_needs_explicit_confirmation_and_keeps_units() -> Result<()> {
        let mut controls = BeatControls::new(1000);
        assert!(controls.request().is_err());
        controls.confirmed = true;
        controls.start_ms = 7;
        controls.stride = 3;
        controls.chroma = ChromaControls {
            amount: 11,
            direction: ImpactChromaDirection::Left,
            offset_samples: -89,
        };
        let request = controls.request()?;
        assert_eq!(
            (request.start_sample, request.end_sample, request.stride),
            (336, 48_000, 3)
        );
        assert_eq!(request.preset.chroma.unwrap().offset_samples, -89);
        controls.start_ms = 1000;
        assert!(controls.request().is_err());
        Ok(())
    }

    #[test]
    fn motion_review_checks_consent_ranges_and_exact_separation() -> Result<()> {
        let mut settings = MotionControls::default();
        assert!(settings.request(91).is_err());
        settings.confirmed = true;
        let initial = settings.request(91)?;
        assert_eq!(initial.overlay_id, 91);
        assert_eq!(initial.min_acceleration, 1.0);
        assert_eq!(initial.min_separation_samples, 14_400);
        settings.separation_ms = 127;
        settings.acceleration = 0.125;
        let changed = settings.request(3)?;
        assert_eq!(changed.min_separation_samples, 6_096);
        assert_eq!(changed.min_acceleration, 0.125);
        settings.acceleration = f64::NAN;
        assert!(settings.request(3).is_err());
        settings.acceleration = 1.0;
        settings.separation_ms = 1001;
        assert!(settings.request(3).is_err());
        Ok(())
    }

    #[test]
    fn extended_manual_preset_preserves_marker_clock_and_zero_is_off() -> Result<()> {
        let pulse = ImpactPulse::from_preset(3, 24_001, ImpactPreset::default())?;
        let mut draft = Draft::new(pulse, true);
        draft.set_preset_fx(ImpactPresetFx {
            shape: BUILTIN_IMPACT_PRESETS[1].1,
            chroma: Some(ImpactChroma {
                amount: 6,
                direction: ImpactChromaDirection::Left,
                offset_samples: -48,
            }),
        });
        assert_eq!(draft.checked(OffsetLocks::default())?.0.peak_sample, 24_001);
        assert_eq!(draft.preset_fx().chroma.unwrap().offset_samples, -48);
        draft.chroma.amount = 0;
        assert!(draft.preset_fx().chroma.is_none());
        draft.chroma.amount = 13;
        assert!(draft.checked(OffsetLocks::default()).is_err());
        Ok(())
    }

    #[test]
    fn manual_duck_uses_exact_signed_samples_and_zero_means_absent() -> Result<()> {
        assert_eq!(parse_duck_offset("+9600")?.unwrap().samples(), 9600);
        assert_eq!(parse_duck_offset("−9600")?.unwrap().samples(), -9600);
        assert_eq!(parse_duck_offset("-1")?.unwrap().samples(), -1);
        assert_eq!(parse_duck_offset("0")?, None);
        for bad in [
            "",
            "+",
            "-9601",
            "9601",
            "1.25",
            "2e2",
            " 3",
            "00000",
            "9999999999999999",
            "NaN",
        ] {
            assert!(parse_duck_offset(bad).is_err(), "{bad}");
        }
        let original = ImpactPulse::from_preset(47, 59_993, ImpactPreset::default())?;
        let mut draft = Draft::new(original, true);
        draft.duck_text = "-1".into();
        let stored = draft.manual_preset()?;
        assert_eq!(stored.duck_offset.unwrap().samples(), -1);
        assert_eq!(draft.checked(OffsetLocks::default())?.0, original);
        draft.apply_preset(BUILTIN_IMPACT_PRESETS[0].1);
        assert_eq!(parse_duck_offset(&draft.duck_text)?.unwrap().samples(), -1);
        draft.set_manual_preset(ImpactManualPreset {
            fx: stored.fx,
            duck_offset: None,
            flash_offset: None,
        });
        assert_eq!(draft.manual_preset()?.duck_offset, None);
        assert_eq!(draft.checked(OffsetLocks::default())?.0, original);
        Ok(())
    }

    #[test]
    fn manual_flash_signed_samples_compose_with_duck_and_old_presets() -> Result<()> {
        assert_eq!(parse_flash_offset("+19")?.unwrap().samples(), 19);
        assert_eq!(parse_flash_offset("−9600")?.unwrap().samples(), -9600);
        assert_eq!(parse_flash_offset("+9600")?.unwrap().samples(), 9600);
        for zero in ["0", "-0", "−0", "+0"] {
            assert_eq!(parse_flash_offset(zero)?, None);
        }
        for bad in [
            "", "+", "−", "-9601", "9601", "1.25", "2e2", " 3", "00000", "−+1",
        ] {
            assert!(parse_flash_offset(bad).is_err(), "{bad}");
        }
        let pulse = ImpactPulse::from_preset(47, 26_993, ImpactPreset::default())?;
        let mut draft = Draft::new(pulse, true);
        draft.duck_text = "-3187".into();
        draft.flash_text = "+19".into();
        draft.chroma.offset_samples = -941;
        draft.chroma.amount = 5;
        let (unchanged, preset) = draft.checked(OffsetLocks::default())?;
        assert_eq!(unchanged, pulse);
        assert_eq!(
            preset.flash_offset.unwrap().shifted_peak(pulse.peak_sample),
            27_012
        );
        assert_eq!(preset.duck_offset.unwrap().samples(), -3187);
        assert_eq!(preset.fx.chroma.unwrap().offset_samples, -941);
        draft.apply_preset(BUILTIN_IMPACT_PRESETS[0].1);
        assert_eq!(draft.manual_preset()?.flash_offset, preset.flash_offset);
        draft.set_manual_preset(preset);
        assert_eq!(draft.checked(OffsetLocks::default())?, (pulse, preset));
        draft.set_manual_preset(ImpactManualPreset {
            flash_offset: None,
            ..preset
        });
        assert_eq!(draft.flash_text, "0");
        let (unchanged, old) = draft.checked(OffsetLocks::default())?;
        assert_eq!(unchanged, pulse);
        assert_eq!(old.flash_offset, None);
        assert_eq!(old.duck_offset, preset.duck_offset);
        Ok(())
    }

    #[test]
    fn manual_offset_locks_gate_only_their_own_change_or_owner_removal() -> Result<()> {
        let pulse = ImpactPulse::from_preset(7, 26_993, ImpactPreset::default())?;
        let mut state = ImpactUi::default();
        let duck = Some(ImpactDuckOffset::new(19)?);
        let flash = Some(ImpactFlashOffset::new(-3187)?);
        state.select(pulse, None, duck, flash, Stamp { rev: 9, file: None });
        let draft = state.editing.as_mut().unwrap();
        assert_eq!(&draft.duck_text, "19");
        assert_eq!(&draft.flash_text, "-3187");
        let audio_lock = OffsetLocks {
            duck: true,
            flash: false,
        };
        let video_lock = OffsetLocks {
            duck: false,
            flash: true,
        };
        let both = OffsetLocks {
            duck: true,
            flash: true,
        };
        let original = draft.manual_preset()?;
        draft.checked(both)?;
        draft.flash_text = "+6271".into();
        assert!(draft.checked(audio_lock).is_ok());
        assert!(draft.checked(video_lock).is_err());
        // A whole-preset import cannot clear a locked Flash offset.
        draft.set_manual_preset(ImpactManualPreset {
            flash_offset: None,
            ..original
        });
        assert!(draft.checked(video_lock).is_err());
        draft.set_manual_preset(original);
        draft.duck_text = "0".into();
        assert!(draft.checked(audio_lock).is_err());
        assert!(draft.checked(video_lock).is_ok());
        assert!(audio_lock.permits_removal(None, flash));
        assert!(video_lock.permits_removal(duck, None));
        assert!(!audio_lock.permits_removal(duck, flash));
        assert!(!video_lock.permits_removal(duck, flash));
        Ok(())
    }

    #[test]
    fn draft_guides_translate_each_channel_without_moving_the_marker() -> Result<()> {
        let mut pulse = ImpactPulse::from_preset(1, 10, ImpactPreset::default())?;
        pulse.attack_samples = 20;
        pulse.hold_samples = 20;
        pulse.decay_samples = 40;
        pulse.intensity = 1.0;
        pulse.duck = 0.5;
        pulse.flash = 0.75;
        assert_eq!(
            shifted_channel_hint(&pulse, 15.0, 100, 20, pulse.duck),
            0.125
        );
        assert_eq!(shifted_channel_hint(&pulse, 30.0, 100, 20, pulse.duck), 0.5);
        assert_eq!(shifted_channel_hint(&pulse, 0.0, 100, -20, pulse.duck), 0.5);
        assert_eq!(
            shifted_channel_hint(&pulse, 100.0, 100, 20, pulse.duck),
            0.0
        );
        assert_eq!(shifted_channel_hint(&pulse, 0.0, 10, -20, pulse.duck), 0.0);
        assert_eq!(
            shifted_channel_hint(&pulse, 0.0, 100, -20, pulse.flash),
            0.75
        );
        assert_eq!(shifted_channel_hint(&pulse, 0.0, 100, 20, pulse.flash), 0.0);
        assert_eq!(
            shifted_channel_hint(&pulse, 80.0, 100, 20, pulse.flash),
            0.1875
        );
        assert_eq!(
            shifted_channel_hint(&pulse, 90.0, 100, 20, pulse.flash),
            0.0
        );
        assert_eq!(pulse.peak_sample, 10);
        Ok(())
    }

    #[test]
    fn new_markers_get_distinct_ids_without_using_clip_ids() {
        let first =
            ImpactPulse::from_preset(fresh_pulse_id(&[]).unwrap(), 10, ImpactPreset::default())
                .unwrap();
        let second = ImpactPulse::from_preset(
            fresh_pulse_id(&[first]).unwrap(),
            25,
            ImpactPreset::default(),
        )
        .unwrap();
        assert_eq!((first.id, second.id), (1, 2));
        let full = ImpactPulse {
            id: u64::MAX,
            ..first
        };
        assert!(fresh_pulse_id(&[full]).is_err());
    }

    #[test]
    fn preset_replaces_shape_without_changing_marker_identity_or_clock() {
        let pulse = ImpactPulse::from_preset(3, 45_009, ImpactPreset::default()).unwrap();
        let mut draft = Draft::new(pulse, true);
        draft.apply_preset(BUILTIN_IMPACT_PRESETS[2].1);
        let edited = draft.checked(OffsetLocks::default()).unwrap().0;
        assert_eq!((edited.id, edited.peak_sample), (3, 45_009));
        assert_eq!(edited.preset(), BUILTIN_IMPACT_PRESETS[2].1);
        assert_ne!(pulse.preset(), edited.preset());
    }
}
