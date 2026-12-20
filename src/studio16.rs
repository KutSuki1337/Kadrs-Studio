//! Local Temporal Brush editor. Drawing and parameter editing use a detached
//! draft; only the explicit Apply/Remove operations write timeline history.
use super::*;
use kadrs::compose::{
    verify_temporal_double_speed_clip, verify_temporal_frame_echo_clip,
    verify_temporal_half_speed_clip, verify_temporal_reverse_clip, TemporalReverseWitness,
};
use kadrs::temporal_brush::{
    double_speed_donor, double_speed_frame_shadow, frame_echo_donor,
    frame_echo_frame_shadow_with_ramp, half_speed_donor, half_speed_frame_shadow,
    reverse_frame_shadow, reverse_trim_frames, BrushPoint, TemporalMode, TemporalStroke,
    MAX_TEMPORAL_DELAY_MS, MAX_TEMPORAL_POINTS, MAX_TEMPORAL_RADIUS, MAX_TEMPORAL_STROKES_PER_CLIP,
    MAX_TEMPORAL_TIME_MS, MIN_TEMPORAL_RADIUS,
};

use kadrs::impact::ImpactPulse;
use kadrs::impact_preview::{
    render_temporal_impact_ab, ImpactAbFrame, TemporalImpactAbUnavailable,
};
use kadrs::motion_dna::MotionQuality;
use kadrs::motion_transition::SourceStamp;
use kadrs::temporal_follow::{request_for, TemporalFollow};
use kadrs::temporal_follow_fit::analyze_temporal_follow;
use kadrs::temporal_impact::TemporalImpactBinding;

#[path = "studio_temporal_subject_ui.rs"]
mod subject_follow;
use subject_follow::{Output as FollowOutput, SubjectFollow, Work as FollowWork};

#[path = "studio_temporal_freeze_map.rs"]
mod freeze_map;

#[path = "studio_temporal_points.rs"]
mod points_math;
#[cfg(test)]
#[path = "studio_temporal_points_ui_tests.rs"]
mod temporal_points_ui_tests;

const MODAL_ID: &str = "kadrs.temporal.v16";
const POINT_PICK_RADIUS: f32 = 11.0;
const MIN_PICK_SPACING: f32 = 2.5;
const MUTE: C = design::MUTED;

pub(super) struct TemporalUi {
    open: bool,
    clip_id: Option<u64>,
    draft: Option<DraftStroke>,
    show_guide: bool,
    dragging: bool,
    pick_spacing: f32,
    points: PointsUi,
    status: Option<(String, bool)>,
    section: Section,
    follow: FollowUi,
    impact: BrushImpactUi,
    reverse: ReverseUi,
    freeze_map: freeze_map::FreezeMapUi,
}

impl Default for TemporalUi {
    fn default() -> Self {
        Self {
            open: false,
            clip_id: None,
            draft: None,
            show_guide: true,
            dragging: false,
            pick_spacing: MIN_PICK_SPACING,
            points: PointsUi::default(),
            status: None,
            section: Section::Brush,
            follow: FollowUi::default(),
            impact: BrushImpactUi::default(),
            reverse: ReverseUi::default(),
            freeze_map: freeze_map::FreezeMapUi::default(),
        }
    }
}

#[derive(Default)]
struct PointsUi {
    active: bool,
    edited: bool,
    stale_file: bool,
    stamp: Option<PointsStamp>,
    selected: Option<usize>,
    coords: Option<PointCoords>,
    gesture: Option<PointGesture>,
    note: Option<&'static str>,
}

impl PointsUi {
    fn draw_mode(&mut self) {
        self.active = false;
        self.selected = None;
        self.coords = None;
        self.gesture = None;
        self.note = None;
        if !self.edited {
            self.stamp = None;
            self.stale_file = false;
        }
    }

    fn select(&mut self, slot: usize, vertex: BrushPoint) {
        self.selected = Some(slot);
        let original = [vertex.x.to_string(), vertex.y.to_string()];
        self.coords = Some(PointCoords {
            entered: original.clone(),
            original,
        });
        self.note = None;
    }

    fn unsettled(&self) -> bool {
        self.gesture.is_some()
            || self.active && self.coords.as_ref().is_some_and(PointCoords::dirty)
    }
}

struct PointsStamp {
    rev: u64,
    project: Option<PathBuf>,
    selection: Option<Selection>,
    clip: u64,
    media: Media,
    trim: (u64, u64),
    saved: TemporalStroke,
    source: PointFileStamp,
}

// Editor freshness only. Exact modes still use their stronger existing
// held media witness; legacy Draw never depends on this filesystem check.
#[derive(PartialEq, Eq)]
struct PointFileStamp {
    bytes: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(windows)]
    created: std::time::SystemTime,
}

impl PointFileStamp {
    fn read(path: &Path) -> Option<Self> {
        if !path.is_absolute() {
            return None;
        }
        let m = std::fs::symlink_metadata(path).ok()?;
        if !m.is_file() || m.len() == 0 {
            return None;
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            bytes: m.len(),
            modified: m.modified().ok()?,
            #[cfg(unix)]
            identity: (m.dev(), m.ino(), m.ctime(), m.ctime_nsec()),
            #[cfg(windows)]
            created: m.created().ok()?,
        })
    }
}

struct PointCoords {
    original: [String; 2],
    entered: [String; 2],
}

impl PointCoords {
    fn dirty(&self) -> bool {
        self.original != self.entered
    }

    fn value(&self, before: BrushPoint) -> Option<BrushPoint> {
        fn axis(entered: &str, untouched: &str, before: f32) -> Option<f32> {
            if entered == untouched {
                return Some(before);
            }
            let value = entered.trim().replace(',', ".").parse::<f32>().ok()?;
            (value.is_finite() && (0.0..=1.0).contains(&value)).then_some(value)
        }
        Some(BrushPoint {
            x: axis(&self.entered[0], &self.original[0], before.x)?,
            y: axis(&self.entered[1], &self.original[1], before.y)?,
        })
    }
}

#[derive(Clone, Copy)]
struct PointGesture {
    slot: usize,
    vertex: BrushPoint,
    origin: egui::Pos2,
    canvas: Rect,
}

impl PointGesture {
    fn value(self, at: egui::Pos2) -> Option<BrushPoint> {
        let delta = at - self.origin;
        if !delta.x.is_finite() || !delta.y.is_finite() || delta.length_sq() < 0.25 {
            return None;
        }
        Some(BrushPoint {
            x: (self.vertex.x + delta.x / self.canvas.width()).clamp(0.0, 1.0),
            y: (self.vertex.y + delta.y / self.canvas.height()).clamp(0.0, 1.0),
        })
    }
}

#[derive(Clone, Copy)]
enum PointEdit {
    Move(BrushPoint),
    Insert,
    Remove,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Brush,
    Follow,
    Impact,
}

#[derive(Clone, PartialEq, Eq)]
struct FollowStamp {
    rev: u64,
    project: Option<PathBuf>,
    clip: u64,
    stroke: u64,
}
impl FollowStamp {
    fn of(app: &Studio, clip: u64, stroke: u64) -> Self {
        Self {
            rev: app.rev,
            project: app.file.clone(),
            clip,
            stroke,
        }
    }

    fn matches(&self, app: &Studio) -> bool {
        self.rev == app.rev
            && self.project == app.file
            && app.temporal16.clip_id == Some(self.clip)
            && app
                .temporal16
                .draft
                .as_ref()
                .and_then(|draft| draft.original.as_ref())
                .is_some_and(|stroke| stroke.id == self.stroke)
    }
}

#[derive(Default)]
struct FollowUi {
    origin: Option<FollowStamp>,
    reference_ms: Option<u64>,
    working: Option<TemporalFollow>,
    subject: SubjectFollow,
    job: Option<FollowJob>,
    status: Option<(String, bool)>,
}
impl Drop for FollowUi {
    fn drop(&mut self) {
        self.cancel();
    }
}
impl FollowUi {
    fn cancel(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Release);
        }
    }
    fn discard(&mut self) {
        self.cancel();
        self.origin = None;
        self.reference_ms = None;
        self.working = None;
        self.subject = SubjectFollow::default();
        self.status = None;
    }
    fn reference(&mut self, value: u64) {
        if self.reference_ms != Some(value) {
            self.cancel();
            self.reference_ms = Some(value);
            self.working = None;
            self.subject.retire_anchor();
            self.subject.sync(None);
            self.status = Some((
                "Опорный кадр изменён. Измерьте движение заново.".into(),
                false,
            ));
        }
    }
    fn subject_busy(&self) -> bool {
        self.job.as_ref().is_some_and(|job| job.work.subject())
    }
    fn reject_subject(&mut self) {
        self.cancel();
        self.subject.reject();
        self.working = None;
    }
    fn subject_changed(&mut self) {
        let retired = self.subject.retire_moved_review();
        let pending = self.job.as_ref().is_some_and(|job| {
            job.work.subject()
                && !job.cancel.load(Ordering::Acquire)
                && !self.subject.current(&job.work)
        });
        if retired || pending {
            self.reject_subject();
            self.status("Область изменена. Измерьте движение заново; монтаж не изменён.", false);
        }
    }
    fn status(&mut self, message: impl Into<String>, error: bool) {
        self.status = Some((message.into(), error));
    }
}
struct FollowJob {
    stamp: FollowStamp,
    reference_ms: u64,
    work: FollowWork,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<FollowOutput>>,
}

struct FollowView {
    saved: bool,
    reference_bounds: Option<(u64, u64)>,
    analysis_window: Option<(u64, u64)>,
    subject_available: bool,
    subject_scope: Option<crate::studio_motion_roi::Scope>,
    installed: bool,
    structural_stale: bool,
    working_stale: bool,
    can_clear: bool,
    changed: bool,
    error: Option<String>,
}

#[derive(Default)]
struct BrushImpactUi {
    origin: Option<FollowStamp>,
    proposed: Option<TemporalImpactBinding>,
    review: Option<BrushReview>,
    allow_unavailable: bool,
    job: Option<BrushImpactJob>,
    status: Option<(String, bool)>,
}

impl Drop for BrushImpactUi {
    fn drop(&mut self) {
        self.cancel();
    }
}
impl BrushImpactUi {
    fn cancel(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Release);
        }
    }
    fn invalidate_review(&mut self) {
        self.cancel();
        self.review = None;
        self.allow_unavailable = false;
    }
    fn discard(&mut self) {
        self.invalidate_review();
        self.origin = None;
        self.proposed = None;
        self.status = None;
    }
    fn propose(&mut self, binding: Option<TemporalImpactBinding>) {
        if self.proposed != binding {
            self.invalidate_review();
            self.proposed = binding;
            self.note("Черновик связи изменён. Проверьте результат.", false);
        }
    }
    fn note(&mut self, text: impl Into<String>, error: bool) {
        self.status = Some((text.into(), error));
    }
    fn approved_source(&self) -> Option<&SourceStamp> {
        self.review
            .as_ref()
            .filter(|review| {
                review.binding == self.proposed
                    && match &review.result {
                        BrushReviewResult::Pair(_) => true,
                        BrushReviewResult::Unavailable(_) => self.allow_unavailable,
                    }
            })
            .map(|review| &review.source)
    }
}

struct BrushReview {
    binding: Option<TemporalImpactBinding>,
    source: SourceStamp,
    result: BrushReviewResult,
}
enum BrushReviewResult {
    Pair(BrushPair),
    Unavailable(String),
}
struct BrushPair {
    before: egui::TextureHandle,
    after: egui::TextureHandle,
    frame: u64,
    fps: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BrushImpactWork {
    Compare,
    CheckApply,
}
struct BrushImpactJob {
    origin: FollowStamp,
    binding: Option<TemporalImpactBinding>,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<BrushImpactReply>>,
    work: BrushImpactWork,
}
enum BrushImpactReply {
    Compared(SourceStamp, ImpactAbFrame),
    Unavailable(SourceStamp, String),
    ReadyToApply,
}

struct BrushImpactView {
    pulses: Vec<ImpactPulse>,
    can_link: bool,
    installed: Option<TemporalImpactBinding>,
    canvas_end: u64,
    issue: Option<String>,
}

#[derive(Default)]
struct ReverseUi {
    input: Option<ReverseInput>,
    echo_input: Option<ReverseInput>,
    checked: Option<ReverseProof>,
    job: Option<ReverseJob>,
    displayed: Option<ExactDisplay>,
}

impl Drop for ReverseUi {
    fn drop(&mut self) {
        self.invalidate();
    }
}

impl ReverseUi {
    fn invalidate(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Release);
        }
        self.checked = None;
    }

    fn set_stroke(&mut self, stroke: Option<&TemporalStroke>) {
        self.invalidate();
        self.input = stroke.and_then(|stroke| ReverseInput::for_mode(stroke.mode));
        self.echo_input = None;
        self.displayed = stroke
            .zip(self.input.as_ref())
            .map(|(stroke, input)| ExactDisplay {
                stroke: stroke.clone(),
                input: input.clone(),
            });
    }

    fn observe_exact(&mut self, stroke: &TemporalStroke) -> bool {
        let Some(input) = self.input.as_ref() else {
            return false;
        };
        if self
            .displayed
            .as_ref()
            .is_some_and(|last| last.stroke == *stroke && last.input == *input)
        {
            return false;
        }
        let next = ExactDisplay {
            stroke: stroke.clone(),
            input: input.clone(),
        };
        let changed = self.displayed.replace(next).is_some();
        if changed {
            self.invalidate();
        }
        changed
    }
}

struct ExactDisplay {
    stroke: TemporalStroke,
    input: ReverseInput,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExactKind {
    Reverse,
    HalfSpeed,
    DoubleSpeed,
    FrameEcho,
}
impl ExactKind {
    fn label(self) -> &'static str {
        match self {
            Self::Reverse => "Реверс",
            Self::HalfSpeed => "Локально ½",
            Self::DoubleSpeed => "Локально 2×",
            Self::FrameEcho => "Эхо кадра",
        }
    }

    fn min_frames(self) -> u64 {
        match self {
            Self::Reverse | Self::HalfSpeed | Self::FrameEcho => 2,
            Self::DoubleSpeed => 3,
        }
    }
}

fn exact_window(mode: TemporalMode) -> Option<(ExactKind, u32, u64, u64)> {
    match mode {
        TemporalMode::ReverseFrames {
            fps,
            start_frame,
            end_frame,
        } => Some((ExactKind::Reverse, fps, start_frame, end_frame)),
        TemporalMode::HalfSpeedFrames {
            fps,
            start_frame,
            end_frame,
        } => Some((ExactKind::HalfSpeed, fps, start_frame, end_frame)),
        TemporalMode::DoubleSpeedFrames {
            fps,
            start_frame,
            end_frame,
        } => Some((ExactKind::DoubleSpeed, fps, start_frame, end_frame)),
        TemporalMode::FrameEcho {
            fps,
            start_frame,
            end_frame,
            ..
        } => Some((ExactKind::FrameEcho, fps, start_frame, end_frame)),
        TemporalMode::Freeze { .. } | TemporalMode::Delay { .. } => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReverseInput {
    start: String,
    end: String,
    delay_frames: String,
    mix_permille: String,
    linear_mix: bool,
    mix_end_permille: String,
}

impl ReverseInput {
    fn new(start: u64, end: u64) -> Self {
        Self {
            start: start.to_string(),
            end: end.to_string(),
            delay_frames: "2".into(),
            mix_permille: "500".into(),
            linear_mix: false,
            mix_end_permille: "1000".into(),
        }
    }

    fn for_mode(mode: TemporalMode) -> Option<Self> {
        let (_, _, start, end) = exact_window(mode)?;
        let mut input = Self::new(start, end);
        if let TemporalMode::FrameEcho {
            delay_frames,
            mix_permille,
            mix_end_permille,
            ..
        } = mode
        {
            input.delay_frames = delay_frames.to_string();
            input.mix_permille = mix_permille.to_string();
            input.linear_mix = mix_end_permille.is_some();
            input.mix_end_permille = mix_end_permille
                .unwrap_or(if mix_permille == 1000 { 0 } else { 1000 })
                .to_string();
        }
        Some(input)
    }

    fn default_echo(span: ReverseBounds) -> Self {
        let end = span.first.saturating_add(6).min(span.end);
        let mut input = Self::new(span.first, end);
        if end.saturating_sub(span.first) == 2 {
            input.delay_frames = "1".into();
        }
        input
    }

    fn echo_values(&self) -> Result<(u8, u16, Option<u16>)> {
        let exact_u16 = |value: &str| {
            (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
                .then(|| value.parse::<u16>().ok())
                .flatten()
        };
        let delay = exact_u16(&self.delay_frames)
            .filter(|value| (1..=8).contains(value))
            .context("Задержка: введите целое число от 1 до 8 кадров.")?;
        if self.linear_mix {
            let first = exact_u16(&self.mix_permille)
                .filter(|value| *value <= 1000)
                .context("Примесь в начале: введите целое число от 0 до 1000‰.")?;
            let last = exact_u16(&self.mix_end_permille)
                .filter(|value| *value <= 1000)
                .context("Примесь в конце: введите целое число от 0 до 1000‰.")?;
            anyhow::ensure!(
                first != last,
                "Начальная и конечная примесь должны различаться."
            );
            Ok((delay as u8, first, Some(last)))
        } else {
            let mix = exact_u16(&self.mix_permille)
                .filter(|value| (1..=1000).contains(value))
                .context("Примесь: введите целое число от 1 до 1000‰.")?;
            Ok((delay as u8, mix, None))
        }
    }

    fn exact(
        &self,
        kind: ExactKind,
        span: ReverseBounds,
        stroke: &TemporalStroke,
    ) -> Result<TemporalStroke> {
        let first = self
            .start
            .trim()
            .parse::<u64>()
            .context("Source IN: введите целый номер кадра.")?;
        let last = self
            .end
            .trim()
            .parse::<u64>()
            .context("Source OUT: введите целый номер кадра.")?;
        let window = match kind {
            ExactKind::Reverse => "Окно реверса",
            ExactKind::HalfSpeed => "Окно полускорости",
            ExactKind::DoubleSpeed => "Окно 2×",
            ExactKind::FrameEcho => "Окно эха",
        };
        anyhow::ensure!(
            first >= span.first && last <= span.end,
            "{window} целиком должно быть внутри обрезки Source [{}, {}).",
            span.first,
            span.end
        );
        let fps = span.fps;
        let (mode, (start_ms, end_ms)) = match kind {
            ExactKind::Reverse => (
                TemporalMode::ReverseFrames {
                    fps,
                    start_frame: first,
                    end_frame: last,
                },
                reverse_frame_shadow(fps, first, last)?,
            ),
            ExactKind::HalfSpeed => (
                TemporalMode::HalfSpeedFrames {
                    fps,
                    start_frame: first,
                    end_frame: last,
                },
                half_speed_frame_shadow(fps, first, last)?,
            ),
            ExactKind::DoubleSpeed => (
                TemporalMode::DoubleSpeedFrames {
                    fps,
                    start_frame: first,
                    end_frame: last,
                },
                double_speed_frame_shadow(fps, first, last)?,
            ),
            ExactKind::FrameEcho => {
                let (delay_frames, mix_permille, mix_end_permille) = self.echo_values()?;
                let shadow = frame_echo_frame_shadow_with_ramp(
                    fps,
                    first,
                    last,
                    delay_frames,
                    mix_permille,
                    mix_end_permille,
                )?;
                anyhow::ensure!(
                    last.checked_sub(1).and_then(|n| frame_echo_donor(first, last, n, span.first, delay_frames)).is_some(),
                    "В окне нет ни одного кадра с донором внутри обрезки. Продлите окно или уменьшите задержку."
                );
                (
                    TemporalMode::FrameEcho {
                        fps,
                        start_frame: first,
                        end_frame: last,
                        delay_frames,
                        mix_permille,
                        mix_end_permille,
                    },
                    shadow,
                )
            }
        };
        Ok(TemporalStroke {
            mode,
            start_ms,
            end_ms,
            ..stroke.clone()
        })
    }
}

#[derive(Clone, Copy)]
struct ReverseBounds {
    fps: u32,
    first: u64,
    end: u64,
}

fn reverse_bounds(cut: &Timeline, target: &Target) -> Result<ReverseBounds> {
    anyhow::ensure!(
        cut.native_v1.is_none(),
        "Покадровая кисть не поддерживает Native V1."
    );
    anyhow::ensure!(
        target.eligible,
        "Покадровая кисть доступна только на обычном V1 вперёд, 1×."
    );
    anyhow::ensure!(
        !cut.track_locks.is_edit_locked(EditLane::V1),
        "Снимите EDIT LOCK с V1."
    );
    let fps = cut.base.fps;
    let (first, end) = reverse_trim_frames(target.trim_in, target.trim_out, fps)?;
    anyhow::ensure!(
        end - first >= 2,
        "В обрезке нужно хотя бы два точных кадра."
    );
    Ok(ReverseBounds { fps, first, end })
}

#[derive(Clone, PartialEq)]
struct ReverseStamp {
    rev: u64,
    project: Option<PathBuf>,
    selection: Option<Selection>,
    clip: u64,
    media: Media,
    trim: (u64, u64),
    input: ReverseInput,
    stroke: TemporalStroke,
    original: Option<TemporalStroke>,
}

struct ReverseJob {
    stamp: ReverseStamp,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<TemporalReverseWitness>>,
}

struct ReverseProof {
    stamp: ReverseStamp,
    witness: TemporalReverseWitness,
}

fn reverse_strokes(cut: &Timeline, stamp: &ReverseStamp) -> Result<Vec<TemporalStroke>> {
    let mut strokes = cut.temporal_strokes_for(stamp.clip).to_vec();
    let slot = strokes
        .iter()
        .position(|stroke| stroke.id == stamp.stroke.id);
    anyhow::ensure!(
        slot.map(|i| &strokes[i]) == stamp.original.as_ref(),
        "Сохранённый мазок уже изменился. Выберите его заново."
    );
    if let Some(slot) = slot {
        strokes[slot] = stamp.stroke.clone();
    } else {
        strokes.push(stamp.stroke.clone());
    }
    Ok(strokes)
}

struct DraftStroke {
    stroke: TemporalStroke,
    /// Snapshot of the authored stroke at selection time, or None for a new ID.
    original: Option<TemporalStroke>,
}

#[derive(Clone)]
struct Target {
    id: u64,
    ordinal: usize,
    name: String,
    trim_in: u64,
    trim_out: u64,
    source_duration: u64,
    timeline_start: u64,
    eligible: bool,
}

impl Target {
    fn from_clip(cut: &Timeline, clip: &Clip, ordinal: usize, timeline_start: u64) -> Self {
        Self {
            id: clip.id,
            ordinal,
            name: clip
                .media
                .path
                .file_name()
                .unwrap_or(clip.media.path.as_os_str())
                .to_string_lossy()
                .into_owned(),
            trim_in: clip.in_ms,
            trim_out: clip.out_ms,
            source_duration: clip.media.duration_ms,
            timeline_start,
            eligible: cut.temporal_enabled(clip.id),
        }
    }

    fn duration(&self) -> u64 {
        self.trim_out.saturating_sub(self.trim_in)
    }

    fn local(&self, source: u64) -> i64 {
        let signed = i128::from(source) - i128::from(self.trim_in);
        signed.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
    }

    fn source_at(&self, clock: u64) -> Option<u64> {
        let local = clock.checked_sub(self.timeline_start)?;
        (local < self.duration()).then(|| self.trim_in + local)
    }

    fn timeline_at(&self, source: u64) -> Option<u64> {
        (self.trim_in..self.trim_out)
            .contains(&source)
            .then(|| self.timeline_start.saturating_add(source - self.trim_in))
    }

    fn visible(&self, stroke: &TemporalStroke) -> Option<(u64, u64)> {
        let from = stroke.start_ms.max(self.trim_in);
        let to = stroke.end_ms.min(self.trim_out);
        (from < to).then_some((from, to))
    }

    fn midpoint(&self, stroke: &TemporalStroke) -> Option<u64> {
        // Never imply that a millisecond seek locates a physical donor.
        if stroke.mode.is_exact_frame_mode() {
            return None;
        }
        let (from, to) = self.visible(stroke)?;
        self.timeline_at(from + (to - from) / 2)
    }
}

#[derive(Clone, Copy)]
enum Action {
    Close,
    Pick(u64),
    New,
    Select(u64),
    Seek(u64),
    Apply,
    Remove,
    AnalyzeFollow,
    LoadSubjectFollow,
    ChooseSubjectFollow(bool),
    RejectSubjectFollow,
    CancelFollow,
    ApplyFollow,
    ClearFollow,
    ReloadFollow,
    ReviewImpact,
    CancelImpact,
    ApplyImpact,
    RejectImpact,
    VerifyReverse,
    CancelReverse,
    BeginPoints,
    InspectFreezeMap,
    CancelFreezeMap,
}

impl TemporalUi {
    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    pub(super) fn follow_busy(&self) -> bool {
        self.follow.job.is_some()
            || self.impact.job.is_some()
            || self.reverse.job.is_some()
            || self.freeze_map.busy()
    }

    fn close(&mut self) {
        self.freeze_map.hide();
        self.follow.discard();
        self.impact.discard();
        self.open = false;
        self.reverse.set_stroke(None);
        self.draft = None;
        self.dragging = false;
        self.points = PointsUi::default();
        self.status = None;
    }

    fn set_draft(&mut self, draft: Option<DraftStroke>) {
        self.freeze_map.hide();
        self.follow.discard();
        self.impact.discard();
        self.reverse
            .set_stroke(draft.as_ref().map(|draft| &draft.stroke));
        self.draft = draft;
        self.dragging = false;
        self.points = PointsUi::default();
        self.pick_spacing = MIN_PICK_SPACING;
        self.status = None;
    }

    fn edit_point(&mut self, slot: usize, edit: PointEdit) {
        if self.points.stale_file {
            return;
        }
        let Some(draft) = &mut self.draft else { return };
        let mut next = draft.stroke.points.clone();
        let selected = match edit {
            PointEdit::Move(value) => {
                if points_math::move_point(&mut next, slot, value) {
                    Some(slot)
                } else {
                    // A valid no-op (e.g. .5 written as .500) restores the
                    // field spelling without invalidating the checked draft.
                    if let Some(vertex) = next.get(slot).copied() {
                        self.points.select(slot, vertex);
                    }
                    return;
                }
            }
            PointEdit::Insert => points_math::insert_midpoint(&mut next, slot),
            PointEdit::Remove => points_math::remove_point(&mut next, slot),
        };
        let Some(selected) = selected else {
            self.points.note = Some("Точки не изменены: нет допустимой позиции для этой операции.");
            return;
        };
        if !self
            .points
            .stamp
            .as_ref()
            .is_some_and(PointsStamp::source_matches)
        {
            self.points.stale_file = true;
            self.points.note =
                Some("Исходник изменился. Закройте кисть и заново откройте нужный мазок.");
            self.reverse.invalidate();
            self.status = None;
            return;
        }
        draft.stroke.points = next;
        self.points.edited = true;
        self.points.select(selected, draft.stroke.points[selected]);
        self.reverse.invalidate();
        self.status = None;
    }

    fn exact_brush_kind(&self) -> Option<ExactKind> {
        let draft = self.draft.as_ref()?;
        exact_window(draft.stroke.mode)
            .or_else(|| exact_window(draft.original.as_ref()?.mode))
            .map(|(kind, _, _, _)| kind)
    }

    fn exact_brush_selected(&self) -> bool {
        self.exact_brush_kind().is_some()
    }

    fn info(&mut self, message: impl Into<String>) {
        self.status = Some((message.into(), false));
    }

    fn error(&mut self, message: impl Into<String>) {
        self.status = Some((message.into(), true));
    }
}

fn targets(cut: &Timeline) -> Vec<Target> {
    cut.base
        .clips
        .iter()
        .zip(cut.video_spans())
        .enumerate()
        .map(|(index, (clip, span))| Target::from_clip(cut, clip, index + 1, span.start_ms))
        .collect()
}

fn next_id(strokes: &[TemporalStroke]) -> Option<u64> {
    // IDs are scoped to one clip. Use a vacant id even after removing a stroke.
    (1..=MAX_TEMPORAL_STROKES_PER_CLIP as u64 + 1)
        .find(|id| strokes.iter().all(|stroke| stroke.id != *id))
}

fn new_draft(target: &Target, strokes: &[TemporalStroke], playhead: u64) -> Option<DraftStroke> {
    if !target.eligible || strokes.len() >= MAX_TEMPORAL_STROKES_PER_CLIP {
        return None;
    }
    let limit = target.trim_out.min(MAX_TEMPORAL_TIME_MS);
    if limit <= target.trim_in {
        return None;
    }
    let start = target
        .source_at(playhead)
        .unwrap_or(target.trim_in)
        .clamp(target.trim_in, limit - 1);
    let end = start.saturating_add(1000).min(limit);
    Some(DraftStroke {
        stroke: TemporalStroke {
            id: next_id(strokes)?,
            start_ms: start,
            end_ms: end,
            mode: TemporalMode::Freeze {
                anchor_ms: start.saturating_sub(250).max(target.trim_in),
            },
            points: Vec::new(),
            radius: 0.075,
            feather: 0.45,
            strength: 1.0,
        },
        original: None,
    })
}

fn edit_existing(stroke: &TemporalStroke) -> DraftStroke {
    DraftStroke {
        stroke: stroke.clone(),
        original: Some(stroke.clone()),
    }
}

impl Studio {
    pub(super) fn temporal_open(&mut self, ctx: &egui::Context) {
        if self.temporal16.open {
            return;
        }
        let items = targets(&self.cut);
        let selected = match self.choice {
            Some(Selection::Video(id)) => items.iter().find(|t| t.id == id),
            _ => None,
        };
        let target = selected
            .or_else(|| {
                self.temporal16
                    .clip_id
                    .and_then(|id| items.iter().find(|t| t.id == id && t.eligible))
            })
            .or_else(|| {
                items
                    .iter()
                    .find(|t| t.eligible && t.source_at(self.at).is_some())
            })
            .or_else(|| items.iter().find(|t| t.eligible));
        if let Some(target) = target {
            self.temporal_select_target(target);
        } else {
            self.stop();
            self.temporal16.clip_id = None;
            self.temporal16.set_draft(None);
        }
        self.temporal16.section = Section::Brush;
        self.temporal16.open = true;
        ctx.request_repaint();
    }

    pub(super) fn temporal_open_at(&mut self, ctx: &egui::Context, id: u64) {
        if let Some(target) = targets(&self.cut).into_iter().find(|t| t.id == id) {
            self.temporal_select_target(&target);
            self.temporal16.section = Section::Brush;
            self.temporal16.open = true;
            ctx.request_repaint();
        }
    }

    fn temporal_select_target(&mut self, target: &Target) {
        self.temporal16.clip_id = Some(target.id);
        let enter = if target.eligible {
            target.source_at(self.at).map_or_else(
                || target.timeline_start.saturating_add(target.duration() / 2),
                |_| self.at,
            )
        } else {
            self.at
        };
        let strokes = self.cut.temporal_strokes_for(target.id);
        let start = target.source_at(enter);
        let existing = strokes
            .iter()
            .find(|stroke| start.is_some_and(|t| stroke.start_ms <= t && t < stroke.end_ms));
        let draft = existing
            .or_else(|| strokes.first())
            .map(edit_existing)
            .or_else(|| new_draft(target, strokes, enter));
        self.temporal16.set_draft(draft);
        // Pause playback, without altering the underlying selection or history.
        self.seek(enter);
    }

    fn point_authoring_idle(&self) -> bool {
        self.temporal16.open
            && self.temporal16.section == Section::Brush
            && self.pending.is_none()
            && self.media_proof_switch.is_none()
            && !self.closing
            && !self.exiting
            && !self.importing
            && self.stream.is_none()
            && !self.autoplay
            && self.progress.is_none()
            && !self.recovery_blocks_editor()
            && !self.branch_busy()
            && !self.autocut_write_busy()
            && !self.temporal16.follow_busy()
            && !self.cut.track_locks.is_edit_locked(EditLane::V1)
    }

    fn begin_temporal_points(&mut self) -> Result<()> {
        anyhow::ensure!(
            self.point_authoring_idle(),
            "Точки недоступны при EDIT LOCK V1 или во время другой операции."
        );
        let id = self.temporal16.clip_id.context("Выберите мазок V1.")?;
        let clip = self
            .cut
            .base
            .clips
            .iter()
            .find(|clip| clip.id == id)
            .filter(|_| self.cut.temporal_enabled(id))
            .context("Клип V1 недоступен для правки точек.")?;
        let draft = self
            .temporal16
            .draft
            .as_ref()
            .context("Выберите сохранённый мазок.")?;
        let saved = draft
            .original
            .as_ref()
            .context("Сначала примените нарисованный мазок.")?;
        anyhow::ensure!(
            self.cut.temporal_strokes_for(id).iter().any(|s| s == saved),
            "Сохранённый мазок уже изменился. Выберите его заново."
        );
        let first = *draft
            .stroke
            .points
            .first()
            .context("В контуре пока нет точек.")?;
        anyhow::ensure!(
            !self.temporal16.points.stale_file,
            "Исходник изменился. Откройте сохранённый мазок заново."
        );
        if self.temporal16.points.edited {
            let valid = self
                .temporal16
                .points
                .stamp
                .as_ref()
                .is_some_and(|stamp| stamp.matches(self) && stamp.source_matches());
            anyhow::ensure!(
                valid,
                "Черновик точек устарел. Откройте сохранённый мазок заново."
            );
        } else {
            let source = PointFileStamp::read(&clip.media.path)
                .context("Нужен доступный обычный файл исходника.")?;
            self.temporal16.points.stamp = Some(PointsStamp {
                rev: self.rev,
                project: self.file.clone(),
                selection: self.choice,
                clip: id,
                media: clip.media.clone(),
                trim: (clip.in_ms, clip.out_ms),
                saved: saved.clone(),
                source,
            });
        }
        self.temporal16.dragging = false;
        self.temporal16.points.active = true;
        self.temporal16.points.select(0, first);
        Ok(())
    }

    pub(super) fn temporal_window(&mut self, ctx: &egui::Context) {
        self.poll_temporal_follow(ctx);
        self.poll_brush_impact(ctx);
        self.guard_freeze_map_ui();
        if !self.temporal16.open {
            return;
        }
        // Other panels/workers may have updated the project between the
        // early proof tick and drawing this modal. Never draw a stale badge.
        if self.temporal16.reverse.checked.is_some() {
            let current = self.temporal_reverse_stamp().ok();
            if self
                .temporal16
                .reverse
                .checked
                .as_ref()
                .is_some_and(|proof| current.as_ref() != Some(&proof.stamp))
            {
                self.temporal16.reverse.invalidate();
                self.temporal16.status = None;
            }
        }
        let cancel_points_escape = self.temporal16.points.gesture.is_some()
            && ctx.input(|input| input.key_pressed(egui::Key::Escape));
        if cancel_points_escape {
            self.temporal16.points.gesture = None;
        }
        let items = targets(&self.cut);
        let selected = self.temporal16.clip_id;
        let target = items.iter().find(|t| Some(t.id) == selected);
        self.sync_temporal_follow(target);
        let follow =
            (self.temporal16.section == Section::Follow).then(|| self.temporal_follow_view(target));
        if self.temporal16.follow.subject.active {
            self.sync_temporal_subject(ctx, follow.as_ref().and_then(|view| view.subject_scope.clone()));
        }
        if self.temporal16.section == Section::Impact {
            self.sync_brush_impact(target);
        }
        let impact =
            (self.temporal16.section == Section::Impact).then(|| self.brush_impact_view(target));
        let guide_reference = target.and_then(|target| {
            let stroke = self.temporal16.draft.as_ref()?.original.as_ref()?;
            let attached = self.cut.temporal_follow(target.id, stroke.id);
            let reference = if self.temporal16.section == Section::Follow {
                self.temporal16.follow.reference_ms
            } else if let Some(working) = &self.temporal16.follow.working {
                Some(working.reference_ms)
            } else {
                attached.map(|motion| motion.reference_ms)
            };
            reference.filter(|source| target.timeline_at(*source).is_some())
        });
        let strokes = target.map_or(&[] as &[TemporalStroke], |t| {
            self.cut.temporal_strokes_for(t.id)
        });
        // A composed texture is no longer trustworthy after project edits or
        // while a requested frame is still decoding. Grid is explicit fallback.
        let current_texture = self.texture.as_ref().filter(|_| {
            target.is_some_and(|t| t.eligible && t.source_at(self.at).is_some())
                && !self.still_busy
                && self.stream.is_none()
                && self.visible_rev == self.rev
                && self.draft_cancel.is_none()
                && self.draft_error.is_none()
                && self.draft.as_ref().is_some_and(|draft| {
                    draft.rev == self.rev
                        && self.still_requested == Some((draft.rev, still_at(draft, self.at)))
                })
        });
        let screen = ctx.screen_rect();
        let width = (screen.width() - 48.0).clamp(300.0, 866.0);
        let max_body = (screen.height() - 172.0).clamp(175.0, 680.0);
        let aspect = self.cut.base.width.max(1) as f32 / self.cut.base.height.max(1) as f32;
        let reverse = target
            .map(|target| reverse_bounds(&self.cut, target).map_err(|error| format!("{error:#}")));
        let view = View {
            targets: &items,
            target,
            strokes,
            texture: current_texture,
            aspect,
            playhead: self.at,
            max_body,
            guide_reference,
            follow: follow.as_ref(),
            impact: impact.as_ref(),
            reverse: reverse.as_ref(),
            points_idle: self.point_authoring_idle(),
            points_current: self
                .temporal16
                .points
                .stamp
                .as_ref()
                .is_some_and(|stamp| stamp.matches(self)),
            points_locked: self.cut.track_locks.is_edit_locked(EditLane::V1),
            freeze_map_available: self.freeze_map_available(),
        };
        let frame = egui::Frame::popup(&ctx.style())
            .fill(design::PANEL)
            .stroke(Stroke::new(1.0_f32, design::LINE))
            .corner_radius(6_u8)
            .inner_margin(16);
        let response = egui::Modal::new(egui::Id::new(MODAL_ID))
            .frame(frame)
            .backdrop_color(C::from_black_alpha(158))
            .show(ctx, |ui| {
                ui.set_width(width);
                show_editor(ui, &mut self.temporal16, view)
            });
        let prefer_close = self.temporal16.exact_brush_selected()
            || self.temporal16.points.active
            || self.temporal16.points.edited
            || self.temporal16.points.stale_file
            || self.temporal16.freeze_map.engaged()
            || self.temporal16.follow.subject.active;
        let should_close = response.should_close();
        let action = settle_temporal_modal_action(
            response.inner,
            should_close,
            cancel_points_escape,
            prefer_close,
        );
        if let Some(action) = action {
            self.temporal_action(ctx, action);
            ctx.request_repaint();
        }
    }

    pub(super) fn temporal_reverse_busy(&self) -> bool {
        self.temporal16.reverse.job.is_some()
            || self.temporal16.freeze_map.busy()
            || self.temporal16.follow.subject_busy()
    }

    pub(super) fn temporal_reverse_abort(&mut self) {
        if self.temporal16.exact_brush_selected()
            || self.temporal16.freeze_map.engaged()
            || self.temporal16.follow.subject.active
            || self.temporal_reverse_busy()
        {
            self.temporal16.close();
        }
    }

    fn temporal_reverse_stamp(&self) -> Result<ReverseStamp> {
        let state = &self.temporal16;
        anyhow::ensure!(
            state.open
                && state.section == Section::Brush
                && self.pending.is_none()
                && self.media_proof_switch.is_none()
                && !self.closing
                && !self.exiting
                && !self.importing
                && self.stream.is_none()
                && !self.autoplay
                && self.progress.is_none()
                && !self.recovery_blocks_editor()
                && !self.branch_busy()
                && !self.autocut_write_busy(),
            "Вернитесь к текущему мазку на паузе и проверьте его снова."
        );
        let id = state
            .clip_id
            .context("Выберите клип V1 для покадровой кисти.")?;
        let clip = self
            .cut
            .base
            .clips
            .iter()
            .find(|clip| clip.id == id)
            .context("Клип V1 больше не доступен.")?;
        let target = Target::from_clip(&self.cut, clip, 0, 0);
        let span = reverse_bounds(&self.cut, &target)?;
        let draft = state
            .draft
            .as_ref()
            .filter(|draft| draft.stroke.mode.is_exact_frame_mode())
            .context("Выберите покадровый режим кисти.")?;
        let (kind, _, _, _) = exact_window(draft.stroke.mode).context("Нет покадрового режима.")?;
        let input = state
            .reverse
            .input
            .as_ref()
            .context("Задайте окно Source.")?;
        let stroke = input.exact(kind, span, &draft.stroke)?;
        stroke.validate()?;
        anyhow::ensure!(
            draft.original.as_ref() != Some(&stroke),
            "Мазок не изменён."
        );
        Ok(ReverseStamp {
            rev: self.rev,
            project: self.file.clone(),
            selection: self.choice,
            clip: id,
            media: clip.media.clone(),
            trim: (clip.in_ms, clip.out_ms),
            input: input.clone(),
            stroke,
            original: draft.original.clone(),
        })
    }

    fn start_temporal_reverse(&mut self, ctx: &egui::Context) {
        if self.temporal16.follow_busy() {
            return;
        }
        self.temporal16.reverse.invalidate();
        let kind = self
            .temporal16
            .exact_brush_kind()
            .unwrap_or(ExactKind::Reverse);
        let candidate = (|| {
            let stamp = self.temporal_reverse_stamp()?;
            match kind {
                ExactKind::Reverse => self
                    .cut
                    .validate_temporal_reverse_target(stamp.clip, &stamp.stroke)?,
                ExactKind::HalfSpeed => self
                    .cut
                    .validate_temporal_half_speed_target(stamp.clip, &stamp.stroke)?,
                ExactKind::DoubleSpeed => self
                    .cut
                    .validate_temporal_double_speed_target(stamp.clip, &stamp.stroke)?,
                ExactKind::FrameEcho => self
                    .cut
                    .validate_temporal_frame_echo_target(stamp.clip, &stamp.stroke)?,
            }
            let next = reverse_strokes(&self.cut, &stamp)?;
            let mut candidate = self.cut.clone();
            candidate.set_temporal_strokes(stamp.clip, next)?;
            Ok::<_, anyhow::Error>((stamp, candidate, self.tools()?))
        })();
        let (stamp, candidate, tools) = match candidate {
            Ok(parts) => parts,
            Err(error) => {
                self.temporal16
                    .error(format!("{}: проверка не пройдена: {error:#}", kind.label()));
                return;
            }
        };
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = Arc::clone(&cancel);
        let gate = self.render_gate.clone();
        let wake = ctx.clone();
        let clip = stamp.clip;
        if let Some(draft) = &self.draft_cancel {
            draft.store(true, Ordering::Release);
        }
        match thread::Builder::new()
            .name("kadrs-temporal-reverse-proof".into())
            .spawn(move || {
                let result = (|| {
                    let _held = follow_render_gate(&gate, &token)?;
                    match kind {
                        ExactKind::Reverse => {
                            verify_temporal_reverse_clip(&tools, &candidate, clip, &token)
                        }
                        ExactKind::HalfSpeed => {
                            verify_temporal_half_speed_clip(&tools, &candidate, clip, &token)
                        }
                        ExactKind::DoubleSpeed => {
                            verify_temporal_double_speed_clip(&tools, &candidate, clip, &token)
                        }
                        ExactKind::FrameEcho => {
                            verify_temporal_frame_echo_clip(&tools, &candidate, clip, &token)
                        }
                    }
                })();
                let _ = tx.send(result);
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.temporal16.reverse.job = Some(ReverseJob { stamp, cancel, rx });
                self.temporal16
                    .info("Проверяем физические кадры оригинала. Монтаж не изменён.");
                ctx.request_repaint_after(Duration::from_millis(100));
            }
            Err(error) => self
                .temporal16
                .error(format!("{}: проверка не запущена: {error}", kind.label())),
        }
    }

    pub(super) fn temporal_reverse_tick(&mut self, ctx: &egui::Context) {
        // The same early drain used by other reviewed proofs survives
        // New/Open/Quit even when the editor modal is no longer painted.
        if self.temporal16.follow.subject_busy() {
            self.poll_temporal_follow(ctx);
        }
        self.tick_freeze_map(ctx);
        let rev = &self.temporal16.reverse;
        if rev.job.is_none() && rev.checked.is_none() {
            return;
        }
        let current = self.temporal_reverse_stamp().ok();
        let stale = rev
            .checked
            .as_ref()
            .is_some_and(|proof| current.as_ref() != Some(&proof.stamp))
            || rev.job.as_ref().is_some_and(|job| {
                !job.cancel.load(Ordering::Acquire) && current.as_ref() != Some(&job.stamp)
            });
        if stale {
            self.temporal16.reverse.invalidate();
            self.temporal16.status = None;
        }
        let result = self
            .temporal16
            .reverse
            .job
            .as_ref()
            .and_then(|job| match job.rx.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(anyhow::anyhow!(
                    "Проверка исходных кадров завершилась без результата."
                ))),
                Err(mpsc::TryRecvError::Empty) => None,
            });
        if let Some(result) = result {
            let Some(job) = self.temporal16.reverse.job.take() else {
                return;
            };
            if job.cancel.load(Ordering::Acquire) || current.as_ref() != Some(&job.stamp) {
                return;
            }
            match result {
                Ok(witness) => {
                    self.temporal16.reverse.checked = Some(ReverseProof {
                        stamp: job.stamp,
                        witness,
                    });
                    // The green readiness label is derived from the held
                    // witness after input handling, never stored in a status.
                    self.temporal16.status = None;
                }
                Err(error) => self
                    .temporal16
                    .error(format!("Точное окно не проверено: {error:#}")),
            }
        }
        if self.temporal_reverse_busy() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn apply_temporal_reverse(&mut self) {
        if self.temporal16.follow_busy() {
            return;
        }
        let Some(proof) = self.temporal16.reverse.checked.take() else {
            self.temporal16
                .error("Сначала проверьте физические кадры точного окна.");
            return;
        };
        if self.temporal_reverse_stamp().as_ref().ok() != Some(&proof.stamp) {
            self.temporal16
                .error("Черновик устарел. Проверьте точное окно заново.");
            return;
        }
        if let Err(error) = proof.witness.revalidate() {
            self.temporal16
                .error(format!("Оригинал изменился после проверки: {error:#}"));
            return;
        }
        let stamp = proof.stamp;
        let result = self.mutate(|cut| {
            let next = reverse_strokes(cut, &stamp)?;
            cut.set_temporal_strokes(stamp.clip, next)
        });
        if result.is_some() {
            self.temporal16
                .set_draft(Some(edit_existing(&stamp.stroke)));
            if stamp.stroke.mode.is_frame_echo() {
                self.temporal16.info("Эхо сохранено. Пересчитывается настоящий кадр Program; отмена доступна после закрытия.");
                self.note("Мазок эха Temporal Brush применён.");
            } else if stamp.stroke.mode.is_double_speed() {
                self.temporal16.info("Режим 2× сохранён. Пересчитывается настоящий кадр Program; отмена доступна после закрытия.");
                self.note("Мазок 2× Temporal Brush применён.");
            } else if stamp.stroke.mode.is_half_speed() {
                self.temporal16.info("Полускорость сохранена. Пересчитывается настоящий кадр Program; отмена доступна после закрытия.");
                self.note("Мазок полускорости Temporal Brush применён.");
            } else {
                self.temporal16.info("Реверс сохранён. Пересчитывается настоящий кадр Program; отмена доступна после закрытия.");
                self.note("Мазок реверса Temporal Brush применён.");
            }
        } else {
            self.temporal16.error(self.note.0.clone());
        }
    }

    fn sync_temporal_follow(&mut self, target: Option<&Target>) {
        let Some(target) = target else {
            if self.temporal16.follow.origin.is_some() {
                self.temporal16.follow.discard();
            }
            return;
        };
        let Some(stroke) = self
            .temporal16
            .draft
            .as_ref()
            .and_then(|draft| draft.original.as_ref())
        else {
            if self.temporal16.follow.origin.is_some() {
                self.temporal16.follow.discard();
            }
            return;
        };
        let id = stroke.id;
        if self
            .temporal16
            .follow
            .origin
            .as_ref()
            .is_some_and(|stamp| stamp.matches(self))
        {
            return;
        }
        let installed = self.cut.temporal_follow(target.id, id).cloned();
        let reference = installed
            .as_ref()
            .map(|binding| binding.reference_ms)
            .or_else(|| default_follow_reference(target, stroke, self.at));
        let origin = FollowStamp::of(self, target.id, id);
        let notice = self.temporal16.follow.status.take();
        self.temporal16.follow.discard();
        self.temporal16.follow.origin = Some(origin);
        self.temporal16.follow.reference_ms = reference;
        self.temporal16.follow.working = installed;
        self.temporal16.follow.status = notice;
    }

    fn temporal_follow_view(&self, target: Option<&Target>) -> FollowView {
        let mut view = FollowView {
            saved: false,
            reference_bounds: None,
            analysis_window: None,
            subject_available: false,
            subject_scope: None,
            installed: false,
            structural_stale: false,
            working_stale: false,
            can_clear: false,
            changed: false,
            error: None,
        };
        if self.temporal16.exact_brush_selected() {
            view.error = Some("Покадровая кисть несовместима со следованием маски XY.".into());
            return view;
        }
        let Some(target) = target else {
            view.error = Some("Сначала выберите клип V1.".into());
            return view;
        };
        let draft = self.temporal16.draft.as_ref();
        let authored = draft
            .and_then(|draft| draft.original.as_ref())
            .and_then(|original| {
                self.cut
                    .temporal_strokes_for(target.id)
                    .iter()
                    .find(|stroke| *stroke == original)
            });
        let Some(stroke) = authored else {
            view.error = Some(
                "Выберите сохранённый мазок в списке или сначала примените новый мазок.".into(),
            );
            return view;
        };
        let installed = self.cut.temporal_follow(target.id, stroke.id);
        view.saved = draft.is_some_and(|draft| &draft.stroke == stroke);
        view.subject_available = view.saved && target.eligible && matches!(stroke.mode, TemporalMode::Freeze { .. });
        view.reference_bounds = target.visible(stroke);
        view.installed = installed.is_some();
        view.structural_stale =
            installed.is_some_and(|old| !old.matches_timeline(&self.cut, target.id, stroke.id));
        view.working_stale = self
            .temporal16
            .follow
            .working
            .as_ref()
            .is_some_and(|draft| !draft.matches_timeline(&self.cut, target.id, stroke.id));
        view.changed = self.temporal16.follow.working.as_ref() != installed;
        let unlocked = !self.cut.track_locks.is_edit_locked(EditLane::V1);
        let exporting = self.progress.is_some();
        view.can_clear = unlocked && !exporting && view.saved && view.installed;
        view.error = if !view.saved {
            Some("Сначала примените изменения мазка во вкладке «Мазок».".into())
        } else if !target.eligible {
            Some("Следование доступно только для обычного клипа V1 на 1×.".into())
        } else if !unlocked {
            Some("V1 защищена EDIT LOCK; сначала снимите защиту.".into())
        } else if exporting {
            Some("Дождитесь окончания экспорта.".into())
        } else if let Some(reference) = self.temporal16.follow.reference_ms {
            match request_for(&self.cut, target.id, stroke.id, reference) {
                Ok(request) => {
                    view.analysis_window = Some((
                        request.seek_ms,
                        request.seek_ms.saturating_add(request.window_ms),
                    ));
                    if view.subject_available && self.temporal_subject_allowed() {
                        view.subject_scope = Some(crate::studio_motion_roi::Scope {
                            project: self.file.clone(),
                            media: request.clip.media.clone(),
                            start_ms: request.seek_ms,
                            duration_ms: request.window_ms,
                        });
                    }
                    None
                }
                Err(error) => Some(format!("Опорный кадр недоступен: {error:#}")),
            }
        } else {
            Some("Опора должна находиться внутри видимой части мазка.".into())
        };
        view
    }

    fn temporal_subject_allowed(&self) -> bool {
        self.temporal16.open
            && self.temporal16.section == Section::Follow
            && self.pending.is_none()
            && self.media_proof_switch.is_none()
            && !self.closing
            && !self.exiting
            && !self.importing
            && self.stream.is_none()
            && !self.autoplay
            && self.progress.is_none()
            && !self.export13.is_open()
            && !self.recovery_blocks_editor()
            && !self.branch_busy()
            && !self.merge18.is_open()
            && !self.autocut_write_busy()
            && !self.cut.track_locks.is_edit_locked(EditLane::V1)
    }

    fn sync_temporal_subject(
        &mut self,
        ctx: &egui::Context,
        scope: Option<crate::studio_motion_roi::Scope>,
    ) {
        let follow = &mut self.temporal16.follow;
        follow.subject.sync(scope);
        follow.subject_changed();
        if let Err(error) = follow.subject.watch_source(ctx) {
            follow.subject.retire_anchor();
            follow.reject_subject();
            follow.status(format!("Исходник изменился. Загрузите кадр области заново: {error:#}"), true);
        }
    }

    fn choose_temporal_subject(&mut self, active: bool) {
        let Some(stamp) = self.temporal16.follow.origin.clone().filter(|stamp| stamp.matches(self))
        else { return; };
        let target = targets(&self.cut).into_iter().find(|item| item.id == stamp.clip);
        let available = self.temporal_follow_view(target.as_ref());
        if active && available.subject_scope.is_none() {
            return;
        }
        let installed = (!active)
            .then(|| self.cut.temporal_follow(stamp.clip, stamp.stroke).cloned())
            .flatten();
        let follow = &mut self.temporal16.follow;
        if active == follow.subject.active {
            return;
        }
        follow.cancel();
        follow.subject = SubjectFollow::default();
        follow.subject.active = active;
        follow.subject.sync(active.then_some(available.subject_scope).flatten());
        follow.working = installed;
        follow.status = None;
    }

    fn start_temporal_follow(&mut self, ctx: &egui::Context, load_subject: bool) {
        if self.temporal16.follow_busy() {
            return;
        }
        let Some(stamp) = self
            .temporal16
            .follow
            .origin
            .clone()
            .filter(|stamp| stamp.matches(self))
        else {
            return;
        };
        let target = targets(&self.cut)
            .into_iter()
            .find(|target| target.id == stamp.clip);
        let view = self.temporal_follow_view(target.as_ref());
        if let Some(error) = view.error {
            self.temporal16.follow.status(error, true);
            return;
        }
        let Some(reference_ms) = self.temporal16.follow.reference_ms else {
            return;
        };
        let follow = &mut self.temporal16.follow;
        let work = if follow.subject.active {
            let Some(scope) = view.subject_scope else { return; };
            follow.working = None;
            follow.subject.sync(Some(scope));
            match follow.subject.work(load_subject) {
                Ok(Some(work)) => work,
                Ok(None) => return,
                Err(error) => {
                    follow.subject.retire_anchor();
                    follow.status(format!("Исходник не подтверждён: {error:#}. Загрузите кадр области заново."), true);
                    return;
                }
            }
        } else if load_subject {
            return;
        } else {
            FollowWork::Global
        };
        let tools = match self.tools() {
            Ok(tools) => tools,
            Err(error) => {
                self.temporal16.follow.status(format!("{error:#}"), true);
                return;
            }
        };
        self.stop();
        if let Some(cancel) = &self.draft_cancel {
            cancel.store(true, Ordering::Release);
        }
        let gate = self.render_gate.clone();
        let cut = self.cut.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = cancel.clone();
        let wake = ctx.clone();
        let (tx, rx) = mpsc::channel();
        let (clip, stroke) = (stamp.clip, stamp.stroke);
        self.temporal16.follow.status = None;
        let worker = work.clone();
        match thread::Builder::new()
            .name("kadrs-temporal-follow".into())
            .spawn(move || {
                let result = (|| {
                    let _held = follow_render_gate(&gate, &token)?;
                    worker.run(&tools, &cut, clip, stroke, reference_ms, &token)
                })();
                let _ = tx.send(result);
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.temporal16.follow.job = Some(FollowJob {
                    stamp,
                    reference_ms,
                    work,
                    cancel,
                    rx,
                })
            }
            Err(error) => self
                .temporal16
                .follow
                .status(format!("Не удалось запустить анализ: {error}"), true),
        }
    }

    fn poll_temporal_follow(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.temporal16.follow.job else {
            return;
        };
        let result = match job.rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Анализ завершился без результата"))
            }
        };
        let job = self
            .temporal16
            .follow
            .job
            .take()
            .expect("polled follow result");
        if !self.temporal16.open
            || !job.stamp.matches(self)
            || (job.work.subject() && !self.temporal_subject_allowed())
            || !self.temporal16.follow.subject.current(&job.work)
            || self.temporal16.follow.reference_ms != Some(job.reference_ms)
            || self
                .temporal16
                .draft
                .as_ref()
                .is_none_or(|draft| draft.original.as_ref() != Some(&draft.stroke))
        {
            return;
        }
        if job.cancel.load(Ordering::Acquire) {
            self.temporal16
                .follow
                .status("Анализ отменён. Монтаж не изменён.", false);
            return;
        }
        let result = match (job.work, result) {
            (FollowWork::Anchor(ticket), Ok(FollowOutput::Anchor(anchor))) => {
                self.temporal16
                    .follow
                    .subject
                    .install_frame(ctx, &ticket, *anchor)
                    .map(|()| None)
            }
            (work @ (FollowWork::Global | FollowWork::Measure(_)), Ok(FollowOutput::Motion(motion)))
                if motion.matches_timeline(&self.cut, job.stamp.clip, job.stamp.stroke)
                    && motion.reference_ms == job.reference_ms =>
            {
                if let FollowWork::Measure(receipt) = work {
                    self.temporal16.follow.subject.review(receipt).map(|()| Some(*motion))
                } else {
                    Ok(Some(*motion))
                }
            }
            (_, Ok(_)) => Err(anyhow::anyhow!("Измерение больше не соответствует мазку.")),
            (_, Err(error)) => Err(error),
        };
        let follow = &mut self.temporal16.follow;
        match result {
            Ok(Some(motion)) => {
                follow.working = Some(motion);
                follow.status(
                    if follow.subject.active {
                        "Путь области измерен. Проверьте параметры; проект ещё не изменён."
                    } else {
                        "Движение измерено. Направляющая не является рендером; после применения проверьте кадр программы."
                    },
                    false,
                );
            }
            Ok(None) => follow.status(
                "Показан первый реальный кадр окна. Выделите фактурную область и измерьте движение.",
                false,
            ),
            Err(error) => {
                // An old, still-applied attachment stays in the project.
                follow.working = None;
                follow.subject.reject();
                follow.status(
                    format!("Надёжное следование не подготовлено: {error:#}. Монтаж не изменён.",),
                    true,
                );
            }
        }
    }

    fn apply_temporal_follow(&mut self, clear: bool) {
        if self.temporal16.follow.job.is_some() {
            return;
        }
        let Some(stamp) = self
            .temporal16
            .follow
            .origin
            .clone()
            .filter(|stamp| stamp.matches(self))
        else {
            return;
        };
        let target = targets(&self.cut)
            .into_iter()
            .find(|target| target.id == stamp.clip);
        let view = self.temporal_follow_view(target.as_ref());
        let candidate = if clear {
            if !view.can_clear {
                return;
            }
            None
        } else {
            if let Some(error) = view.error {
                self.temporal16.follow.status(error, true);
                return;
            }
            let Some(binding) = self.temporal16.follow.working.clone() else {
                return;
            };
            if view.working_stale
                || !view.changed
                || self.temporal16.follow.reference_ms != Some(binding.reference_ms)
            {
                return;
            }
            Some(binding)
        };
        let (clip, stroke) = (stamp.clip, stamp.stroke);
        let receipt = if !clear && self.temporal16.follow.subject.active {
            let Some(witness) = self.temporal16.follow.subject.reviewed().cloned() else { return; };
            let current = view.subject_scope.as_ref() == Some(&witness.ticket.scope);
            if !current || witness.revalidate().is_err() {
                let follow = &mut self.temporal16.follow;
                follow.subject.retire_anchor();
                follow.reject_subject();
                follow.status("Исходник или область изменились. Загрузите кадр заново; монтаж не изменён.", true);
                return;
            }
            Some(witness)
        } else {
            None
        };
        if self
            .mutate(|cut| {
                cut.set_temporal_follow(clip, stroke, candidate)?;
                if let Some(witness) = &receipt {
                    // In this mode an Apply may only change this attachment;
                    // a routine repair must not fold in another old edit.
                    let mut repaired = cut.clone();
                    repaired.repair_tracks_fx();
                    repaired.repair_transitions();
                    anyhow::ensure!(repaired == *cut, "Проект требует других изменений. Следование не записано.");
                    witness.revalidate()?;
                }
                Ok(())
            })
            .is_none()
        {
            if receipt.as_ref().is_some_and(|witness| witness.revalidate().is_err()) {
                self.temporal16.follow.subject.retire_anchor();
                self.temporal16.follow.reject_subject();
            }
            self.temporal16.follow.status(self.note.0.clone(), true);
            return;
        }
        self.temporal16.follow.discard();
        let message = if clear {
            "Следование убрано. Мазок остался неподвижным."
        } else {
            "Следование применено. Кадр программы пересчитывается; направляющая видна только на опоре."
        };
        self.temporal16.follow.status(message, false);
        self.note(message);
        if let Some(program_ms) = target.as_ref().and_then(|target| {
            self.cut
                .temporal_strokes_for(clip)
                .iter()
                .find(|item| item.id == stroke)
                .and_then(|item| target.midpoint(item))
        }) {
            self.seek(program_ms);
        }
    }

    fn sync_brush_impact(&mut self, target: Option<&Target>) {
        let clip = target.map(|t| t.id);
        let stroke = self
            .temporal16
            .draft
            .as_ref()
            .and_then(|d| d.original.as_ref())
            .map(|s| s.id);
        let (Some(clip), Some(stroke)) = (clip, stroke) else {
            if self.temporal16.impact.origin.is_some() {
                self.temporal16.impact.discard();
            }
            return;
        };
        if self
            .temporal16
            .impact
            .origin
            .as_ref()
            .is_some_and(|stamp| stamp.matches(self))
        {
            return;
        }
        let origin = FollowStamp::of(self, clip, stroke);
        let proposed = self.cut.temporal_impact(clip, stroke);
        let notice = self.temporal16.impact.status.take();
        self.temporal16.impact.discard();
        self.temporal16.impact.origin = Some(origin);
        self.temporal16.impact.proposed = proposed;
        self.temporal16.impact.status = notice;
    }

    fn brush_impact_view(&self, target: Option<&Target>) -> BrushImpactView {
        let mut result = BrushImpactView {
            pulses: self.cut.impact_pulses.clone(),
            can_link: false,
            installed: None,
            canvas_end: self.cut.impact_canvas_end_sample(),
            issue: None,
        };
        if self.temporal16.exact_brush_selected() {
            result.issue = Some("Огибающая Impact недоступна для покадровой кисти.".into());
            return result;
        }
        let Some(target) = target else {
            result.issue = Some("Выберите клип V1.".into());
            return result;
        };
        let Some(draft) = &self.temporal16.draft else {
            result.issue = Some("Выберите сохранённый мазок.".into());
            return result;
        };
        let Some(saved) = draft
            .original
            .as_ref()
            .filter(|stroke| self.cut.temporal_strokes_for(target.id).contains(stroke))
        else {
            result.issue = Some("Создайте и сохраните мазок или выберите его в списке.".into());
            return result;
        };
        result.installed = self.cut.temporal_impact(target.id, saved.id);
        result.issue = if &draft.stroke != saved {
            Some("Сначала примените правки во вкладке «Мазок».".into())
        } else if self.cut.track_locks.is_edit_locked(EditLane::V1) {
            Some("Снимите EDIT LOCK с V1.".into())
        } else if self.progress.is_some() {
            Some("Дождитесь окончания экспорта.".into())
        } else {
            None
        };
        result.can_link = target.eligible && result.issue.is_none();
        result
    }

    fn start_brush_impact(&mut self, ctx: &egui::Context, work: BrushImpactWork) {
        if self.temporal16.follow_busy() {
            return;
        }
        let Some(origin) = self
            .temporal16
            .impact
            .origin
            .clone()
            .filter(|origin| origin.matches(self))
        else {
            return;
        };
        let target = targets(&self.cut)
            .into_iter()
            .find(|target| target.id == origin.clip);
        let available = self.brush_impact_view(target.as_ref());
        let binding = self.temporal16.impact.proposed;
        if let Some(error) = available.issue {
            self.temporal16.impact.note(error, true);
            return;
        }
        if binding == available.installed || (binding.is_some() && !available.can_link) {
            return;
        }
        let source = self
            .cut
            .base
            .clips
            .iter()
            .find(|clip| clip.id == origin.clip)
            .map(|clip| clip.media.path.clone());
        let Some(path) = source else {
            return;
        };
        let tools = if work == BrushImpactWork::Compare {
            match self.tools() {
                Ok(tools) => Some(tools),
                Err(error) => {
                    self.temporal16
                        .impact
                        .note(format!("Рендерер недоступен: {error:#}"), true);
                    return;
                }
            }
        } else {
            None
        };
        let prior_proof = self.temporal16.impact.approved_source().cloned();
        if work == BrushImpactWork::CheckApply && prior_proof.is_none() {
            self.temporal16.impact.note(
                "Сначала проверьте кадр A/B или примите явное ограничение сравнения.",
                true,
            );
            return;
        }
        if work == BrushImpactWork::Compare {
            self.temporal16.impact.invalidate_review();
        }
        self.stop();
        if let Some(cancel) = &self.draft_cancel {
            cancel.store(true, Ordering::Release);
        }
        let gate = self.render_gate.clone();
        let before = self.cut.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = cancel.clone();
        let wake = ctx.clone();
        let (tx, rx) = mpsc::channel();
        let (clip_id, stroke_id) = (origin.clip, origin.stroke);
        self.temporal16.impact.status = None;
        match thread::Builder::new()
            .name("kadrs-temporal-impact".into())
            .spawn(move || {
                let result = (|| {
                    let _guard = follow_render_gate(&gate, &token)?;
                    let seal =
                        SourceStamp::read(&path).context("Не удалось проверить исходник кисти")?;
                    let mut after = before.clone();
                    after.set_temporal_impact(clip_id, stroke_id, binding)?;
                    if work == BrushImpactWork::CheckApply {
                        anyhow::ensure!(
                            prior_proof.as_ref() == Some(&seal),
                            "Исходник кисти изменился. Повторите проверку."
                        );
                        anyhow::ensure!(
                            !token.load(Ordering::Acquire),
                            "Проверка связи Impact отменена"
                        );
                        return Ok(BrushImpactReply::ReadyToApply);
                    }
                    let tools = tools.context("Отсутствует рендерер")?;
                    let frame = render_temporal_impact_ab(
                        &tools, &before, &after, clip_id, stroke_id, &token,
                    );
                    anyhow::ensure!(
                        !token.load(Ordering::Acquire),
                        "Сравнение связи Impact отменено"
                    );
                    anyhow::ensure!(
                        SourceStamp::read(&path)? == seal,
                        "Исходник кисти изменился во время сравнения."
                    );
                    match frame {
                        Ok(frame) => Ok(BrushImpactReply::Compared(seal, frame)),
                        Err(error)
                            if error
                                .downcast_ref::<TemporalImpactAbUnavailable>()
                                .is_some() =>
                        {
                            Ok(BrushImpactReply::Unavailable(seal, format!("{error:#}")))
                        }
                        Err(error) => Err(error),
                    }
                })();
                let _ = tx.send(result);
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.temporal16.impact.job = Some(BrushImpactJob {
                    origin,
                    binding,
                    cancel,
                    rx,
                    work,
                })
            }
            Err(error) => self
                .temporal16
                .impact
                .note(format!("Не удалось запустить сравнение: {error}"), true),
        }
    }

    fn poll_brush_impact(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.temporal16.impact.job else {
            return;
        };
        let result = match job.rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Задача завершилась без результата"))
            }
        };
        let job = self
            .temporal16
            .impact
            .job
            .take()
            .expect("polled Impact binding");
        if !self.temporal16.open
            || self.temporal16.section != Section::Impact
            || !job.origin.matches(self)
            || job.binding != self.temporal16.impact.proposed
            || self.temporal16.impact.origin.as_ref() != Some(&job.origin)
        {
            return;
        }
        if job.cancel.load(Ordering::Acquire) {
            self.temporal16
                .impact
                .note("Задача отменена. Монтаж не изменён.", false);
            return;
        }
        match result {
            Ok(BrushImpactReply::Compared(source, frame)) => {
                match brush_impact_textures(ctx, frame) {
                    Ok(pair) => {
                        self.temporal16.impact.review = Some(BrushReview {
                            binding: job.binding,
                            source,
                            result: BrushReviewResult::Pair(pair),
                        })
                    }
                    Err(error) => self.temporal16.impact.note(format!("{error:#}"), true),
                }
            }
            Ok(BrushImpactReply::Unavailable(source, reason)) => {
                self.temporal16.impact.review = Some(BrushReview {
                    binding: job.binding,
                    source,
                    result: BrushReviewResult::Unavailable(reason),
                });
            }
            Ok(BrushImpactReply::ReadyToApply) => {
                if self.temporal16.impact.approved_source().is_none() {
                    return;
                }
                let target = targets(&self.cut)
                    .into_iter()
                    .find(|target| target.id == job.origin.clip);
                let view = self.brush_impact_view(target.as_ref());
                if let Some(error) = view.issue {
                    self.temporal16.impact.note(error, true);
                    return;
                }
                if view.installed == job.binding || (job.binding.is_some() && !view.can_link) {
                    return;
                }
                if self
                    .mutate(|cut| {
                        cut.set_temporal_impact(job.origin.clip, job.origin.stroke, job.binding)
                    })
                    .is_some()
                {
                    self.temporal16.impact.discard();
                    let message = if job.binding.is_some() {
                        "Связь Impact применена. Изменение отменяется одним шагом."
                    } else {
                        "Маркер отвязан. Мазок продолжает работать с обычной силой."
                    };
                    self.temporal16.impact.note(message, false);
                    self.note(message);
                } else {
                    self.temporal16.impact.invalidate_review();
                    self.temporal16.impact.note(self.note.0.clone(), true);
                }
            }
            Err(error) => {
                self.temporal16.impact.invalidate_review();
                self.temporal16.impact.note(
                    format!("Проверка не завершена: {error:#}. Монтаж не изменён."),
                    true,
                );
            }
        }
    }

    fn temporal_action(&mut self, ctx: &egui::Context, action: Action) {
        match action {
            Action::InspectFreezeMap => return self.start_freeze_map(ctx),
            Action::CancelFreezeMap => {
                self.temporal16.freeze_map.cancel();
                return;
            }
            Action::Apply | Action::Remove if self.temporal16.freeze_map.busy() => {
                // Covers an Apply/Remove coalesced with cancellation/editing.
                return;
            }
            _ => {}
        }
        if matches!(
            action,
            Action::VerifyReverse | Action::Apply | Action::Remove
        ) && (self.temporal16.points.active
            || self.temporal16.points.edited
            || self.temporal16.points.stale_file)
        {
            if self.temporal16.points.unsettled() {
                self.temporal16
                    .error("Сначала завершите перетаскивание или запись координат.");
                return;
            }
            let current = self.point_authoring_idle()
                && self
                    .temporal16
                    .points
                    .stamp
                    .as_ref()
                    .is_some_and(|stamp| stamp.matches(self));
            if !current || self.temporal16.points.stale_file {
                self.temporal16.reverse.invalidate();
                self.temporal16
                    .error("Черновик точек устарел или V1 занят. Откройте мазок заново.");
                return;
            }
            if !self
                .temporal16
                .points
                .stamp
                .as_ref()
                .is_some_and(PointsStamp::source_matches)
            {
                self.temporal16.points.stale_file = true;
                self.temporal16.reverse.invalidate();
                self.temporal16
                    .error("Исходник изменился. Откройте мазок заново.");
                return;
            }
        }
        match action {
            Action::BeginPoints => {
                if let Err(error) = self.begin_temporal_points() {
                    self.temporal16.error(error.to_string());
                }
                return;
            }
            Action::VerifyReverse => {
                self.start_temporal_reverse(ctx);
                return;
            }
            Action::CancelReverse => {
                self.temporal16.reverse.invalidate();
                self.temporal16
                    .info("Проверка остановлена. Монтаж не изменён.");
                return;
            }
            Action::Apply
                if self
                    .temporal16
                    .draft
                    .as_ref()
                    .is_some_and(|draft| draft.stroke.mode.is_exact_frame_mode()) =>
            {
                self.apply_temporal_reverse();
                return;
            }
            Action::ReviewImpact => {
                self.start_brush_impact(ctx, BrushImpactWork::Compare);
                return;
            }
            Action::CancelImpact => {
                self.temporal16.impact.cancel();
                return;
            }
            Action::ApplyImpact => {
                self.start_brush_impact(ctx, BrushImpactWork::CheckApply);
                return;
            }
            Action::RejectImpact => {
                self.temporal16.impact.discard();
                self.temporal16
                    .impact
                    .note("Черновик отклонён. Монтаж не изменён.", false);
                return;
            }
            Action::AnalyzeFollow | Action::LoadSubjectFollow => {
                self.start_temporal_follow(ctx, matches!(action, Action::LoadSubjectFollow));
                return;
            }
            Action::ChooseSubjectFollow(active) => {
                self.choose_temporal_subject(active);
                return;
            }
            Action::RejectSubjectFollow => {
                let follow = &mut self.temporal16.follow;
                follow.reject_subject();
                follow.status("Просмотр области отклонён. Монтаж не изменён.", false);
                return;
            }
            Action::CancelFollow => {
                self.temporal16.follow.cancel();
                return;
            }
            Action::ApplyFollow => {
                self.apply_temporal_follow(false);
                return;
            }
            Action::ClearFollow => {
                self.apply_temporal_follow(true);
                return;
            }
            Action::ReloadFollow => {
                self.temporal16.follow.discard();
                self.temporal16
                    .follow
                    .status("Черновик следования отброшен. Монтаж не изменён.", false);
                return;
            }
            Action::Close => {
                self.temporal16.close();
                return;
            }
            Action::Pick(id) => {
                if let Some(target) = targets(&self.cut).into_iter().find(|t| t.id == id) {
                    self.temporal_select_target(&target);
                }
                return;
            }
            Action::Seek(t) => {
                self.seek(t);
                return;
            }
            _ => {}
        }
        let Some(target) = targets(&self.cut)
            .into_iter()
            .find(|t| Some(t.id) == self.temporal16.clip_id)
        else {
            self.temporal16.error("Клип V1 больше не доступен.");
            return;
        };
        let strokes = self.cut.temporal_strokes_for(target.id);
        match action {
            Action::New => {
                if let Some(draft) = new_draft(&target, strokes, self.at) {
                    self.temporal16.set_draft(Some(draft));
                    self.temporal16
                        .info("Нарисуйте контур, затем нажмите «Применить мазок».");
                } else {
                    self.temporal16
                        .error("Нельзя добавить ещё один мазок в этот клип.");
                }
            }
            Action::Select(id) => {
                if let Some(stroke) = strokes.iter().find(|stroke| stroke.id == id) {
                    let seek_to = target.eligible.then(|| target.midpoint(stroke)).flatten();
                    self.temporal16.set_draft(Some(edit_existing(stroke)));
                    if let Some(t) = seek_to {
                        self.seek(t);
                    }
                }
            }
            Action::Apply | Action::Remove => {
                let Some(draft) = &self.temporal16.draft else {
                    return;
                };
                let draft_stroke = draft.stroke.clone();
                let mut next = strokes.to_vec();
                let index = next.iter().position(|stroke| stroke.id == draft_stroke.id);
                if index.map(|i| &next[i]) != draft.original.as_ref() {
                    self.temporal16
                        .error("Этот мазок уже изменился. Выберите его заново.");
                    return;
                }
                let removing = matches!(action, Action::Remove);
                if removing {
                    let Some(index) = index else { return };
                    next.remove(index);
                } else if let Some(index) = index {
                    next[index] = draft_stroke.clone();
                } else {
                    next.push(draft_stroke.clone());
                }
                if next == strokes {
                    self.temporal16.info("Мазок не изменён.");
                    return;
                }
                if self
                    .mutate(|cut| cut.set_temporal_strokes(target.id, next))
                    .is_none()
                {
                    self.temporal16.error(self.note.0.clone());
                    return;
                }
                if removing {
                    let next = self.cut.temporal_strokes_for(target.id);
                    let draft = next
                        .first()
                        .map(edit_existing)
                        .or_else(|| new_draft(&target, next, self.at));
                    self.temporal16.set_draft(draft);
                    self.temporal16
                        .info("Мазок удалён. Отмена доступна после закрытия.");
                    self.note("Мазок Temporal Brush удалён.");
                } else {
                    let t = target.midpoint(&draft_stroke);
                    self.temporal16
                        .set_draft(Some(edit_existing(&draft_stroke)));
                    if let Some(t) = t {
                        self.seek(t);
                    }
                    self.temporal16.info("Сохранено. Направляющая отключается над холстом; кадр программы пересчитывается.");
                    self.note("Мазок Temporal Brush применён.");
                }
            }
            _ => {}
        }
    }
}

// New Points cancellation never commits a coalesced Apply. Keep the
// preexisting ordering for ordinary Draw when no Points change is pending.
fn settle_temporal_modal_action(
    inner: Option<Action>,
    should_close: bool,
    cancel_points_escape: bool,
    prefer_close: bool,
) -> Option<Action> {
    if cancel_points_escape {
        None
    } else if should_close && prefer_close {
        Some(Action::Close)
    } else {
        inner.or_else(|| should_close.then_some(Action::Close))
    }
}

impl PointsStamp {
    fn matches(&self, app: &Studio) -> bool {
        self.rev == app.rev
            && self.project == app.file
            && self.selection == app.choice
            && app.temporal16.clip_id == Some(self.clip)
            && app.cut.temporal_enabled(self.clip)
            && app
                .temporal16
                .draft
                .as_ref()
                .and_then(|draft| draft.original.as_ref())
                == Some(&self.saved)
            && app
                .cut
                .temporal_strokes_for(self.clip)
                .iter()
                .any(|s| s == &self.saved)
            && app
                .cut
                .base
                .clips
                .iter()
                .find(|clip| clip.id == self.clip)
                .is_some_and(|clip| {
                    clip.media == self.media && (clip.in_ms, clip.out_ms) == self.trim
                })
    }

    fn source_matches(&self) -> bool {
        PointFileStamp::read(&self.media.path).as_ref() == Some(&self.source)
    }
}

fn brush_impact_textures(ctx: &egui::Context, frame: ImpactAbFrame) -> Result<BrushPair> {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let bytes = w
        .checked_mul(h)
        .and_then(|n| n.checked_mul(4))
        .context("Размер кадра A/B вышел за пределы")?;
    anyhow::ensure!(
        w > 0 && h > 0 && frame.before.len() == bytes && frame.after.len() == bytes,
        "Неполная пара A/B Impact"
    );
    let load = |name, rgba| {
        ctx.load_texture(
            name,
            egui::ColorImage::from_rgba_unmultiplied([w, h], rgba),
            egui::TextureOptions::LINEAR,
        )
    };
    Ok(BrushPair {
        before: load("Temporal Impact / Before", &frame.before),
        after: load("Temporal Impact / After", &frame.after),
        frame: frame.frame,
        fps: frame.fps,
    })
}

fn follow_render_gate<'a>(
    gate: &'a Mutex<()>,
    cancel: &AtomicBool,
) -> Result<std::sync::MutexGuard<'a, ()>> {
    loop {
        anyhow::ensure!(
            !cancel.load(Ordering::Acquire),
            "Temporal follow analysis cancelled"
        );
        match gate.try_lock() {
            Ok(held) => return Ok(held),
            Err(std::sync::TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(12)),
            Err(std::sync::TryLockError::Poisoned(_)) => bail!("Shared renderer unavailable"),
        }
    }
}

struct View<'a> {
    targets: &'a [Target],
    target: Option<&'a Target>,
    strokes: &'a [TemporalStroke],
    texture: Option<&'a egui::TextureHandle>,
    aspect: f32,
    playhead: u64,
    max_body: f32,
    guide_reference: Option<u64>,
    follow: Option<&'a FollowView>,
    impact: Option<&'a BrushImpactView>,
    reverse: Option<&'a std::result::Result<ReverseBounds, String>>,
    points_idle: bool,
    points_current: bool,
    points_locked: bool,
    freeze_map_available: bool,
}

// Preserve target/canvas intent if a second click is coalesced with
// a local review action during this same egui pass.
fn subject_follow_keeps_prior_action(
    state: &TemporalUi,
    current: Option<Action>,
    proposed: Action,
) -> bool {
    state.follow.subject.active && current.is_some()
        && matches!(
            proposed,
            Action::AnalyzeFollow | Action::LoadSubjectFollow | Action::ApplyFollow
                | Action::ClearFollow
        )
}

fn show_editor(ui: &mut egui::Ui, state: &mut TemporalUi, view: View<'_>) -> Option<Action> {
    let mut action = None;
    ui.horizontal(|ui| {
        ui.label(
            Rich::new("Temporal Brush")
                .size(22.0)
                .strong()
                .color(design::TEXT),
        );
        ui.label(Rich::new("V1 / CPU").small().strong().color(design::MINT));
    });
    ui.label(
        Rich::new(
            "Меняет время внутри нарисованной области V1. Верхние дорожки и звук не меняются.",
        )
        .color(MUTE),
    );
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.label(Rich::new("Целевой клип").strong());
        let chosen = view.target.map_or_else(
            || "Выберите клип V1".to_owned(),
            |t| format!("V1 / {} · {}", t.ordinal, short_name(&t.name)),
        );
        egui::ComboBox::from_id_salt("temporal.target")
            .selected_text(chosen)
            .width(ui.available_width().min(380.0))
            .show_ui(ui, |ui| {
                for target in view.targets {
                    let suffix = if target.eligible {
                        ""
                    } else {
                        " · скорость не 1×"
                    };
                    let label = format!(
                        "{} · {}{}",
                        target.ordinal,
                        short_name(&target.name),
                        suffix
                    );
                    if ui
                        .selectable_label(state.clip_id == Some(target.id), label)
                        .on_hover_text(&target.name)
                        .clicked()
                    {
                        action = Some(Action::Pick(target.id));
                    }
                }
            });
    });
    let previous = state.section;
    ui.horizontal_wrapped(|ui| {
        ui.selectable_value(&mut state.section, Section::Brush, "Мазок");
        if state.exact_brush_selected() {
            ui.add_enabled(false, egui::Button::new("Следование маски XY"))
                .on_disabled_hover_text("Следование маски XY недоступно для покадровой кисти.");
            ui.add_enabled(false, egui::Button::new("Огибающая Impact"))
                .on_disabled_hover_text("Огибающая Impact недоступна для покадровой кисти.");
        } else {
            ui.selectable_value(&mut state.section, Section::Follow, "Следование маски XY");
            ui.selectable_value(&mut state.section, Section::Impact, "Огибающая Impact");
        }
    });
    if state.section != previous {
        state.freeze_map.hide();
        state.points.draw_mode();
        if previous == Section::Brush {
            state.reverse.invalidate();
            if state.exact_brush_selected() {
                state.status = None;
            }
        }
        if previous == Section::Impact {
            state.impact.discard();
        }
        if previous == Section::Follow {
            if state.follow.subject.active {
                state.follow.discard();
            } else {
                state.follow.cancel();
            }
        }
    }
    ui.separator();
    egui::ScrollArea::vertical()
        .id_salt(match state.section {
            Section::Brush => "temporal.body",
            Section::Follow => "temporal.follow.body",
            Section::Impact => "temporal.impact.body",
        })
        .max_height(view.max_body)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            if let Some(target) = view.target {
                if !target.eligible {
                    ui.label(Rich::new("Доступно только для обычного клипа V1 вперёд на 1×. Кривые скорости, реверс и стоп-кадр не поддерживаются.").color(MUTE));
                }
                let width = ui.available_width();
                if width >= 654.0 {
                    ui.horizontal(|ui| {
                        let left = (width - 264.0).max(368.0);
                        ui.vertical(|ui| {
                            ui.set_width(left);
                            if let Some(a) = canvas_panel(ui, state, &view, target) {
                                action = Some(a);
                            }
                        });
                        ui.vertical(|ui| {
                            ui.set_width(width - left - 12.0);
                            if let Some(a) = temporal_properties(ui, state, &view, target) {
                                if !subject_follow_keeps_prior_action(state, action, a) {
                                    action = Some(a);
                                }
                            }
                        });
                    });
                } else {
                    if let Some(a) = canvas_panel(ui, state, &view, target) {
                        action = Some(a);
                    }
                    ui.separator();
                    if let Some(a) = temporal_properties(ui, state, &view, target) {
                        if !subject_follow_keeps_prior_action(state, action, a) {
                            action = Some(a);
                        }
                    }
                }
                ui.add_space(4.0);
                if let Some(a) = stroke_list(ui, state, view.strokes, target) {
                    action = Some(a);
                }
                if let Some(a) = freeze_map::panel(ui, state, &view, target, action.is_some()) {
                    if action.is_none() {
                        action = Some(a);
                    }
                }
            } else {
                ui.label(Rich::new("Выберите обычный клип V1 на скорости 1×. Кисть не применяется к V2+, титрам или звуку.").color(MUTE));
            }
        });
    if matches!(
        action,
        Some(
            Action::Pick(_)
                | Action::New
                | Action::Select(_)
                | Action::Remove
                | Action::Close
                | Action::CancelReverse
        )
    ) && state.exact_brush_selected()
    {
        state.reverse.invalidate();
        state.status = None;
    }
    if state.section == Section::Brush && action.is_none() {
        if let Some(proof) = state.reverse.checked.as_ref() {
            if let Some((_, fps, start_frame, end_frame)) = exact_window(proof.stamp.stroke.mode) {
                let mut summary =
                    format!("Проверено: Source [{start_frame}, {end_frame}) · {fps} кадр/с");
                if let TemporalMode::FrameEcho {
                    delay_frames,
                    mix_permille,
                    mix_end_permille,
                    ..
                } = proof.stamp.stroke.mode
                {
                    use std::fmt::Write;
                    if let Some(last_mix) = mix_end_permille {
                        let last = end_frame - 1;
                        let _ = write!(
                            summary,
                            " · задержка {delay_frames} кадр. · линейная примесь: #{start_frame} {mix_permille}‰, #{last} {last_mix}‰"
                        );
                    } else {
                        let _ = write!(
                            summary,
                            " · задержка {delay_frames} кадр. · примесь {mix_permille}‰"
                        );
                    }
                }
                ui.label(Rich::new(summary).small().monospace().color(design::MINT));
            }
        }
    }
    let status = match state.section {
        Section::Brush => state.status.as_ref(),
        Section::Follow => state.follow.status.as_ref(),
        Section::Impact => state.impact.status.as_ref(),
    };
    if let Some((message, error)) = status {
        ui.add_space(4.0);
        ui.label(Rich::new(message).small().color(if *error {
            C::LIGHT_RED
        } else {
            design::MINT
        }));
    }
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if ui.button("Закрыть").clicked() {
            action = Some(Action::Close);
        }
        ui.label(
            Rich::new("Черновик не записывается без применения. После закрытия доступна отмена.")
                .small()
                .color(MUTE),
        );
    });
    action
}

fn short_name(name: &str) -> String {
    if name.chars().count() > 36 {
        let mut leading = name.chars().take(33).collect::<String>();
        leading.push_str("...");
        leading
    } else {
        name.to_owned()
    }
}

fn canvas_panel(
    ui: &mut egui::Ui,
    state: &mut TemporalUi,
    view: &View<'_>,
    target: &Target,
) -> Option<Action> {
    let mut action = None;
    if state.section == Section::Impact {
        if let Some(BrushReview {
            result: BrushReviewResult::Pair(pair),
            ..
        }) = &state.impact.review
        {
            brush_impact_pair(ui, pair);
            return None;
        }
    }
    let at_reference = view
        .guide_reference
        .is_none_or(|source| target.source_at(view.playhead) == Some(source));
    let drawable =
        target.eligible && state.draft.is_some() && state.section == Section::Brush && at_reference;
    let points_ready = drawable && view.points_idle && view.texture.is_some();
    let saved_points = state
        .draft
        .as_ref()
        .is_some_and(|draft| draft.original.is_some() && !draft.stroke.points.is_empty());
    ui.horizontal_wrapped(|ui| {
        ui.label(Rich::new("Кадр программы").strong());
        ui.checkbox(&mut state.show_guide, "Направляющая");
        if state.section == Section::Brush && saved_points {
            if ui
                .selectable_label(!state.points.active, "Рисование")
                .clicked()
            {
                state.points.draw_mode();
            }
            if ui
                .add_enabled(
                    points_ready,
                    egui::Button::new("Точки").selected(state.points.active),
                )
                .on_disabled_hover_text(if view.points_locked {
                    "Точки недоступны при EDIT LOCK V1."
                } else {
                    "Дождитесь готового кадра программы на опоре; остановите другую операцию."
                })
                .clicked()
                && !state.points.active
            {
                action = Some(Action::BeginPoints);
            }
        }
    });
    let width = ui.available_width();
    let height = (width / view.aspect).clamp(132.0, (view.max_body * 0.60).clamp(145.0, 335.0));
    let (outer, _) = ui.allocate_exact_size(egui::vec2(width, height), Sense::hover());
    let canvas = fit_canvas(outer, view.aspect);
    let outer_p = ui.painter_at(outer);
    outer_p.rect_filled(outer, 3.0, design::MONITOR);
    let painter = ui.painter_at(canvas);
    if let Some(texture) = view.texture {
        painter.image(
            texture.id(),
            canvas,
            Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            C::WHITE,
        );
    } else {
        painter.rect_filled(canvas, 0.0, design::SURFACE);
        for i in 1..8 {
            let at = i as f32 / 8.0;
            let col = Stroke::new(1.0_f32, design::LINE.gamma_multiply(0.55));
            let x = egui::lerp(canvas.x_range(), at);
            let y = egui::lerp(canvas.y_range(), at);
            painter.line_segment(
                [egui::pos2(x, canvas.top()), egui::pos2(x, canvas.bottom())],
                col,
            );
            painter.line_segment(
                [egui::pos2(canvas.left(), y), egui::pos2(canvas.right(), y)],
                col,
            );
        }
    }
    let point_canvas = state.points.active
        && points_ready
        && view.points_current
        && !state.points.stale_file
        && canvas.intersects(ui.clip_rect());
    let fields_dirty = state.points.coords.as_ref().is_some_and(PointCoords::dirty);
    let hover = if point_canvas && !fields_dirty {
        let response = ui.interact(
            canvas,
            ui.id().with("temporal.points.canvas"),
            Sense::click_and_drag(),
        );
        take_point_pointer(ui, &response, canvas, state);
        response.hover_pos()
    } else if drawable && !state.points.active {
        let response = ui
            .interact(
                canvas,
                ui.id().with("temporal.paint"),
                Sense::click_and_drag(),
            )
            .on_hover_cursor(egui::CursorIcon::Crosshair);
        if state.freeze_map.engaged()
            && (response.is_pointer_button_down_on()
                || response.drag_started()
                || response.drag_stopped()
                || response.clicked())
        {
            state.freeze_map.authoring_gesture();
        }
        take_pointer(ui, &response, canvas, state);
        response.hover_pos()
    } else {
        state.dragging = false;
        state.points.gesture = None;
        None
    };
    if let Some(draft) = &state.draft {
        if (state.show_guide || state.dragging || point_canvas) && at_reference {
            if point_canvas {
                paint_points(
                    ui,
                    &painter,
                    canvas,
                    &draft.stroke,
                    &state.points,
                    state.show_guide,
                    hover,
                );
            } else {
                paint_guide(&painter, canvas, &draft.stroke, hover);
            }
        }
    }
    outer_p.rect_stroke(
        canvas,
        0.0,
        Stroke::new(1.0_f32, design::LINE),
        egui::StrokeKind::Inside,
    );
    let point_count = state.draft.as_ref().map_or(0, |d| d.stroke.points.len());
    ui.horizontal_wrapped(|ui| {
        let clock = target.source_at(view.playhead).map(|t| target.local(t));
        let status = match (view.texture.is_some(), clock) {
            (true, Some(t)) => format!("Кадр {t} мс от обрезки"),
            (true, None) => "Кадр программы".to_owned(),
            (false, _) => "Сетка: кадр программы пока недоступен".to_owned(),
        };
        ui.label(Rich::new(status).small().color(MUTE));
        ui.label(
            Rich::new(format!("{point_count}/{MAX_TEMPORAL_POINTS} точек"))
                .small()
                .monospace()
                .color(design::MINT),
        );
    });
    if state.points.active && state.section == Section::Brush {
        ui.label(
            Rich::new(
                "Точки — направляющая, не черновой кадр. Перетащите номер; пустое место не рисует.",
            )
            .small()
            .color(MUTE),
        );
        let edit_ready = points_ready
            && view.points_current
            && !state.points.stale_file
            && state.points.gesture.is_none();
        if !view.points_current {
            ui.label(
                Rich::new("Мазок устарел. Выберите сохранённый мазок заново.")
                    .small()
                    .color(C::LIGHT_RED),
            );
        } else if !points_ready {
            ui.label(
                Rich::new(if view.points_locked {
                    "EDIT LOCK V1: точки недоступны."
                } else {
                    "Точки недоступны: нет готового кадра на опоре либо идёт другая операция."
                })
                .small()
                .color(MUTE),
            );
        }
        ui.add_enabled_ui(edit_ready, |ui| point_field_panel(ui, state));
        if let Some(note) = state.points.note {
            ui.label(Rich::new(note).small().color(C::LIGHT_RED));
        }
    } else if drawable {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                Rich::new("Клик ставит точку, перетаскивание рисует контур.")
                    .small()
                    .color(MUTE),
            );
            if let Some(draft) = &mut state.draft {
                if ui
                    .add_enabled(
                        !draft.stroke.points.is_empty(),
                        egui::Button::new("Очистить контур"),
                    )
                    .clicked()
                {
                    draft.stroke.points.clear();
                    state.dragging = false;
                }
            }
        });
    }
    if let Some(reference) = view.guide_reference {
        if !at_reference {
            ui.label(Rich::new("Направляющая скрыта вне опорного кадра. Кадр программы не является черновиком.").small().color(MUTE));
        } else {
            ui.label(
                Rich::new("Контур на опоре — направляющая редактора, а не черновой рендер.")
                    .small()
                    .color(MUTE),
            );
        }
        if let Some(t) = target.timeline_at(reference) {
            if ui.button("К опорному кадру").clicked() {
                action = Some(Action::Seek(t));
            }
        }
    }
    if let Some(draft) = &state.draft {
        let t = target
            .eligible
            .then(|| target.midpoint(&draft.stroke))
            .flatten();
        if ui
            .add_enabled(t.is_some(), egui::Button::new("К середине мазка"))
            .on_hover_text("Перейти к середине интервала на таймлайне. Показывается только кадр программы, не черновой эффект.")
            .clicked()
        {
            action = t.map(Action::Seek);
        }
    }
    action
}

fn picked_vertex(
    canvas: Rect,
    points: &[BrushPoint],
    pos: egui::Pos2,
    selected: Option<usize>,
) -> Option<usize> {
    points
        .iter()
        .enumerate()
        .filter_map(|(i, point)| {
            let dist = displayed(canvas, point).distance_sq(pos);
            (dist <= POINT_PICK_RADIUS * POINT_PICK_RADIUS).then_some((i, dist))
        })
        .min_by(|(left, a), (right, b)| {
            a.total_cmp(b)
                .then_with(|| (Some(*left) != selected).cmp(&(Some(*right) != selected)))
                .then_with(|| left.cmp(right))
        })
        .map(|(i, _)| i)
}

fn take_point_pointer(
    ui: &egui::Ui,
    response: &egui::Response,
    canvas: Rect,
    state: &mut TemporalUi,
) {
    let primary = egui::PointerButton::Primary;
    let (start, end, down, cancelled) = ui.input(|input| {
        let mut edges = input.events.iter().filter_map(|event| match event {
            egui::Event::PointerButton {
                pos,
                button,
                pressed,
                ..
            } if *button == primary => Some((*pressed, *pos)),
            _ => None,
        });
        let (start, end, ambiguous) = match (edges.next(), edges.next()) {
            (None, None) => (None, None, false),
            (Some((true, pos)), None) => (Some(pos), None, false),
            (Some((false, pos)), None) => (None, Some(pos), false),
            (Some((true, start)), Some((false, end))) if edges.next().is_none() => {
                (Some(start), Some(end), state.points.gesture.is_some())
            }
            _ => (None, None, true),
        };
        (
            start,
            end,
            input.pointer.button_down(primary),
            ambiguous
                || !input.focused
                || input.key_pressed(egui::Key::Escape)
                || input
                    .events
                    .iter()
                    .any(|e| matches!(e, egui::Event::PointerGone)),
        )
    });
    if cancelled || state.points.gesture.is_some_and(|g| g.canvas != canvas) {
        state.points.gesture = None;
        return;
    }
    // Never use latest_pos or an aggregate `button_pressed` to pair button
    // edges: one X11 frame can contain edges from two different gestures.
    if state.points.gesture.is_none()
        && (response.is_pointer_button_down_on()
            || response.clicked_by(primary)
            || response.drag_stopped_by(primary))
    {
        let Some(points) = state.draft.as_ref().map(|d| d.stroke.points.as_slice()) else {
            return;
        };
        if let Some((pos, slot)) = start
            .filter(|pos| canvas.intersect(ui.clip_rect()).contains(*pos))
            .and_then(|pos| {
                picked_vertex(canvas, points, pos, state.points.selected).map(|i| (pos, i))
            })
        {
            let vertex = points[slot];
            if state.points.selected != Some(slot) {
                state.points.select(slot, vertex);
            }
            state.points.gesture = Some(PointGesture {
                slot,
                vertex,
                origin: pos,
                canvas,
            });
        }
    }
    if let Some(at) = end {
        if let Some(gesture) = state.points.gesture.take() {
            if let Some(point) = gesture.value(at) {
                state.edit_point(gesture.slot, PointEdit::Move(point));
            }
        }
    } else if !down {
        state.points.gesture = None;
    }
}

fn paint_points(
    ui: &egui::Ui,
    painter: &egui::Painter,
    canvas: Rect,
    stroke: &TemporalStroke,
    points: &PointsUi,
    show_guide: bool,
    hover: Option<egui::Pos2>,
) {
    let ghost = points.gesture.and_then(|gesture| {
        let at = ui.input(|input| input.pointer.latest_pos())?;
        let value = gesture.value(at)?;
        let mut temporary = stroke.clone();
        points_math::move_point(&mut temporary.points, gesture.slot, value).then_some(temporary)
    });
    let displayed_stroke = ghost.as_ref().unwrap_or(stroke);
    if show_guide {
        paint_guide(painter, canvas, displayed_stroke, None);
    }
    let hot =
        hover.and_then(|pos| picked_vertex(canvas, &displayed_stroke.points, pos, points.selected));
    // Draw the selected handle on top, including overlapping exact vertices.
    let order = (0..displayed_stroke.points.len())
        .filter(|i| Some(*i) != points.selected)
        .chain(
            points
                .selected
                .filter(|i| *i < displayed_stroke.points.len()),
        );
    for i in order {
        let vertex = &displayed_stroke.points[i];
        let pos = displayed(canvas, vertex);
        let selected = points.selected == Some(i);
        let accent = if selected {
            design::MINT
        } else if hot == Some(i) {
            C::WHITE
        } else {
            design::LINE
        };
        painter.circle_filled(pos, 5.0, design::MONITOR);
        painter.circle_stroke(
            pos,
            if selected { 6.0 } else { 5.0 },
            Stroke::new(if selected { 2.0_f32 } else { 1.2_f32 }, accent),
        );
        let y_inset = 7.0_f32.min(canvas.height() / 2.0);
        let label_pos = egui::pos2(
            (pos.x + 8.0)
                .min(canvas.right() - 13.0)
                .max(canvas.left() + 2.0),
            (pos.y - 7.0)
                .max(canvas.top() + y_inset)
                .min(canvas.bottom() - y_inset),
        );
        let label = painter.layout_no_wrap(
            (i + 1).to_string(),
            egui::FontId::monospace(11.0),
            if selected { design::MINT } else { C::WHITE },
        );
        let at = label_pos - egui::vec2(0.0, label.size().y / 2.0);
        painter.rect_filled(
            Rect::from_min_size(at, label.size()).expand(1.0),
            2.0,
            design::MONITOR,
        );
        painter.galley(at, label, C::WHITE);
    }
}

fn point_field_panel(ui: &mut egui::Ui, state: &mut TemporalUi) {
    let Some(points) = state.draft.as_ref().map(|d| d.stroke.points.as_slice()) else {
        return;
    };
    let Some(slot) = state.points.selected.filter(|i| *i < points.len()) else {
        return;
    };
    let before = points[slot];
    let len = points.len();
    let mut slot_next = slot;
    ui.horizontal_wrapped(|ui| {
        ui.label("Точка");
        egui::ComboBox::from_id_salt("temporal.points.index")
            .selected_text(format!("№{} из {len}", slot + 1))
            .width(90.0)
            .show_ui(ui, |ui| {
                for (i, point) in points.iter().enumerate() {
                    ui.selectable_value(
                        &mut slot_next,
                        i,
                        format!("№{} · X {:.3} · Y {:.3}", i + 1, point.x, point.y),
                    );
                }
            });
        if slot != slot_next {
            state.points.select(slot_next, points[slot_next]);
        }
    });
    if slot_next != slot {
        return;
    }
    let mut op = None;
    ui.horizontal_wrapped(|ui| {
        if let Some(coords) = state.points.coords.as_mut() {
            for (axis, caption) in ["X", "Y"].into_iter().enumerate() {
                let name = ui.label(caption);
                ui.add(
                    egui::TextEdit::singleline(&mut coords.entered[axis])
                        .id_salt(("temporal.points.xy", slot, axis))
                        .desired_width(67.0)
                        .char_limit(20)
                        .font(egui::TextStyle::Monospace),
                )
                .labelled_by(name.id)
                .on_hover_text("Нормализованная координата от 0 до 1.");
            }
            let parsed = coords.value(before);
            if ui
                .add_enabled(
                    coords.dirty() && parsed.is_some(),
                    egui::Button::new("Записать координаты"),
                )
                .clicked()
            {
                op = parsed.map(PointEdit::Move);
            }
            if coords.dirty() && ui.button("Сбросить ввод").clicked() {
                coords.entered = coords.original.clone();
            }
            if coords.dirty() && parsed.is_none() {
                ui.label(Rich::new("Введите X и Y от 0 до 1.").color(C::LIGHT_RED));
            }
        }
    });
    let typed = state.points.coords.as_ref().is_some_and(PointCoords::dirty);
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                !typed && slot + 1 < len && len < MAX_TEMPORAL_POINTS,
                egui::Button::new("Вставить середину после"),
            )
            .clicked()
        {
            op = Some(PointEdit::Insert);
        }
        if ui
            .add_enabled(!typed && len > 1, egui::Button::new("Удалить точку"))
            .clicked()
        {
            op = Some(PointEdit::Remove);
        }
    });
    if let Some(edit) = op {
        state.edit_point(slot, edit);
    }
}

fn fit_canvas(available: Rect, aspect: f32) -> Rect {
    let height = available
        .height()
        .min(available.width() / aspect.max(f32::EPSILON));
    let size = egui::vec2(height * aspect, height);
    Rect::from_center_size(available.center(), size)
}

fn normalized(canvas: Rect, pos: egui::Pos2) -> Option<BrushPoint> {
    if !pos.x.is_finite() || !pos.y.is_finite() || !canvas.is_positive() {
        return None;
    }
    Some(BrushPoint {
        x: ((pos.x - canvas.left()) / canvas.width()).clamp(0.0, 1.0),
        y: ((pos.y - canvas.top()) / canvas.height()).clamp(0.0, 1.0),
    })
}

fn displayed(canvas: Rect, p: &BrushPoint) -> egui::Pos2 {
    egui::pos2(
        egui::lerp(canvas.x_range(), p.x),
        egui::lerp(canvas.y_range(), p.y),
    )
}

fn add_point(
    points: &mut Vec<BrushPoint>,
    point: BrushPoint,
    canvas: Rect,
    spacing: &mut f32,
    endpoint: bool,
) {
    if let Some(last) = points.last() {
        let dist = displayed(canvas, last).distance(displayed(canvas, &point));
        if dist <= f32::EPSILON || (!endpoint && dist < *spacing) {
            return;
        }
    }
    if points.len() >= MAX_TEMPORAL_POINTS {
        // Keep the first point and the previous endpoint, then finish the new
        // tail on release. Revising density preserves the whole gesture.
        let length = points.len();
        let mut n = 0;
        points.retain(|_| {
            let preserve = n % 2 == 0 || n + 1 == length;
            n += 1;
            preserve
        });
        *spacing = (*spacing * 1.45).min(10.0);
    }
    points.push(point);
}

fn take_pointer(ui: &egui::Ui, response: &egui::Response, canvas: Rect, state: &mut TemporalUi) {
    let button = egui::PointerButton::Primary;
    let (pressed, down, origin, latest) = ui.input(|input| {
        let ptr = &input.pointer;
        (
            ptr.button_pressed(button),
            ptr.button_down(button),
            ptr.press_origin(),
            ptr.latest_pos(),
        )
    });
    // With click-and-drag Sense, is_pointer_button_down_on starts before
    // egui's movement threshold. This preserves the user's actual press point.
    let begins = (pressed && response.is_pointer_button_down_on())
        || (response.drag_started_by(button) && !state.dragging)
        || (response.clicked_by(button) && !state.dragging);
    if begins {
        if let Some(point) = origin
            .or_else(|| response.interact_pointer_pos())
            .filter(|pos| canvas.contains(*pos))
            .and_then(|pos| normalized(canvas, pos))
        {
            if let Some(draft) = &mut state.draft {
                draft.stroke.points.clear();
                state.pick_spacing = MIN_PICK_SPACING;
                draft.stroke.points.push(point);
                state.dragging = down;
            }
        }
    }
    if state.dragging {
        let endpoint = !down || response.drag_stopped_by(button);
        if let Some(pos) = latest.or_else(|| response.interact_pointer_pos()) {
            if let Some(point) = normalized(canvas, pos) {
                if let Some(draft) = &mut state.draft {
                    add_point(
                        &mut draft.stroke.points,
                        point,
                        canvas,
                        &mut state.pick_spacing,
                        endpoint,
                    );
                }
            }
        }
        if endpoint {
            state.dragging = false;
        }
    }
}

fn paint_guide(
    painter: &egui::Painter,
    canvas: Rect,
    stroke: &TemporalStroke,
    hover: Option<egui::Pos2>,
) {
    let radius = stroke.radius * canvas.width().min(canvas.height());
    let feather_start = radius * (1.0 - stroke.feather);
    let points: Vec<_> = stroke.points.iter().map(|p| displayed(canvas, p)).collect();
    let tint = C::from_rgba_unmultiplied(54, 214, 176, (18.0 + stroke.strength * 39.0) as u8);
    let core = C::from_rgba_unmultiplied(54, 214, 176, 38);
    if points.len() > 1 {
        painter.add(egui::Shape::line(
            points.clone(),
            Stroke::new(radius * 2.0, tint),
        ));
        if feather_start > 0.5 {
            painter.add(egui::Shape::line(
                points.clone(),
                Stroke::new(feather_start * 2.0, core),
            ));
        }
        painter.add(egui::Shape::line(
            points.clone(),
            Stroke::new(1.3_f32, design::MINT),
        ));
    }
    if let Some(first) = points.first() {
        for p in std::iter::once(first).chain(points.last().filter(|p| *p != first)) {
            painter.circle_filled(*p, radius, tint);
            painter.circle_stroke(
                *p,
                radius,
                Stroke::new(1.0_f32, design::MINT.gamma_multiply(0.65)),
            );
            if feather_start > 0.5 {
                painter.circle_filled(*p, feather_start, core);
            }
            painter.circle_filled(*p, 2.7, design::MINT);
        }
    }
    if let Some(cursor) = hover {
        painter.circle_stroke(cursor, radius, Stroke::new(1.1_f32, design::MINT));
        if feather_start > 0.5 && (radius - feather_start) > 2.0 {
            painter.circle_stroke(
                cursor,
                feather_start,
                Stroke::new(1.0_f32, design::MINT.gamma_multiply(0.60)),
            );
        }
        painter.circle_filled(cursor, 1.7, C::WHITE);
    }
}

fn default_follow_reference(
    target: &Target,
    stroke: &TemporalStroke,
    playhead: u64,
) -> Option<u64> {
    let (start, end) = target.visible(stroke)?;
    Some(
        target
            .source_at(playhead)
            .filter(|t| (start..end).contains(t))
            .unwrap_or(start),
    )
}

fn pulse_extent(pulse: ImpactPulse) -> (u64, u64) {
    (
        pulse
            .peak_sample
            .saturating_sub(u64::from(pulse.attack_samples)),
        pulse
            .peak_sample
            .saturating_add(u64::from(pulse.hold_samples))
            .saturating_add(u64::from(pulse.decay_samples)),
    )
}

fn brush_impact_panel(
    ui: &mut egui::Ui,
    state: &mut TemporalUi,
    view: &View<'_>,
) -> Option<Action> {
    let available = view.impact?;
    let mut action = None;
    let effect_busy = state.follow_busy();
    let busy = state.impact.job.is_some();
    let impact = &mut state.impact;
    ui.label(Rich::new("Огибающая Impact").strong().color(design::MINT));
    ui.weak("Меняет только силу мазка по огибающей 48 кГц. Вспышка, приглушение и Cb/Cr не управляют кистью.");
    if let Some(binding) = available.installed {
        ui.weak(format!(
            "Сохранено: маркер #{} · {} ‰",
            binding.pulse_id, binding.amount_permille
        ));
    } else {
        ui.weak("Без связи · обычная сила мазка");
    }
    if let Some(issue) = &available.issue {
        ui.label(Rich::new(issue).small().color(C::LIGHT_RED));
    } else if !available.can_link {
        ui.weak("Для новой связи нужен обычный клип V1 на 1×. Уже сохранённая связь может не действовать.");
    }

    let label = |pulse: &ImpactPulse| format!("#{} · пик {} сэмпл.", pulse.id, pulse.peak_sample);
    let mut chosen = impact.proposed.map(|binding| binding.pulse_id);
    let selected_text = available
        .pulses
        .iter()
        .find(|pulse| Some(pulse.id) == chosen)
        .map_or_else(
            || {
                if chosen.is_none() {
                    "Выберите маркер".to_owned()
                } else {
                    "Маркер больше не доступен".to_owned()
                }
            },
            label,
        );
    let enabled = available.issue.is_none() && !effect_busy;
    let old = impact.proposed;
    ui.add_enabled_ui(enabled && available.can_link, |ui| {
        ui.label(Rich::new("Маркер Impact").small());
        egui::ComboBox::from_id_salt("temporal.impact-pulse")
            .selected_text(selected_text)
            .width(205.0)
            .show_ui(ui, |ui| {
                if available.pulses.is_empty() {
                    ui.weak("Нет сохранённых маркеров");
                }
                for pulse in &available.pulses {
                    ui.selectable_value(&mut chosen, Some(pulse.id), label(pulse));
                }
            });
    });
    let draft = chosen.map(|pulse_id| TemporalImpactBinding {
        pulse_id,
        amount_permille: old.map_or(1000, |binding| binding.amount_permille),
    });
    impact.propose(draft);
    if let Some(mut binding) = impact.proposed {
        ui.horizontal_wrapped(|ui| {
            ui.label("Сила связи, ‰");
            if ui
                .add_enabled(
                    enabled && available.can_link,
                    egui::DragValue::new(&mut binding.amount_permille)
                        .range(1..=1000)
                        .speed(1.0),
                )
                .on_hover_text(
                    "1000 ‰ = 100%. Ноль не сохраняется: для обычной кисти отвяжите маркер.",
                )
                .changed()
            {
                impact.propose(Some(binding));
            }
            ui.weak(format!("{:.1}%", f32::from(binding.amount_permille) / 10.0));
        });
        if let Some(pulse) = available
            .pulses
            .iter()
            .find(|pulse| pulse.id == binding.pulse_id)
        {
            let (first, end) = pulse_extent(*pulse);
            ui.weak(format!(
                "Пик: {} сэмпл. ({:.3} мс) · сила маркера {:.0}%",
                pulse.peak_sample,
                pulse.peak_sample as f64 / 48.0,
                pulse.intensity * 100.0
            ));
            ui.weak(format!("Огибающая: [{first}, {end}) сэмпл."));
            if pulse.intensity <= 0.0 || pulse.peak_sample >= available.canvas_end {
                ui.label(
                    Rich::new("Маркер неактивен: связанная кисть имеет нулевую силу.")
                        .small()
                        .color(design::TITLE),
                );
            }
            draw_brush_impact_envelope(ui, *pulse, binding.amount_permille, available.canvas_end);
        }
    } else if available.installed.is_some() {
        ui.label(
            Rich::new("Черновик: убрать связь и вернуть обычную силу мазка.")
                .small()
                .color(design::TITLE),
        );
    } else if available.pulses.is_empty() {
        ui.weak("Сначала сохраните маркер в отдельном окне Kadrs Impact.");
    }

    if impact.proposed.is_some()
        && ui
            .add_enabled(enabled, egui::Button::new("Отвязать маркер"))
            .on_hover_text("Готовит отвязку, но не меняет проект до применения.")
            .clicked()
    {
        impact.propose(None);
    }
    let changed = impact.proposed != available.installed;
    let valid_change = changed && (impact.proposed.is_none() || available.can_link);
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                enabled && valid_change,
                egui::Button::new("Кадр до и после"),
            )
            .on_hover_text("Один реальный кадр на одном времени. Таймлайн не меняется.")
            .clicked()
        {
            action = Some(Action::ReviewImpact);
        }
        if let Some(job) = &impact.job {
            let cancelled = job.cancel.load(Ordering::Acquire);
            ui.spinner();
            ui.weak(if cancelled {
                "Останавливаем…"
            } else {
                match job.work {
                    BrushImpactWork::Compare => "Строим кадр A/B…",
                    BrushImpactWork::CheckApply => "Проверяем исходник…",
                }
            });
            if ui
                .add_enabled(!cancelled, egui::Button::new("Отменить задачу"))
                .clicked()
            {
                action = Some(Action::CancelImpact);
            }
        }
    });
    if let Some(BrushReview {
        result: BrushReviewResult::Unavailable(reason),
        ..
    }) = &impact.review
    {
        ui.label(
            Rich::new(format!("Кадр сравнения недоступен: {reason}"))
                .small()
                .color(design::TITLE),
        );
        ui.add_enabled(
            !busy,
            egui::Checkbox::new(&mut impact.allow_unavailable, "Продолжить без кадра A/B"),
        );
    }
    if matches!(
        impact.review.as_ref().map(|review| &review.result),
        Some(BrushReviewResult::Pair(_))
    ) {
        ui.weak("Один кадр A/B. В отдельном кадре разница может быть незаметна.");
    }
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                enabled && valid_change && impact.approved_source().is_some(),
                egui::Button::new(Rich::new("Применить связь").strong().color(design::MINT))
                    .fill(design::MINT_DARK),
            )
            .on_disabled_hover_text(
                "Сначала получите кадр A/B или явно подтвердите ограничение сравнения.",
            )
            .clicked()
        {
            action = Some(Action::ApplyImpact);
        }
        if (changed || impact.review.is_some() || busy)
            && ui.small_button("Отклонить черновик").clicked()
        {
            action = Some(Action::RejectImpact);
        }
    });
    ui.weak("Связь хранит ID маркера (формат v30). Удаление маркера отвязывает кисть. Одна отменяемая правка; проект сохраняется отдельно.");
    action
}

fn draw_brush_impact_envelope(ui: &mut egui::Ui, pulse: ImpactPulse, amount: u16, canvas_end: u64) {
    let (start, end) = pulse_extent(pulse);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 38.0), Sense::hover());
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 3.0, design::MONITOR);
    let curve = rect.shrink(3.0);
    let magnitude = f64::from(pulse.intensity) * f64::from(amount) / 1000.0;
    let points = (0..=48)
        .map(|i| {
            let part = f64::from(i) / 48.0;
            let sample = start as f64 + (end.saturating_sub(start) as f64) * part;
            let gain = if pulse.peak_sample < canvas_end && sample < canvas_end as f64 {
                (pulse.weight_at_sample(sample) * magnitude).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            egui::pos2(
                curve.left() + curve.width() * part as f32,
                curve.bottom() - curve.height() * gain,
            )
        })
        .collect::<Vec<_>>();
    p.add(egui::Shape::line(
        points,
        Stroke::new(1.6_f32, design::MINT),
    ));
}

fn brush_impact_pair(ui: &mut egui::Ui, pair: &BrushPair) {
    ui.label(
        Rich::new(format!(
            "Сравнение Impact · кадр №{} · {} кадр/с",
            pair.frame, pair.fps
        ))
        .strong(),
    );
    ui.weak("Один кадр программы до и после. Без направляющей, не воспроизведение.");
    let width = ui.available_width();
    let tile = |ui: &mut egui::Ui, title: &str, texture: &egui::TextureHandle, max_width: f32| {
        ui.label(Rich::new(title).small().color(design::TITLE));
        let native = texture.size_vec2();
        let scale = (max_width / native.x).min(220.0 / native.y).min(1.0);
        ui.add(egui::Image::new((texture.id(), native * scale)));
    };
    if width >= 380.0 {
        let each = (width - ui.spacing().item_spacing.x) / 2.0;
        ui.horizontal(|ui| {
            ui.vertical(|ui| tile(ui, "Текущий монтаж", &pair.before, each));
            ui.vertical(|ui| tile(ui, "Черновик связи", &pair.after, each));
        });
    } else {
        tile(ui, "Текущий монтаж", &pair.before, width);
        tile(ui, "Черновик связи", &pair.after, width);
    }
}

fn temporal_properties(
    ui: &mut egui::Ui,
    state: &mut TemporalUi,
    view: &View<'_>,
    target: &Target,
) -> Option<Action> {
    match state.section {
        Section::Brush => control_panel(ui, state, view, target),
        Section::Follow => follow_panel(ui, state, view, target),
        Section::Impact => brush_impact_panel(ui, state, view),
    }
}

fn follow_panel(
    ui: &mut egui::Ui,
    state: &mut TemporalUi,
    view: &View<'_>,
    target: &Target,
) -> Option<Action> {
    let available = view.follow?;
    let mut action = None;
    ui.label(
        Rich::new("Следование маски XY")
            .strong()
            .color(design::MINT),
    );
    let local = state.follow.subject.active;
    if available.subject_available || local {
        ui.horizontal_wrapped(|ui| {
            if ui.selectable_label(!local, "По всему кадру").clicked() && local {
                action = Some(Action::ChooseSubjectFollow(false));
            }
            if ui.add_enabled(
                available.subject_scope.is_some(),
                egui::Button::new("По области").selected(local),
            ).on_disabled_hover_text("Нужен сохранённый обычный Freeze и доступная опора внутри мазка.")
                .clicked() && !local
            {
                action = Some(Action::ChooseSubjectFollow(true));
            }
        });
        if action.is_some() {
            return action;
        }
    }
    if local {
        ui.weak("Измеряется только сдвиг XY выделенной области. Рамка не меняет контур заморозки.");
    } else {
        ui.weak("Общий сдвиг в пределах этого исходника. Не трекинг объекта, не зум и не поворот.");
    }
    if let Some(original) = state
        .draft
        .as_ref()
        .and_then(|draft| draft.original.as_ref())
    {
        ui.horizontal_wrapped(|ui| {
            let mode = match original.mode {
                TemporalMode::Freeze { .. } => "Заморозка",
                TemporalMode::Delay { .. } => "Задержка",
                TemporalMode::ReverseFrames { .. } => "Реверс",
                TemporalMode::HalfSpeedFrames { .. } => "Локально ½",
                TemporalMode::DoubleSpeedFrames { .. } => "Локально 2×",
                TemporalMode::FrameEcho { .. } => "Эхо кадра",
            };
            ui.label(Rich::new(format!("#{} · {mode}", original.id)).strong());
            if available.installed {
                ui.label(
                    Rich::new("Следование сохранено")
                        .small()
                        .color(design::MINT),
                );
            }
        });
    }
    if available.structural_stale {
        ui.label(
            Rich::new(
                "Обрезка, режим или интервал изменились. Сейчас действует неподвижный мазок.",
            )
            .small()
            .color(design::TITLE),
        );
    }
    let follow = &mut state.follow;
    if let (Some((first, end)), Some(mut reference)) =
        (available.reference_bounds, follow.reference_ms)
    {
        ui.weak("Опорный кадр, мс исходника");
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    available.saved,
                    egui::DragValue::new(&mut reference)
                        .range(first..=end - 1)
                        .clamp_existing_to_range(false)
                        .speed(5.0),
                )
                .on_hover_text(
                    "Точное время от начала исходника, не от обрезки. Конец интервала не входит.",
                )
                .changed()
            {
                follow.reference(reference);
            }
            let current_source = target
                .source_at(view.playhead)
                .filter(|point| (first..end).contains(point));
            if ui
                .add_enabled(
                    available.saved && current_source.is_some(),
                    egui::Button::new("Текущий кадр — опора"),
                )
                .clicked()
            {
                if let Some(source) = current_source {
                    follow.reference(source);
                }
            }
        });
    }
    if let Some((start, end)) = available.analysis_window {
        ui.weak(format!("Окно анализа: [{start}, {end}) мс исходника"));
    }
    if let Some(error) = &available.error {
        ui.label(Rich::new(error).small().color(C::LIGHT_RED));
    }
    let idle = follow.job.is_none();
    let busy = !idle;
    let can_analyze = available.saved && available.error.is_none() && idle;
    if local {
        ui.weak("Первый реальный кадр окна анализа. PTS отсчитывается от начала окна, а не от опоры мазка.");
        let load = if follow.subject.has_frame() {
            "Перезагрузить кадр области"
        } else {
            "Загрузить кадр области"
        };
        if ui.add_enabled(
            can_analyze && available.subject_scope.is_some() && follow.subject.can_load(),
            egui::Button::new(load),
        ).clicked() {
            action = Some(Action::LoadSubjectFollow);
        }
        let issue = follow.subject.draw(ui);
        follow.subject_changed();
        if let Some(issue) = issue {
            follow.status(issue, true);
        }
        if !follow.subject.can_measure() {
            ui.weak("От 24×24 px, до половины кадра, с отступом от краёв.");
        }
    }
    ui.horizontal_wrapped(|ui| {
        let local_ready = !local
            || (action.is_none() && available.subject_scope.is_some() && follow.subject.can_measure());
        if ui.add_enabled(
            can_analyze && local_ready,
            egui::Button::new(if local { "Измерить движение области" } else { "Измерить движение" }),
        )
            .on_disabled_hover_text(if local {
                "Сначала загрузите реальный кадр и выделите допустимую фактурную область."
            } else {
                "Нужен сохранённый мазок на подходящем клипе и опора внутри его видимого интервала."
            })
            .clicked()
        {
            action = Some(Action::AnalyzeFollow);
        }
        if let Some(job) = &follow.job {
            let cancelled = job.cancel.load(Ordering::Acquire);
            ui.spinner();
            ui.weak(if cancelled {
                "Останавливаем…"
            } else {
                match job.work {
                    FollowWork::Global => "Анализируем исходник…",
                    FollowWork::Anchor(_) => "Читаем первый кадр окна…",
                    FollowWork::Measure(_) => "Измеряем сдвиг области…",
                }
            });
            if ui.add_enabled(!cancelled, egui::Button::new("Отменить анализ")).clicked() {
                action = Some(Action::CancelFollow);
            }
        }
    });
    let local_reviewed = local && follow.subject.reviewed().is_some();
    if let Some(working) = &mut follow.working {
        ui.separator();
        if local_reviewed {
            ui.label(Rich::new("Просмотр пути XY").strong().color(design::MINT));
            subject_follow::draw_measured_path(ui, working);
        }
        follow_evidence(ui, working);
        ui.add_enabled_ui(
            !busy && available.saved && !available.working_stale && available.error.is_none()
                && (!local || (local_reviewed && available.subject_scope.is_some())),
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Сила следования, %");
                    let mut value = 100.0 * working.strength;
                    if ui
                        .add(
                            egui::DragValue::new(&mut value)
                                .range(0.0..=100.0)
                                .speed(1.0)
                                .fixed_decimals(1),
                        )
                        .changed()
                    {
                        working.strength = value / 100.0;
                    }
                });
            },
        );
        if working.strength <= 0.0 {
            ui.weak("При силе 0% мазок неподвижен.");
        }
        let can_commit = idle
            && available.changed
            && !available.working_stale
            && available.error.is_none()
            && follow.reference_ms == Some(working.reference_ms)
            && (!local || (local_reviewed && action.is_none() && available.subject_scope.is_some()));
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(can_commit, egui::Button::new(Rich::new("Применить следование").strong().color(design::MINT)).fill(design::MINT_DARK))
                .on_disabled_hover_text("Измерьте движение для текущей опоры или измените силу сохранённого следования.")
                .clicked()
            {
                action = Some(Action::ApplyFollow);
            }
            if local_reviewed && ui.button("Отклонить просмотр").clicked() {
                action = Some(Action::RejectSubjectFollow);
            }
        });
    }
    ui.horizontal_wrapped(|ui| {
        if available.installed
            && ui
                .add_enabled(
                    idle && available.can_clear && (!local || (action.is_none() && available.subject_scope.is_some())),
                    egui::Button::new("Убрать следование"),
                )
                .on_hover_text("Удаляет только следование. Мазок, заморозка или задержка остаются.")
                .clicked()
        {
            action = Some(Action::ClearFollow);
        }
        if !local && (available.changed || busy || follow.working.is_none() && available.installed)
            && ui.small_button("Сбросить черновик").clicked()
        {
            action = Some(Action::ReloadFollow);
        }
    });
    ui.weak("Кадр программы показывает только применённый результат. Новый профиль требует формат проекта v29.");
    if available.installed && !available.structural_stale {
        ui.weak("Исходник проверяется при применении и рендере. При несовпадении остаётся обычный неподвижный мазок.");
    }
    if local {
        ui.weak("Сохраняется только измеренный путь XY; рамка и способ анализа не записываются.");
        ui.weak("Файл не блокируется. Зум, поворот и перекрытие не отслеживаются.");
    }
    action
}

fn follow_evidence(ui: &mut egui::Ui, working: &TemporalFollow) {
    let Some(clock) = working.profile.source_clock() else {
        return;
    };
    let last = i128::from(clock.first_pts) + i128::from(clock.ticks.last().copied().unwrap_or(0));
    let samples = working
        .profile
        .samples
        .iter()
        .filter(|sample| sample.quality == MotionQuality::Measured);
    let count = samples.clone().count();
    let minimum = samples.map(|sample| sample.confidence).reduce(f32::min);
    ui.label(Rich::new(format!("PTS {}..{last} · {}/{} с/тик", clock.first_pts, clock.time_base_num, clock.time_base_den)).small().monospace())
        .on_hover_text("Целые PTS реальных кадров в шкале декодера после поиска по исходнику. Отметки не округляются до миллисекунд.");
    if let Some(minimum) = minimum {
        ui.weak(format!(
            "Кадров: {} · измерено: {count} · мин. доверие измерений: {:.0}%",
            clock.ticks.len(),
            minimum * 100.0
        ));
    } else {
        ui.weak(format!(
            "Кадров: {} · надёжных измерений нет",
            clock.ticks.len()
        ));
    }
    ui.weak(format!(
        "Опора: {} мс · область анализа: {}×{} px",
        working.reference_ms, working.fit_width, working.fit_height
    ));
    ui.weak(format!(
        "Обрезка: [{}, {}) мс · анализ [{}, {}) мс",
        working.trim_in_ms,
        working.trim_out_ms,
        working.seek_ms,
        working.seek_ms.saturating_add(working.window_ms)
    ));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BrushModeChoice {
    Freeze,
    Delay,
    Reverse,
    HalfSpeed,
    DoubleSpeed,
    FrameEcho,
}

impl From<TemporalMode> for BrushModeChoice {
    fn from(mode: TemporalMode) -> Self {
        match mode {
            TemporalMode::Freeze { .. } => Self::Freeze,
            TemporalMode::Delay { .. } => Self::Delay,
            TemporalMode::ReverseFrames { .. } => Self::Reverse,
            TemporalMode::HalfSpeedFrames { .. } => Self::HalfSpeed,
            TemporalMode::DoubleSpeedFrames { .. } => Self::DoubleSpeed,
            TemporalMode::FrameEcho { .. } => Self::FrameEcho,
        }
    }
}

fn half_mapping_text(start: u64, end: u64) -> String {
    use std::fmt::Write;
    let to = start.saturating_add(5).min(end);
    let mut text = "Source, кадр : донор — ".to_owned();
    for k in start..to {
        if let Some(donor) = half_speed_donor(start, end, k) {
            if k != start {
                text.push_str(", ");
            }
            let _ = write!(&mut text, "{k}:{donor}");
        }
    }
    if to < end {
        text.push_str("…");
    }
    text
}

fn double_mapping_text(start: u64, end: u64) -> String {
    use std::fmt::Write;
    let to = start.saturating_add(6).min(end);
    let mut text = "Source, кадр : донор — ".to_owned();
    for k in start..to {
        if let Some(donor) = double_speed_donor(start, end, k) {
            if k != start {
                text.push_str(", ");
            }
            let _ = write!(&mut text, "{k}:{donor}");
        }
    }
    if to < end {
        text.push_str("…");
    }
    text
}

fn echo_mapping_text(start: u64, end: u64, trim_in: u64, delay: u8) -> String {
    use std::fmt::Write;
    let mut text = "Пример Source (кадр: донор): ".to_owned();
    for (index, n) in (start..end)
        .take(2)
        .chain(
            end.checked_sub(1)
                .filter(|last| *last >= start.saturating_add(2)),
        )
        .enumerate()
    {
        if index != 0 {
            text.push_str(", ");
        }
        if n == end.saturating_sub(1) && n > start.saturating_add(2) {
            text.push_str("… ");
        }
        if let Some(donor) = frame_echo_donor(start, end, n, trim_in, delay) {
            let _ = write!(&mut text, "{n}: {donor}");
        } else {
            let _ = write!(&mut text, "{n}: без примеси");
        }
    }
    text
}

fn echo_fields(ui: &mut egui::Ui, input: &mut ReverseInput) {
    fn field(ui: &mut egui::Ui, label: &str, id: &str, value: &mut String, hint: &str) {
        ui.label(label);
        ui.add(
            egui::TextEdit::singleline(value)
                .id_salt(id)
                .char_limit(20)
                .desired_width(92.0)
                .font(egui::TextStyle::Monospace),
        )
        .on_hover_text(hint);
        ui.end_row();
    }
    field(
        ui,
        "Задержка, кадры",
        "kadrs79.echo.delay",
        &mut input.delay_frames,
        "1–8 физических кадров назад. Донор берётся из исходного кадра до наложения эха.",
    );
    let (label, hint) = if input.linear_mix {
        (
            "Примесь в начале, ‰",
            "0–1000‰ на включённом кадре Source IN.",
        )
    } else {
        ("Примесь, ‰", "1–1000‰. 500‰ — половина донорного кадра в центре мазка при силе 100%; границы мягче при растушёвке.")
    };
    field(ui, label, "kadrs79.echo.mix", &mut input.mix_permille, hint);
    if input.linear_mix {
        field(
            ui,
            "Примесь в конце, ‰",
            "kadrs.echo.mix-end",
            &mut input.mix_end_permille,
            "0–1000‰ на последнем включённом кадре: Source OUT минус один.",
        );
    }
    ui.checkbox(&mut input.linear_mix, "Линейная примесь")
        .on_hover_text("Примесь меняется от Source IN до Source OUT минус один. Если донора нет, текущий кадр не смешивается, но отсчёт примеси не сдвигается.");
    ui.label("");
    ui.end_row();
}

fn reverse_control_panel(
    ui: &mut egui::Ui,
    reverse: &mut ReverseUi,
    kind: ExactKind,
    stroke: &mut TemporalStroke,
    original: Option<&TemporalStroke>,
    limits: Option<&std::result::Result<ReverseBounds, String>>,
    busy: bool,
    points_block: bool,
    status: &mut Option<(String, bool)>,
) -> Option<Action> {
    let mut action = None;
    match kind {
        ExactKind::Reverse => ui.weak("Идёт назад только изображение внутри контура. Звук и область снаружи не меняются."),
        ExactKind::HalfSpeed => ui.weak("Внутри контура один донор на два кадра подряд; последний может быть одиночным. Без интерполяции; звук и область снаружи не меняются."),
        ExactKind::DoubleSpeed => ui.weak("Внутри контура пропускаются кадры. Дойдя до последнего кадра окна, кисть удерживает его до OUT. На OUT возвращается обычное изображение; длительность и звук не меняются."),
        ExactKind::FrameEcho => ui.weak("Внутри контура смешиваются текущий и более ранний оригинальные кадры. Нет донора в обрезке — остаётся текущий кадр."),
    };
    let result = match (limits, reverse.input.as_mut()) {
        (Some(Ok(span)), Some(input)) => {
            ui.weak(format!(
                "Обрезка Source [{}, {}) · {} кадр/с. От {} до {} кадров.",
                span.first,
                span.end,
                span.fps,
                kind.min_frames(),
                span.fps
            ));
            let (grid, input_id, output_id) = match kind {
                ExactKind::Reverse => (
                    "kadrs60.reverse.exact",
                    "kadrs60.reverse.source-in",
                    "kadrs60.reverse.source-out",
                ),
                ExactKind::HalfSpeed => (
                    "kadrs69.half.exact",
                    "kadrs69.half.source-in",
                    "kadrs69.half.source-out",
                ),
                ExactKind::DoubleSpeed => (
                    "kadrs70.double.exact",
                    "kadrs70.double.source-in",
                    "kadrs70.double.source-out",
                ),
                ExactKind::FrameEcho => (
                    "kadrs79.echo.exact",
                    "kadrs79.echo.source-in",
                    "kadrs79.echo.source-out",
                ),
            };
            egui::Grid::new(grid)
                .num_columns(2)
                .spacing([8.0, 4.0])
                .show(ui, |ui| {
                    ui.label("Source IN");
                    ui.add(
                        egui::TextEdit::singleline(&mut input.start)
                            .id_salt(input_id)
                            .char_limit(20)
                            .desired_width(92.0)
                            .font(egui::TextStyle::Monospace),
                    )
                    .on_hover_text(
                        "Первый включённый физический кадр, с нуля от начала оригинала.",
                    );
                    ui.end_row();
                    ui.label("Source OUT");
                    ui.add(
                        egui::TextEdit::singleline(&mut input.end)
                            .id_salt(output_id)
                            .char_limit(20)
                            .desired_width(92.0)
                            .font(egui::TextStyle::Monospace),
                    )
                    .on_hover_text(
                        "Первый исключённый физический кадр. Номер не округляется и не зажимается.",
                    );
                    ui.end_row();
                    if kind == ExactKind::FrameEcho {
                        echo_fields(ui, input);
                    }
                });
            input
                .exact(kind, *span, stroke)
                .map_err(|error| format!("{error:#}"))
        }
        (Some(Err(reason)), _) => Err(reason.clone()),
        _ => Err(format!(
            "{}: нет точной обрезки или границ Source.",
            kind.label()
        )),
    };
    ui.weak("OUT не входит. Только обычный V1 1× до 12 с, проверенный оригинал SDR BT.709 при 24/60/120.");
    match kind {
        ExactKind::Reverse => ui.weak("Реверс не совмещается со следованием XY и огибающей Impact. Проект с ним сохраняется как v37."),
        ExactKind::HalfSpeed => ui.weak("Полускорость не совмещается со следованием XY и огибающей Impact. Экспорт на исходной частоте; проект v44."),
        ExactKind::DoubleSpeed => ui.weak("Без интерполяции, оптического потока, следования XY и Impact. Экспорт на исходной частоте; проект v45."),
        ExactKind::FrameEcho => {
            let version = if reverse.input.as_ref().is_some_and(|input| input.linear_mix) {
                "v54"
            } else {
                "v52"
            };
            ui.weak("Активное эхо: единый проверенный SDR BT.709 (TV) на всей V1. Неизвестный или смешанный цвет, переходы и другая обработка кадра не допускаются.")
                .on_hover_text(format!("От 1 до 8 обычных клипов V1, у каждого проверяется оригинал. TV — ограниченный диапазон. Без чёрного промежутка в начале и активных видеоналожений или 3D. Сила 0% сохраняет мазок без обработки. Звук не меняется; результат в Program после применения. До 1920×1080, экспорт на исходной частоте, проект {version}."))
        }
    };
    let valid = match result {
        Ok(mapped) => {
            // Only the verified frame fields choose the matching compatibility
            // shadows; a failed parse never silently reuses an earlier input.
            *stroke = mapped;
            match exact_window(stroke.mode) {
                Some((ExactKind::HalfSpeed, _, first, end)) => {
                    ui.label(Rich::new(half_mapping_text(first, end)).small().color(MUTE));
                }
                Some((ExactKind::DoubleSpeed, _, first, end)) => {
                    ui.label(
                        Rich::new(double_mapping_text(first, end))
                            .small()
                            .color(MUTE),
                    );
                }
                Some((ExactKind::FrameEcho, _, first, end)) => {
                    if let (
                        TemporalMode::FrameEcho {
                            delay_frames,
                            mix_permille,
                            mix_end_permille,
                            ..
                        },
                        Some(Ok(span)),
                    ) = (stroke.mode, limits)
                    {
                        ui.label(
                            Rich::new(echo_mapping_text(first, end, span.first, delay_frames))
                                .small()
                                .color(MUTE),
                        );
                        if let Some(last_mix) = mix_end_permille {
                            let last = end - 1;
                            ui.label(
                                Rich::new(format!(
                                    "Линейная примесь: Source #{first} {mix_permille}‰, #{last} {last_mix}‰ (последний кадр)."
                                ))
                                .small()
                                .color(MUTE),
                            );
                        }
                    }
                }
                _ => {}
            }
            true
        }
        Err(reason) => {
            ui.label(Rich::new(reason).small().color(C::LIGHT_RED));
            false
        }
    };
    percent(
        ui,
        "Радиус",
        &mut stroke.radius,
        MIN_TEMPORAL_RADIUS,
        MAX_TEMPORAL_RADIUS,
    );
    percent(ui, "Растушёвка", &mut stroke.feather, 0.0, 1.0);
    percent(ui, "Сила", &mut stroke.strength, 0.0, 1.0);
    if stroke.strength == 0.0 {
        ui.weak("Сила 0%: мазок сохраняется, но изображение не меняется.");
    }
    let edited_now = reverse.observe_exact(stroke);
    if edited_now {
        *status = None;
    }
    let dirty = valid && !stroke.points.is_empty() && original != Some(stroke);
    let input_now = reverse.input.clone();
    let matches = |stamp: &ReverseStamp| {
        dirty
            && stamp.stroke == *stroke
            && stamp.original.as_ref() == original
            && input_now.as_ref() == Some(&stamp.input)
    };
    let stale = reverse
        .checked
        .as_ref()
        .is_some_and(|proof| !matches(&proof.stamp))
        || reverse
            .job
            .as_ref()
            .is_some_and(|job| !job.cancel.load(Ordering::Acquire) && !matches(&job.stamp));
    if stale {
        reverse.invalidate();
        *status = None;
        ui.weak("Параметры изменены, нужна новая проверка.");
    }
    let checked = reverse
        .checked
        .as_ref()
        .filter(|proof| matches(&proof.stamp));
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                dirty && !busy && checked.is_none(),
                egui::Button::new(match kind {
                    ExactKind::Reverse => "Проверить реверс",
                    ExactKind::HalfSpeed => "Проверить полускорость",
                    ExactKind::DoubleSpeed => "Проверить 2×",
                    ExactKind::FrameEcho => "Проверить эхо",
                }),
            )
            .on_disabled_hover_text("Нужны допустимые точные границы и нарисованный контур.")
            .clicked()
        {
            action = Some(Action::VerifyReverse);
        }
        if ui
            .add_enabled(
                checked.is_some() && !busy,
                egui::Button::new(Rich::new("Применить мазок").strong().color(design::MINT))
                    .fill(design::MINT_DARK),
            )
            .on_disabled_hover_text("Сначала проверьте текущий точный диапазон и маску.")
            .clicked()
        {
            action = Some(Action::Apply);
        }
    });
    if let Some(job) = &reverse.job {
        ui.horizontal_wrapped(|ui| {
            ui.spinner();
            let cancelled = job.cancel.load(Ordering::Acquire);
            if ui
                .add_enabled(!cancelled, egui::Button::new("Отменить проверку"))
                .clicked()
            {
                action = Some(Action::CancelReverse);
            }
        });
    }
    if original.is_some()
        && ui
            .add_enabled(!points_block, egui::Button::new("Удалить мазок"))
            .clicked()
    {
        action = Some(Action::Remove);
    }
    action
}

fn control_panel(
    ui: &mut egui::Ui,
    state: &mut TemporalUi,
    view: &View<'_>,
    target: &Target,
) -> Option<Action> {
    let mut action = None;
    let points_block = (state.points.active || state.points.edited || state.points.stale_file)
        && (!view.points_idle
            || !view.points_current
            || state.points.unsettled()
            || state.points.stale_file);
    let busy = state.follow_busy() || points_block;
    let Some(draft) = &mut state.draft else {
        ui.label(Rich::new("Нет выбранного мазка.").color(MUTE));
        return None;
    };
    let original = draft.original.as_ref();
    let stroke = &mut draft.stroke;
    ui.label(
        Rich::new(if original.is_some() {
            "Параметры мазка"
        } else {
            "Новый контур"
        })
        .strong(),
    );
    let old = BrushModeChoice::from(stroke.mode);
    let mut mode = old;
    ui.horizontal_wrapped(|ui| {
        ui.selectable_value(&mut mode, BrushModeChoice::Freeze, "Заморозка");
        ui.selectable_value(&mut mode, BrushModeChoice::Delay, "Задержка");
        let can_reverse = view.reverse.is_some_and(|limits| limits.is_ok());
        let reason = view
            .reverse
            .and_then(|r| r.as_ref().err())
            .map_or("Нет точной обрезки Source.", String::as_str);
        if ui
            .add_enabled(
                can_reverse || old == BrushModeChoice::Reverse,
                egui::Button::new("Реверс").selected(old == BrushModeChoice::Reverse),
            )
            .on_disabled_hover_text(reason)
            .clicked()
        {
            mode = BrushModeChoice::Reverse;
        }
        if ui
            .add_enabled(
                can_reverse || old == BrushModeChoice::HalfSpeed,
                egui::Button::new("Локально ½ · повторы кадров")
                    .selected(old == BrushModeChoice::HalfSpeed),
            )
            .on_disabled_hover_text(reason)
            .clicked()
        {
            mode = BrushModeChoice::HalfSpeed;
        }
        let can_double = view.reverse.is_some_and(|limits| {
            limits
                .as_ref()
                .is_ok_and(|span| span.end - span.first >= ExactKind::DoubleSpeed.min_frames())
        });
        if ui
            .add_enabled(
                can_double || old == BrushModeChoice::DoubleSpeed,
                egui::Button::new("Локально 2× · пропуски кадров")
                    .selected(old == BrushModeChoice::DoubleSpeed),
            )
            .on_disabled_hover_text(if can_reverse {
                "Для 2× в обрезке нужны минимум три точных кадра."
            } else {
                reason
            })
            .clicked()
        {
            mode = BrushModeChoice::DoubleSpeed;
        }
        if ui
            .add_enabled(
                can_reverse || old == BrushModeChoice::FrameEcho,
                egui::Button::new("Эхо кадра").selected(old == BrushModeChoice::FrameEcho),
            )
            .on_hover_text(
                "Смешивает кадр с более ранним оригиналом внутри контура; это не замена кадра.",
            )
            .on_disabled_hover_text(reason)
            .clicked()
        {
            mode = BrushModeChoice::FrameEcho;
        }
    });
    if mode != old {
        if old == BrushModeChoice::FrameEcho {
            state.reverse.echo_input = state.reverse.input.take();
        }
        state.reverse.invalidate();
        state.reverse.displayed = None;
        state.status = None;
        match mode {
            BrushModeChoice::Freeze => {
                stroke.mode = TemporalMode::Freeze {
                    anchor_ms: stroke.start_ms.saturating_sub(250).max(target.trim_in),
                };
                state.reverse.input = None;
            }
            BrushModeChoice::Delay => {
                stroke.mode = TemporalMode::Delay { delay_ms: 250 };
                state.reverse.input = None;
            }
            exact => {
                let kind = match exact {
                    BrushModeChoice::Reverse => ExactKind::Reverse,
                    BrushModeChoice::HalfSpeed => ExactKind::HalfSpeed,
                    BrushModeChoice::DoubleSpeed => ExactKind::DoubleSpeed,
                    BrushModeChoice::FrameEcho => ExactKind::FrameEcho,
                    _ => unreachable!(),
                };
                if let Some(Ok(span)) = view.reverse {
                    let default_input = if kind == ExactKind::FrameEcho {
                        ReverseInput::default_echo(*span)
                    } else {
                        ReverseInput::new(span.first, span.first.saturating_add(kind.min_frames()))
                    };
                    if let Ok(mapped) = default_input.exact(kind, *span, stroke) {
                        *stroke = mapped;
                        state.reverse.input = Some(if kind == ExactKind::FrameEcho {
                            state.reverse.echo_input.take().unwrap_or(default_input)
                        } else {
                            default_input
                        });
                    }
                }
            }
        }
    }
    if let Some((kind, _, _, _)) = exact_window(stroke.mode) {
        return reverse_control_panel(
            ui,
            &mut state.reverse,
            kind,
            stroke,
            original,
            view.reverse,
            busy,
            points_block,
            &mut state.status,
        );
    }
    ui.label(Rich::new(format!("От начала обрезки: 0–{} мс.", target.duration())).small().color(MUTE)).on_hover_text("Конец интервала не включён. Для заморозки поле «Кадр» выбирает опорное время из того же источника.");
    egui::Grid::new("temporal.times")
        .num_columns(2)
        .spacing([8.0, 4.0])
        .show(ui, |ui| {
            time_control(ui, "Начало", &mut stroke.start_ms, target, true);
            time_control(ui, "Конец", &mut stroke.end_ms, target, true);
            match &mut stroke.mode {
                TemporalMode::Freeze { anchor_ms } => {
                    time_control(ui, "Кадр", anchor_ms, target, false);
                }
                TemporalMode::Delay { delay_ms } => {
                    ui.label("Задержка");
                    ui.add(
                        egui::DragValue::new(delay_ms)
                            .range(1..=MAX_TEMPORAL_DELAY_MS)
                            .suffix(" мс")
                            .speed(2.0),
                    );
                    ui.end_row();
                }
                TemporalMode::ReverseFrames { .. }
                | TemporalMode::HalfSpeedFrames { .. }
                | TemporalMode::DoubleSpeedFrames { .. }
                | TemporalMode::FrameEcho { .. } => {}
            }
        });
    match &mut stroke.mode {
        TemporalMode::Freeze { anchor_ms } => {
            if let Some(source) = target.source_at(view.playhead) {
                if ui.button("Взять текущий кадр").clicked() {
                    *anchor_ms = source;
                }
            }
        }
        TemporalMode::Delay { .. } => {
            ui.label(
                Rich::new(
                    "Показывает более ранний кадр. До начала обрезки берётся первый видимый кадр.",
                )
                .small()
                .color(MUTE),
            );
        }
        TemporalMode::ReverseFrames { .. }
        | TemporalMode::HalfSpeedFrames { .. }
        | TemporalMode::DoubleSpeedFrames { .. }
        | TemporalMode::FrameEcho { .. } => {}
    }
    percent(
        ui,
        "Радиус",
        &mut stroke.radius,
        MIN_TEMPORAL_RADIUS,
        MAX_TEMPORAL_RADIUS,
    );
    percent(ui, "Растушёвка", &mut stroke.feather, 0.0, 1.0);
    percent(ui, "Сила", &mut stroke.strength, 0.0, 1.0);

    if stroke.start_ms >= stroke.end_ms {
        ui.label(
            Rich::new("Конец должен быть позже начала.")
                .small()
                .color(C::LIGHT_RED),
        );
    } else if target.visible(stroke).is_none() {
        ui.label(
            Rich::new("Мазок за границей текущей обрезки и не отрисуется.")
                .small()
                .color(MUTE),
        );
    } else if target.visible(stroke) != Some((stroke.start_ms, stroke.end_ms)) {
        ui.label(
            Rich::new("Интервал ограничен видимой частью клипа.")
                .small()
                .color(MUTE),
        );
    }
    if let TemporalMode::Freeze { anchor_ms } = stroke.mode {
        if !(target.trim_in..target.trim_out).contains(&anchor_ms) {
            ui.label(
                Rich::new("Кадр вне обрезки: берётся ближайший видимый край.")
                    .small()
                    .color(MUTE),
            );
        }
    }
    let can_apply = target.eligible
        && !state.freeze_map.busy()
        && !points_block
        && stroke.start_ms < stroke.end_ms
        && !stroke.points.is_empty()
        && original != Some(stroke);
    ui.add_space(4.0);
    let apply = egui::Button::new(Rich::new("Применить мазок").strong().color(design::MINT))
        .fill(design::MINT_DARK)
        .stroke(Stroke::new(1.0_f32, design::MINT.gamma_multiply(0.63)));
    if ui.add_enabled(can_apply, apply).clicked() {
        action = Some(Action::Apply);
    }
    if original.is_some()
        && ui
            .add_enabled(!points_block && !state.freeze_map.busy(), egui::Button::new("Удалить мазок"))
            .clicked()
    {
        action = Some(Action::Remove);
    }
    action
}

fn time_control(ui: &mut egui::Ui, name: &str, value: &mut u64, target: &Target, interval: bool) {
    let latest = if interval {
        target.source_duration
    } else {
        target.source_duration.saturating_sub(1)
    };
    let latest = latest.min(MAX_TEMPORAL_TIME_MS);
    let mut local = target.local(*value);
    ui.label(name);
    if ui
        .add(
            egui::DragValue::new(&mut local)
                .range(target.local(0)..=target.local(latest))
                .clamp_existing_to_range(false)
                .speed(4.0)
                .suffix(" мс"),
        )
        .changed()
    {
        let source = i128::from(target.trim_in) + i128::from(local);
        *value = source.clamp(0, i128::from(latest)) as u64;
    }
    ui.end_row();
}

fn percent(ui: &mut egui::Ui, label: &str, value: &mut f32, min: f32, max: f32) {
    ui.horizontal(|ui| {
        let response = ui.label(Rich::new(label).small());
        if label == "Радиус" {
            response.on_hover_text("Процент от короткой стороны холста.");
        }
        let mut display = *value * 100.0;
        // egui's default Always writes a rounded value even without input.
        // Just opening an existing brush must not dirty its stored draft.
        let slider = egui::Slider::new(&mut display, min * 100.0..=max * 100.0)
            .clamping(egui::SliderClamping::Edits)
            .suffix("%")
            .max_decimals(if min > 0.0 { 1 } else { 0 });
        if ui.add(slider).changed() {
            *value = (display / 100.0).clamp(min, max);
        }
    });
}

fn stroke_list(
    ui: &mut egui::Ui,
    state: &TemporalUi,
    strokes: &[TemporalStroke],
    target: &Target,
) -> Option<Action> {
    let mut action = None;
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        ui.label(
            Rich::new(format!(
                "Мазки в клипе · {}/{}",
                strokes.len(),
                MAX_TEMPORAL_STROKES_PER_CLIP
            ))
            .strong(),
        );
        if ui
            .add_enabled(
                target.eligible && strokes.len() < MAX_TEMPORAL_STROKES_PER_CLIP,
                egui::Button::new("Новый мазок"),
            )
            .clicked()
        {
            action = Some(Action::New);
        }
    });
    if !strokes.is_empty() {
        ui.horizontal_wrapped(|ui| {
            for stroke in strokes {
                let selected = state
                    .draft
                    .as_ref()
                    .and_then(|d| d.original.as_ref())
                    .is_some_and(|old| old.id == stroke.id);
                let mode = match stroke.mode {
                    TemporalMode::Freeze { .. } => "Заморозка",
                    TemporalMode::Delay { .. } => "Задержка",
                    TemporalMode::ReverseFrames { .. } => "Реверс",
                    TemporalMode::HalfSpeedFrames { .. } => "Локально ½",
                    TemporalMode::DoubleSpeedFrames { .. } => "Локально 2×",
                    TemporalMode::FrameEcho { .. } => "Эхо кадра",
                };
                let dormant =
                    if target.eligible && target.visible(stroke).is_some() && stroke.strength > 0.0
                    {
                        ""
                    } else {
                        " · неактивен"
                    };
                let label = match exact_window(stroke.mode) {
                    Some((kind, fps, start_frame, end_frame)) => {
                        let label = kind.label();
                        let mut text = format!(
                            "#{} · {label} · Source [{start_frame}, {end_frame}) · {fps} кадр/с",
                            stroke.id
                        );
                        if let TemporalMode::FrameEcho {
                            mix_permille,
                            mix_end_permille: Some(last_mix),
                            ..
                        } = stroke.mode
                        {
                            use std::fmt::Write;
                            let _ = write!(
                                text,
                                " · линейная примесь: начало {mix_permille}‰, конец {last_mix}‰"
                            );
                        }
                        text.push_str(dormant);
                        text
                    }
                    None => format!(
                        "#{} · {} · {}–{} мс{}",
                        stroke.id,
                        mode,
                        target.local(stroke.start_ms),
                        target.local(stroke.end_ms),
                        dormant
                    ),
                };
                if ui
                    .selectable_label(selected, label)
                    .on_hover_text("Открыть сохранённый мазок для редактирования")
                    .clicked()
                {
                    action = Some(Action::Select(stroke.id));
                }
            }
        });
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> Target {
        Target {
            id: 8,
            ordinal: 1,
            name: "test".into(),
            trim_in: 410,
            trim_out: 735,
            source_duration: 1000,
            timeline_start: 2090,
            eligible: true,
        }
    }

    #[test]
    fn reverse_exact_fields_never_clamp_or_round_source_ordinals() -> Result<()> {
        let stroke = new_draft(&target(), &[], 2170).unwrap().stroke;
        let span = ReverseBounds {
            fps: 120,
            first: 60,
            end: 180,
        };
        let mapped = ReverseInput::new(61, 70).exact(ExactKind::Reverse, span, &stroke)?;
        assert_eq!(
            mapped.mode,
            TemporalMode::ReverseFrames {
                fps: 120,
                start_frame: 61,
                end_frame: 70
            }
        );
        assert_eq!((mapped.start_ms, mapped.end_ms), (508, 584));
        assert!(ReverseInput::new(59, 70)
            .exact(ExactKind::Reverse, span, &stroke)
            .is_err());
        assert!(ReverseInput::new(180, 181)
            .exact(ExactKind::Reverse, span, &stroke)
            .is_err());
        assert!(ReverseInput {
            start: "61.0".into(),
            ..ReverseInput::new(61, 70)
        }
        .exact(ExactKind::Reverse, span, &stroke)
        .is_err());
        assert_eq!(
            ReverseInput::new(178, 180)
                .exact(ExactKind::Reverse, span, &stroke)?
                .mode,
            TemporalMode::ReverseFrames {
                fps: 120,
                start_frame: 178,
                end_frame: 180
            }
        );
        Ok(())
    }

    #[test]
    fn half_exact_fields_keep_mode_and_use_real_integer_donors() -> Result<()> {
        let stroke = new_draft(&target(), &[], 2170).unwrap().stroke;
        let span = ReverseBounds {
            fps: 120,
            first: 60,
            end: 180,
        };
        let odd = ReverseInput::new(119, 124).exact(ExactKind::HalfSpeed, span, &stroke)?;
        assert_eq!(
            exact_window(odd.mode),
            Some((ExactKind::HalfSpeed, 120, 119, 124))
        );
        assert_eq!(
            half_mapping_text(119, 124),
            "Source, кадр : донор — 119:119, 120:119, 121:120, 122:120, 123:121"
        );
        assert!(half_mapping_text(119, 125).ends_with('…'));
        assert!(ReverseInput::new(59, 124)
            .exact(ExactKind::HalfSpeed, span, &stroke)
            .is_err());
        assert!(ReverseInput::new(119, 181)
            .exact(ExactKind::HalfSpeed, span, &stroke)
            .is_err());
        assert!(ReverseInput::new(119, 120)
            .exact(ExactKind::HalfSpeed, span, &stroke)
            .is_err());
        let reverse = ReverseInput::new(119, 124).exact(ExactKind::Reverse, span, &stroke)?;
        assert_ne!(odd.mode, reverse.mode);
        assert_eq!(
            (odd.start_ms, odd.end_ms),
            (reverse.start_ms, reverse.end_ms)
        );
        Ok(())
    }

    #[test]
    fn double_fields_keep_physical_ordinals_and_show_odd_even_edge_hold() -> Result<()> {
        let stroke = new_draft(&target(), &[], 2170).unwrap().stroke;
        let span = ReverseBounds {
            fps: 120,
            first: 60,
            end: 180,
        };
        let odd = ReverseInput::new(119, 124).exact(ExactKind::DoubleSpeed, span, &stroke)?;
        assert_eq!(
            exact_window(odd.mode),
            Some((ExactKind::DoubleSpeed, 120, 119, 124))
        );
        assert_eq!(
            double_mapping_text(119, 124),
            "Source, кадр : донор — 119:119, 120:121, 121:123, 122:123, 123:123"
        );
        assert_eq!(
            double_mapping_text(119, 125),
            "Source, кадр : донор — 119:119, 120:121, 121:123, 122:124, 123:124, 124:124"
        );
        assert!(ReverseInput::new(119, 121)
            .exact(ExactKind::DoubleSpeed, span, &stroke)
            .is_err());
        assert!(ReverseInput::new(177, 180)
            .exact(ExactKind::DoubleSpeed, span, &stroke)
            .is_ok());
        assert!(ReverseInput::new(177, 181)
            .exact(ExactKind::DoubleSpeed, span, &stroke)
            .is_err());
        Ok(())
    }

    #[test]
    fn echo_exact_source_window_retains_fields_and_requires_a_real_donor() -> Result<()> {
        let span = ReverseBounds {
            fps: 120,
            first: 30,
            end: 48,
        };
        let stroke = new_draft(&target(), &[], 2170).unwrap().stroke;
        let mut input = ReverseInput::new(30, 47);
        input.delay_frames = "6".into();
        input.mix_permille = "625".into();
        let authored = input.exact(ExactKind::FrameEcho, span, &stroke)?;
        assert_eq!(
            authored.mode,
            TemporalMode::FrameEcho {
                fps: 120,
                start_frame: 30,
                end_frame: 47,
                delay_frames: 6,
                mix_permille: 625,
                mix_end_permille: None,
            }
        );
        assert_eq!((authored.start_ms, authored.end_ms), (250, 392));
        assert_eq!(ReverseInput::for_mode(authored.mode), Some(input.clone()));
        assert_eq!(
            echo_mapping_text(30, 47, 30, 6),
            "Пример Source (кадр: донор): 30: без примеси, 31: без примеси, … 46: 40"
        );
        assert_eq!(
            echo_mapping_text(36, 38, 30, 6),
            "Пример Source (кадр: донор): 36: 30, 37: 31"
        );
        input.end = "36".into();
        assert!(input
            .exact(ExactKind::FrameEcho, span, &stroke)
            .unwrap_err()
            .to_string()
            .contains("донором"));
        input.end = "37".into();
        assert!(input.exact(ExactKind::FrameEcho, span, &stroke).is_ok());
        input.start = "29".into();
        assert!(input.exact(ExactKind::FrameEcho, span, &stroke).is_err());
        let shortest = ReverseBounds {
            fps: 120,
            first: 30,
            end: 32,
        };
        assert_eq!(
            ReverseInput::default_echo(shortest).echo_values()?,
            (1, 500, None)
        );
        assert!(ReverseInput::default_echo(shortest)
            .exact(ExactKind::FrameEcho, shortest, &stroke)
            .is_ok());
        Ok(())
    }

    #[test]
    fn echo_numeric_fields_do_not_coerce_out_of_range_or_fractional_entries() {
        let mut input = ReverseInput::new(30, 47);
        for delay in ["", "0", "9", "2.0", "1e0", "-1", " 2", "+2"] {
            input.delay_frames = delay.to_string();
            assert!(input.echo_values().is_err(), "{delay}");
        }
        input.delay_frames = "8".into();
        for mix in ["", "0", "1001", "625.0", "500,5", "999999999", "+500"] {
            input.mix_permille = mix.to_string();
            assert!(input.echo_values().is_err(), "{mix}");
        }
        input.mix_permille = "1000".into();
        assert_eq!(input.echo_values().unwrap(), (8, 1000, None));
    }

    #[test]
    fn echo_ramp_fields_are_opt_in_and_reopen_exactly() -> Result<()> {
        let span = ReverseBounds {
            fps: 120,
            first: 30,
            end: 48,
        };
        let stroke = new_draft(&target(), &[], 2170).unwrap().stroke;
        let mut input = ReverseInput::new(30, 47);
        input.delay_frames = "6".into();
        input.mix_permille = "0".into();
        assert!(input.exact(ExactKind::FrameEcho, span, &stroke).is_err());
        input.linear_mix = true;
        for bad in ["", "+1000", "1001", "3.5", " 625", "-3", "0"] {
            input.mix_end_permille = bad.into();
            assert!(input.echo_values().is_err(), "{bad}");
        }
        input.mix_end_permille = "1000".into();
        let ramp = input.exact(ExactKind::FrameEcho, span, &stroke)?;
        assert_eq!(
            ramp.mode,
            TemporalMode::FrameEcho {
                fps: 120,
                start_frame: 30,
                end_frame: 47,
                delay_frames: 6,
                mix_permille: 0,
                mix_end_permille: Some(1000),
            }
        );
        assert_eq!((ramp.start_ms, ramp.end_ms), (250, 392));
        assert_eq!(ReverseInput::for_mode(ramp.mode), Some(input.clone()));
        input.mix_permille = "625".into();
        input.mix_end_permille = "0".into();
        assert_eq!(input.echo_values()?, (6, 625, Some(0)));
        let decreasing = input.exact(ExactKind::FrameEcho, span, &stroke)?;
        assert_eq!(ReverseInput::for_mode(decreasing.mode), Some(input.clone()));
        input.linear_mix = false;
        assert_eq!(input.echo_values()?, (6, 625, None));
        let cleared = input.exact(ExactKind::FrameEcho, span, &stroke)?;
        assert!(matches!(
            cleared.mode,
            TemporalMode::FrameEcho {
                mix_permille: 625,
                mix_end_permille: None,
                ..
            }
        ));
        let fresh = ReverseInput::default_echo(span);
        assert!(!fresh.linear_mix);
        assert_eq!(fresh.echo_values()?, (2, 500, None));
        Ok(())
    }

    #[test]
    fn echo_ramp_raw_endpoint_edit_retires_running_review_even_if_restored() -> Result<()> {
        let span = ReverseBounds {
            fps: 120,
            first: 30,
            end: 48,
        };
        let draft = new_draft(&target(), &[], 2170).unwrap().stroke;
        let mut input = ReverseInput::new(30, 47);
        input.linear_mix = true;
        input.mix_end_permille = "0".into();
        let stroke = input.exact(ExactKind::FrameEcho, span, &draft)?;
        let mut reverse = ReverseUi::default();
        reverse.set_stroke(Some(&stroke));
        assert_eq!(reverse.input.as_ref(), Some(&input));
        let cancel = Arc::new(AtomicBool::new(false));
        let (_tx, rx) = mpsc::channel();
        reverse.job = Some(ReverseJob {
            stamp: ReverseStamp {
                rev: 1,
                project: None,
                selection: None,
                clip: 8,
                media: Media {
                    path: PathBuf::from("fixture.mp4"),
                    duration_ms: 1000,
                    has_audio: false,
                },
                trim: (250, 400),
                input,
                stroke: stroke.clone(),
                original: None,
            },
            cancel: Arc::clone(&cancel),
            rx,
        });
        assert!(!reverse.observe_exact(&stroke));
        reverse.input.as_mut().unwrap().mix_end_permille = "000".into();
        assert!(reverse.observe_exact(&stroke));
        assert!(cancel.load(Ordering::Acquire));
        reverse.input.as_mut().unwrap().mix_end_permille = "0".into();
        assert!(reverse.observe_exact(&stroke));
        assert!(cancel.load(Ordering::Acquire));
        assert!(reverse.checked.is_none());
        Ok(())
    }

    #[test]
    fn echo_panel_requires_review_and_accepts_real_multidigit_input() {
        use egui::{Event, Key, Modifiers, PointerButton};
        let ctx = egui::Context::default();
        let mut stroke = new_draft(&target(), &[], 2170).unwrap().stroke;
        stroke.points.push(BrushPoint { x: 0.4, y: 0.5 });
        let mut reverse = ReverseUi::default();
        reverse.input = Some(ReverseInput::new(30, 47));
        let limits = Ok(ReverseBounds {
            fps: 120,
            first: 30,
            end: 48,
        });
        let mut status = None;
        let mut draw = |events| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(280.0, 620.0),
                )),
                events,
                ..egui::RawInput::default()
            };
            let mut action = None;
            let output = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    action = reverse_control_panel(
                        ui,
                        &mut reverse,
                        ExactKind::FrameEcho,
                        &mut stroke,
                        None,
                        Some(&limits),
                        false,
                        false,
                        &mut status,
                    );
                });
            });
            (action, output)
        };
        fn pos(output: &egui::FullOutput, label: &str) -> egui::Pos2 {
            fn find(shape: &egui::Shape, label: &str) -> Option<egui::Pos2> {
                match shape {
                    egui::Shape::Text(text) if text.galley.text() == label => {
                        Some(text.visual_bounding_rect().center())
                    }
                    egui::Shape::Vec(children) => children.iter().find_map(|s| find(s, label)),
                    _ => None,
                }
            }
            output
                .shapes
                .iter()
                .find_map(|s| find(&s.shape, label))
                .unwrap_or_else(|| panic!("Missing painted widget: {label}"))
        }
        fn mouse(at: egui::Pos2, pressed: bool) -> Vec<Event> {
            vec![
                Event::PointerMoved(at),
                Event::PointerButton {
                    pos: at,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                },
            ]
        }
        let (_, initial) = draw(vec![]);
        let mix = pos(&initial, "500");
        let verify = pos(&initial, "Проверить эхо");
        let apply = pos(&initial, "Применить мазок");
        draw(mouse(apply, true));
        assert!(
            draw(mouse(apply, false)).0.is_none(),
            "Unreviewed Apply must stay disabled"
        );
        draw(mouse(mix, true));
        draw(mouse(mix, false));
        draw(vec![
            Event::Key {
                key: Key::A,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers {
                    ctrl: true,
                    command: true,
                    ..Modifiers::NONE
                },
            },
            Event::Text("625".into()),
        ]);
        let (_, edited) = draw(vec![]);
        let _visible_mix = pos(&edited, "625");
        draw(mouse(verify, true));
        assert!(matches!(
            draw(mouse(verify, false)).0,
            Some(Action::VerifyReverse)
        ));
        let (_, static_fields) = draw(vec![]);
        let linear = pos(&static_fields, "Линейная примесь");
        draw(mouse(linear, true));
        draw(mouse(linear, false));
        let (_, ramp_fields) = draw(vec![]);
        let _start_label = pos(&ramp_fields, "Примесь в начале, ‰");
        let _end_label = pos(&ramp_fields, "Примесь в конце, ‰");
        let end = pos(&ramp_fields, "1000");
        draw(mouse(end, true));
        draw(mouse(end, false));
        draw(vec![
            Event::Key {
                key: Key::A,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers {
                    ctrl: true,
                    command: true,
                    ..Modifiers::NONE
                },
            },
            Event::Text("0".into()),
        ]);
        let (_, ramp_edited) = draw(vec![]);
        let _typed = pos(&ramp_edited, "0");
        let ramp_verify = pos(&ramp_edited, "Проверить эхо");
        let ramp_apply = pos(&ramp_edited, "Применить мазок");
        draw(mouse(ramp_apply, true));
        assert!(
            draw(mouse(ramp_apply, false)).0.is_none(),
            "Selecting a ramp never authorizes Apply"
        );
        draw(mouse(ramp_verify, true));
        assert!(matches!(
            draw(mouse(ramp_verify, false)).0,
            Some(Action::VerifyReverse)
        ));
        let input = reverse.input.as_ref().unwrap();
        assert_eq!(input.echo_values().unwrap(), (2, 625, Some(0)));
        assert!(reverse.checked.is_none());
        assert!(matches!(
            stroke.mode,
            TemporalMode::FrameEcho {
                delay_frames: 2,
                mix_permille: 625,
                mix_end_permille: Some(0),
                ..
            }
        ));
    }

    #[test]
    fn trimmed_ui_clock_maps_to_absolute_source_and_project() {
        let t = target();
        let draft = new_draft(&t, &[], 2170).unwrap();
        assert_eq!((draft.stroke.start_ms, draft.stroke.end_ms), (490, 735));
        assert_eq!(t.local(draft.stroke.start_ms), 80);
        assert_eq!(t.local(100), -310);
        assert_eq!(t.timeline_at(490), Some(2170));
        assert_eq!(t.source_at(2415), None);
        assert_eq!(t.midpoint(&draft.stroke), Some(2292));
    }

    #[test]
    fn follow_reference_is_absolute_and_within_half_open_visible_stroke() {
        let target = target();
        let mut stroke = new_draft(&target, &[], 2170).unwrap().stroke;
        stroke.start_ms = 480;
        stroke.end_ms = 600;
        assert_eq!(default_follow_reference(&target, &stroke, 2170), Some(490));
        assert_eq!(default_follow_reference(&target, &stroke, 2279), Some(599));
        assert_eq!(default_follow_reference(&target, &stroke, 2280), Some(480));
        stroke.start_ms = 760;
        stroke.end_ms = 860;
        assert_eq!(default_follow_reference(&target, &stroke, 2170), None);
    }

    #[test]
    fn opening_brush_percentage_widgets_never_dirties_an_existing_stroke() {
        let ctx = egui::Context::default();
        let mut radius = 0.11231_f32;
        let mut feather = 0.4327_f32;
        let mut strength = 0.8514_f32;
        let authored = [radius.to_bits(), feather.to_bits(), strength.to_bits()];
        for _ in 0..3 {
            let _out = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    percent(
                        ui,
                        "Радиус",
                        &mut radius,
                        MIN_TEMPORAL_RADIUS,
                        MAX_TEMPORAL_RADIUS,
                    );
                    percent(ui, "Растушёвка", &mut feather, 0.0, 1.0);
                    percent(ui, "Сила", &mut strength, 0.0, 1.0);
                });
            });
        }
        assert_eq!(
            [radius.to_bits(), feather.to_bits(), strength.to_bits()],
            authored
        );
    }

    #[test]
    fn impact_envelope_extent_and_amount_remain_exact_in_editor() {
        let pulse = ImpactPulse {
            id: 41,
            peak_sample: 500,
            attack_samples: 1003,
            hold_samples: 42,
            decay_samples: 193,
            intensity: 0.5,
            flash: 0.0,
            duck: 0.0,
        };
        assert_eq!(pulse_extent(pulse), (0, 735));
        let amount = TemporalImpactBinding {
            pulse_id: pulse.id,
            amount_permille: 317,
        };
        let mut state = BrushImpactUi::default();
        state.propose(Some(amount));
        assert_eq!(
            state.proposed.map(|binding| binding.amount_permille),
            Some(317)
        );
        assert!(state.approved_source().is_none());
        state.allow_unavailable = true;
        state.propose(None);
        assert!(!state.allow_unavailable);
        assert!(state.proposed.is_none());
    }

    #[test]
    fn follow_cancellation_never_waits_on_busy_program_gate() {
        let gate = Mutex::new(());
        let held = gate.lock().unwrap();
        let cancel = AtomicBool::new(true);
        assert!(follow_render_gate(&gate, &cancel).is_err());
        drop(held);
        cancel.store(false, Ordering::Release);
        assert!(follow_render_gate(&gate, &cancel).is_ok());
    }

    #[test]
    fn egui_canvas_captures_mouse_press_drag_release_and_point_click() {
        let ctx = egui::Context::default();
        let mut state = TemporalUi {
            draft: new_draft(&target(), &[], 2170),
            ..TemporalUi::default()
        };
        let draw = |state: &mut TemporalUi, events| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(600.0, 400.0),
                )),
                events,
                ..egui::RawInput::default()
            };
            let mut canvas = Rect::NOTHING;
            let _output = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let (allocated, response) =
                        ui.allocate_exact_size(egui::vec2(300.0, 160.0), Sense::click_and_drag());
                    canvas = allocated;
                    take_pointer(ui, &response, canvas, state);
                });
            });
            canvas
        };
        let canvas = draw(&mut state, vec![]);
        let start = canvas.min + egui::vec2(30.0, 32.0);
        let middle = canvas.min + egui::vec2(120.0, 64.0);
        let end = canvas.min + egui::vec2(240.0, 112.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        draw(
            &mut state,
            vec![egui::Event::PointerMoved(start), button(start, true)],
        );
        assert!(state.dragging);
        draw(&mut state, vec![egui::Event::PointerMoved(middle)]);
        draw(
            &mut state,
            vec![egui::Event::PointerMoved(end), button(end, false)],
        );
        assert!(!state.dragging);
        let points = &state.draft.as_ref().unwrap().stroke.points;
        assert_eq!(points.len(), 3);
        assert_eq!(points[0], BrushPoint { x: 0.1, y: 0.2 });
        assert_eq!(points[2], BrushPoint { x: 0.8, y: 0.7 });

        draw(
            &mut state,
            vec![egui::Event::PointerMoved(middle), button(middle, true)],
        );
        draw(&mut state, vec![button(middle, false)]);
        let points = &state.draft.as_ref().unwrap().stroke.points;
        assert_eq!(points, &[BrushPoint { x: 0.4, y: 0.4 }]);
    }

    #[test]
    fn points_escape_or_close_never_yields_coalesced_apply_and_keeps_draw_order() {
        assert!(settle_temporal_modal_action(Some(Action::Apply), true, true, true).is_none());
        assert!(matches!(
            settle_temporal_modal_action(Some(Action::Apply), true, false, true),
            Some(Action::Close)
        ));
        assert!(matches!(
            settle_temporal_modal_action(Some(Action::Apply), true, false, false),
            Some(Action::Apply)
        ));
        assert!(matches!(
            settle_temporal_modal_action(Some(Action::Apply), false, false, true),
            Some(Action::Apply)
        ));
    }

    fn ordinary_points_state(path: PathBuf) -> TemporalUi {
        let mut original = new_draft(&target(), &[], 2170).unwrap().stroke;
        original.points = vec![
            BrushPoint { x: 0.125, y: 0.25 },
            BrushPoint { x: 0.50, y: 0.25 },
            BrushPoint {
                x: 0.8125,
                y: 0.625,
            },
        ];
        let source = PointFileStamp::read(&path).unwrap();
        let mut state = TemporalUi {
            draft: Some(edit_existing(&original)),
            status: Some(("stable older status".into(), false)),
            ..TemporalUi::default()
        };
        state.points.active = true;
        state.points.stamp = Some(PointsStamp {
            rev: 1,
            project: None,
            selection: None,
            clip: 8,
            media: Media {
                path,
                duration_ms: 1000,
                has_audio: false,
            },
            trim: (410, 735),
            saved: original.clone(),
            source,
        });
        state.points.select(0, original.points[0]);
        state
    }

    #[test]
    fn points_real_release_changes_only_selected_vertex_and_preserves_noops() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("point-original.mov");
        std::fs::write(&path, b"regular fixture for editor identity")?;
        let mut state = ordinary_points_state(path);
        let before = state.draft.as_ref().unwrap().stroke.clone();
        let ctx = egui::Context::default();
        let draw = |state: &mut TemporalUi, events| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(600.0, 400.0),
                )),
                focused: true,
                events,
                ..egui::RawInput::default()
            };
            let mut canvas = Rect::NOTHING;
            let _output = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let (allocated, response) =
                        ui.allocate_exact_size(egui::vec2(320.0, 160.0), Sense::click_and_drag());
                    canvas = allocated;
                    take_point_pointer(ui, &response, canvas, state);
                });
            });
            canvas
        };
        let canvas = draw(&mut state, vec![]);
        let point = displayed(canvas, &before.points[1]);
        let empty = canvas.min + egui::vec2(105.0, 137.0);
        let button = |at, pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let press = |at| vec![egui::Event::PointerMoved(at), button(at, true)];
        let up = |at| vec![egui::Event::PointerMoved(at), button(at, false)];
        draw(&mut state, press(empty));
        draw(&mut state, up(empty));
        assert_eq!(state.points.selected, Some(0));
        assert_eq!(state.draft.as_ref().unwrap().stroke, before);
        draw(&mut state, press(point));
        draw(&mut state, up(point));
        assert_eq!(state.points.selected, Some(1));
        assert!(!state.points.edited);
        let finish = point + egui::vec2(40.0, 60.0);
        draw(&mut state, press(point));
        assert!(state.points.unsettled());
        draw(&mut state, vec![egui::Event::PointerMoved(finish)]);
        assert_eq!(
            state.draft.as_ref().unwrap().stroke,
            before,
            "pointer hold is draft-unchanged"
        );
        draw(&mut state, vec![egui::Event::PointerGone]);
        draw(&mut state, up(finish));
        assert_eq!(
            state.draft.as_ref().unwrap().stroke,
            before,
            "gone is cancellation"
        );
        assert_eq!(
            state.status.as_ref().map(|s| s.0.as_str()),
            Some("stable older status")
        );
        draw(&mut state, press(point));
        draw(&mut state, up(finish));
        let mut expected = before;
        expected.points[1] = BrushPoint { x: 0.625, y: 0.625 };
        assert_eq!(state.draft.as_ref().unwrap().stroke, expected);
        assert!(state.status.is_none());
        assert!(state.points.edited && !state.points.unsettled());
        state.points.draw_mode();
        assert!(!state.points.active && state.points.stamp.is_some());
        Ok(())
    }

    #[test]
    fn points_numeric_noop_invalid_and_real_edit_have_distinct_review_semantics() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("point-original.mov");
        std::fs::write(&path, b"regular fixture for point freshness")?;
        let mut state = ordinary_points_state(path.clone());
        let before = state.draft.as_ref().unwrap().stroke.clone();
        let stamp = state.points.stamp.as_ref().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let (_tx, rx) = mpsc::channel();
        state.reverse.job = Some(ReverseJob {
            stamp: ReverseStamp {
                rev: stamp.rev,
                project: None,
                selection: None,
                clip: stamp.clip,
                media: stamp.media.clone(),
                trim: stamp.trim,
                input: ReverseInput::new(15, 16),
                stroke: before.clone(),
                original: Some(before.clone()),
            },
            cancel: Arc::clone(&cancel),
            rx,
        });
        let coords = state.points.coords.as_mut().unwrap();
        coords.entered[0] = "NaN".into();
        assert!(coords.value(before.points[0]).is_none());
        coords.entered[0] = "0,1250".into();
        let same = coords.value(before.points[0]).unwrap();
        state.edit_point(0, PointEdit::Move(same));
        assert!(!cancel.load(Ordering::Acquire) && !state.points.edited);
        state.edit_point(0, PointEdit::Move(BrushPoint { x: 0.125, y: 0.375 }));
        assert!(cancel.load(Ordering::Acquire));
        let edited = state.draft.as_ref().unwrap().stroke.clone();
        std::fs::write(
            &path,
            b"this is a different regular fixture at the same path",
        )?;
        state.edit_point(0, PointEdit::Move(BrushPoint { x: 0.125, y: 0.5 }));
        assert_eq!(state.draft.as_ref().unwrap().stroke, edited);
        assert!(state.points.stale_file);
        state.points.draw_mode();
        assert!(!state.points.active && state.points.stale_file && state.points.stamp.is_some());
        Ok(())
    }

    #[test]
    fn press_path_keeps_endpoints_and_valid_bounds_when_resampled() {
        let rect = Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(850.0, 400.0));
        assert!(normalized(rect, egui::pos2(f32::NAN, 4.0)).is_none());
        let first = normalized(rect, rect.left_top()).unwrap();
        let mut points = vec![first];
        let mut spacing = MIN_PICK_SPACING;
        for i in 1..800 {
            let p = normalized(rect, egui::pos2(10.0 + i as f32, 90.0 + (i % 40) as f32)).unwrap();
            add_point(&mut points, p, rect, &mut spacing, false);
        }
        let last = normalized(rect, egui::pos2(900.0, 430.0)).unwrap();
        add_point(&mut points, last, rect, &mut spacing, true);
        assert!(points.len() <= MAX_TEMPORAL_POINTS);
        assert_eq!((points[0].x, points[0].y), (0.0, 0.0));
        assert_eq!(
            (points.last().unwrap().x, points.last().unwrap().y),
            (1.0, 1.0)
        );
        assert!(points
            .iter()
            .all(|p| (0.0..=1.0).contains(&p.x) && (0.0..=1.0).contains(&p.y)));
    }
}
