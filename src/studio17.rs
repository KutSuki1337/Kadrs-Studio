//! Native authoring of a bounded, typed transition graph for a single V1 seam.
use super::*;
use kadrs::foundation::graph::{
    GraphEase, GraphNode, GraphNodeKind, HoldRect, NodeId, OutgoingHold, OutputPort, PortRef,
    PublishedCurveKey, PublishedField, PublishedParameter, RevealShape, TransitionGraph,
    TransitionPreset, WeightCombineOp, MAX_GRAPH_NODES, MAX_PUBLISHED_CURVE_KEYS,
    MAX_PUBLISHED_LABEL_CHARS, MAX_PUBLISHED_PARAMETERS,
};
use kadrs::impact_preview::{
    render_motion_transition_ab, render_transition_catalog_ab, render_transition_curve_ab,
    render_transition_hold_ab, render_transition_parameter_ab, ImpactAbFrame, TransitionHoldAb,
};
use kadrs::media_source_witness::MediaSourceWitness;
use kadrs::motion_transition::{
    is_twin_mix_curve, review_pair, supports_twin_drift_graph, MotionTransition,
    MotionTransitionSide, SourceStamp,
};
use kadrs::motion_transition_fit::analyze_motion_transition;
use kadrs::timeline::Transition;
use kadrs::transition_catalog::{get as get_catalog, CATALOG, FEATHER_NODE};
use kadrs::transition_catalog_draft::TransitionCatalogDraft;
use std::collections::{BTreeMap, BTreeSet};

#[path = "studio_transition_blocks.rs"]
mod block_ui;
#[path = "studio_transition_wires.rs"]
mod wire_ui;
#[path = "studio_transition_inspect.rs"]
mod inspect_ui;
#[path = "studio_transition_beat.rs"]
mod beat_ui;
use kadrs::transition_graph_wire::WireTarget;
use wire_ui::{CanvasEvent, WireGate, WirePaint, WireUi};

const MODAL: &str = "kadrs.transition-lab.v17";
const NODE_W: f32 = 108.0;
const NODE_H: f32 = 48.0;
const STEP_X: f32 = 145.0;
const STEP_Y: f32 = 62.0;
const MUTE: C = design::MUTED;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Language {
    #[default]
    Ru,
    En,
}
impl Language {
    fn t<'a>(self, ru: &'a str, en: &'a str) -> &'a str {
        match self {
            Self::Ru => ru,
            Self::En => en,
        }
    }
}

#[derive(Default)]
pub(super) struct TransitionLabUi {
    open: bool,
    lang: Language,
    draft: Option<Draft>,
    selected: Pick,
    status: Option<(String, bool)>,
    view: LabView,
    twin: TwinUi,
    quick: QuickUi,
    catalog: TransitionCatalogUi,
    hold: HoldUi,
    wires: WireUi,
    inspect: inspect_ui::InspectUi,
    beat: beat_ui::BeatUi,
}
impl TransitionLabUi {
    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    pub(super) fn motion_preview_busy(&self) -> bool {
        self.twin.job.is_some()
            || self.quick.job.is_some()
            || self.catalog.job.is_some()
            || self.hold.job.is_some()
            || self.wires.busy()
            || self.inspect.busy()
            || self.beat.busy()
    }

    fn set_draft(&mut self, draft: Draft) {
        self.beat.retire();
        self.inspect.discard();
        self.quick.discard();
        self.catalog.discard();
        self.wires.discard();
        self.hold.load(draft.preset.outgoing_hold);
        self.selected = preferred_node(&draft.preset.graph);
        self.draft = Some(draft);
        self.status = None;
    }

    fn status(&mut self, message: impl Into<String>, error: bool) {
        self.status = Some((message.into(), error));
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Pick {
    Node(NodeId),
    #[default]
    Output,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum LabView {
    #[default]
    Graph,
    Quick,
    Beat,
    Twin,
    Catalog,
    Hold,
}

#[derive(Clone, PartialEq, Eq)]
struct TwinStamp {
    rev: u64,
    file: Option<PathBuf>,
    seam: u64,
}
impl TwinStamp {
    fn of(app: &Studio, seam: u64) -> Self {
        Self {
            rev: app.rev,
            file: app.file.clone(),
            seam,
        }
    }
    fn matches(&self, app: &Studio) -> bool {
        self.rev == app.rev
            && self.file == app.file
            && app
                .transition17
                .draft
                .as_ref()
                .is_some_and(|draft| draft.seam == self.seam)
    }
}

#[derive(Clone, PartialEq)]
struct HoldScope {
    stamp: TwinStamp,
    duration_ms: u64,
    candidate: TransitionPreset,
}

struct HoldUi {
    fields: [String; 4],
    generation: u64,
    job: Option<HoldJob>,
    review: Option<HoldReview>,
    status: Option<(String, bool)>,
}

impl Default for HoldUi {
    fn default() -> Self {
        Self {
            fields: hold_fields(None),
            generation: 0,
            job: None,
            review: None,
            status: None,
        }
    }
}

impl Drop for HoldUi {
    fn drop(&mut self) {
        self.invalidate();
    }
}

impl HoldUi {
    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Release);
        }
        self.review = None;
    }

    fn load(&mut self, value: Option<OutgoingHold>) {
        self.invalidate();
        self.fields = hold_fields(value);
        self.status = None;
    }

    fn status(&mut self, text: impl Into<String>, error: bool) {
        self.status = Some((text.into(), error));
    }
}

fn hold_fields(value: Option<OutgoingHold>) -> [String; 4] {
    let rect = value.map_or(
        HoldRect {
            x0: 2500,
            y0: 2500,
            x1: 7500,
            y1: 7500,
        },
        |OutgoingHold::FirstOverlapA { rect }| rect,
    );
    [rect.x0, rect.y0, rect.x1, rect.y1].map(|n| n.to_string())
}

fn hold_rect(fields: &[String; 4]) -> Option<HoldRect> {
    fn number(raw: &str) -> Option<u16> {
        if !(1..=5).contains(&raw.len()) || !raw.bytes().all(|n| n.is_ascii_digit()) {
            return None;
        }
        raw.parse().ok().filter(|n| *n <= 10_000)
    }
    let [x0, y0, x1, y1] = fields.each_ref().map(|value| number(value));
    let rect = HoldRect {
        x0: x0?,
        y0: y0?,
        x1: x1?,
        y1: y1?,
    };
    (rect.x0 < rect.x1 && rect.y0 < rect.y1).then_some(rect)
}

fn same_hold_baseline(a: &TransitionPreset, b: &TransitionPreset) -> bool {
    // v6 is selected by the presence of the mask itself; compare all
    // unchanged graph/preset fields instead of requiring the same envelope version.
    a.name == b.name
        && a.graph == b.graph
        && a.published == b.published
        && a.animation == b.animation
}

struct HoldJob {
    scope: HoldScope,
    generation: u64,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<TransitionHoldAb>>,
}

struct HoldReview {
    scope: HoldScope,
    generation: u64,
    proof: TransitionHoldAb,
    picture: CatalogFrame,
}

struct HoldGate {
    issue: Option<&'static str>,
    installed: Option<OutgoingHold>,
    ids: Option<[u64; 2]>,
    canvas: [u32; 2],
    other_worker: bool,
    can_clear: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CatalogValues {
    recipe: &'static str,
    feather_bits: u32,
}

impl CatalogValues {
    fn new(recipe: &'static str, feather: f32) -> Self {
        Self {
            recipe,
            feather_bits: feather.to_bits(),
        }
    }

    fn feather(self) -> f32 {
        f32::from_bits(self.feather_bits)
    }
}

#[derive(Clone, PartialEq)]
struct CatalogScope {
    stamp: TwinStamp,
    selection: Option<Selection>,
    paths: [PathBuf; 2],
    duration_ms: u64,
    values: CatalogValues,
}

#[derive(Default)]
struct TransitionCatalogUi {
    values: Option<CatalogValues>,
    review: Option<CatalogReview>,
    ready: Option<CatalogScope>,
    job: Option<CatalogJob>,
    status: Option<(String, bool)>,
}

impl Drop for TransitionCatalogUi {
    fn drop(&mut self) {
        self.invalidate();
    }
}

impl TransitionCatalogUi {
    fn invalidate(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Release);
        }
        self.review = None;
        self.ready = None;
    }

    fn discard(&mut self) {
        self.invalidate();
        self.values = None;
        self.status = None;
    }

    fn status(&mut self, message: impl Into<String>, error: bool) {
        self.status = Some((message.into(), error));
    }
}

struct CatalogReview {
    scope: CatalogScope,
    draft: TransitionCatalogDraft,
    frame: CatalogFrame,
    sources: Arc<CatalogSources>,
}

struct CatalogFrame {
    before: egui::TextureHandle,
    after: egui::TextureHandle,
    frame: u64,
    fps: u32,
    same_pixels: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CatalogWork {
    Review,
    Apply,
}

struct CatalogJob {
    scope: CatalogScope,
    phase: CatalogWork,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<CatalogReply>>,
}

enum CatalogReply {
    Review {
        draft: TransitionCatalogDraft,
        frame: ImpactAbFrame,
        sources: Arc<CatalogSources>,
    },
    ApplyReady,
}

struct CatalogSources {
    a: CatalogSource,
    b: CatalogSource,
}

struct CatalogSource {
    content: SourceStamp,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(not(unix))]
    identity: same_file::Handle,
    length: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl CatalogSource {
    fn read(path: &Path) -> Result<Self> {
        let info = std::fs::symlink_metadata(path)?;
        anyhow::ensure!(info.is_file(), "An original is not a regular local file");
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            (info.dev(), info.ino())
        };
        #[cfg(not(unix))]
        let identity = same_file::Handle::from_path(path)?;
        let proof = Self {
            content: SourceStamp::read(path)?,
            identity,
            length: info.len(),
            modified: info.modified()?,
            #[cfg(unix)]
            changed: {
                use std::os::unix::fs::MetadataExt;
                (info.ctime(), info.ctime_nsec())
            },
        };
        proof.quick(path)?;
        Ok(proof)
    }

    fn quick(&self, path: &Path) -> Result<()> {
        let info = std::fs::symlink_metadata(path)?;
        anyhow::ensure!(
            info.is_file() && info.len() == self.length && info.modified()? == self.modified,
            "An original changed since the catalog review"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // Read identity from the same pathname metadata; never open the
            // file here, since a late FIFO swap could block the UI.
            anyhow::ensure!(
                (info.dev(), info.ino()) == self.identity
                    && (info.ctime(), info.ctime_nsec()) == self.changed,
                "An original changed since the catalog review"
            );
        }
        #[cfg(not(unix))]
        anyhow::ensure!(
            same_file::Handle::from_path(path)? == self.identity,
            "An original changed since the catalog review"
        );
        Ok(())
    }

    fn verify(&self, path: &Path, cancel: &AtomicBool) -> Result<()> {
        anyhow::ensure!(
            !cancel.load(Ordering::Acquire),
            "Catalog source verification cancelled"
        );
        self.quick(path)?;
        anyhow::ensure!(
            SourceStamp::read(path)? == self.content,
            "An original changed since the catalog review"
        );
        self.quick(path)
    }
}

impl CatalogSources {
    fn read([a, b]: &[PathBuf; 2], cancel: &AtomicBool) -> Result<Self> {
        anyhow::ensure!(
            !cancel.load(Ordering::Acquire),
            "Catalog source verification cancelled"
        );
        let a = CatalogSource::read(a)?;
        anyhow::ensure!(
            !cancel.load(Ordering::Acquire),
            "Catalog source verification cancelled"
        );
        let b = CatalogSource::read(b)?;
        Ok(Self { a, b })
    }

    fn quick(&self, [a, b]: &[PathBuf; 2]) -> Result<()> {
        self.a.quick(a)?;
        self.b.quick(b)
    }

    fn verify(&self, [a, b]: &[PathBuf; 2], cancel: &AtomicBool) -> Result<()> {
        self.a.verify(a, cancel)?;
        self.b.verify(b, cancel)?;
        anyhow::ensure!(
            !cancel.load(Ordering::Acquire),
            "Catalog source verification cancelled"
        );
        Ok(())
    }
}

struct CatalogGate {
    issue: Option<&'static str>,
    duration_ms: Option<u64>,
    other_worker: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Knob {
    node: NodeId,
    field: PublishedField,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuickCompare {
    Scalar(Knob),
    Curve(Knob, u16),
}

#[derive(Clone)]
struct QuickScope {
    stamp: TwinStamp,
    candidate: TransitionPreset,
    duration_ms: u64,
    comparison: QuickCompare,
}
impl QuickScope {
    fn matches(&self, app: &Studio) -> bool {
        self.stamp.matches(app)
            && self.matches_inspection_time(app.transition17.quick.review_at)
            && app
                .transition17
                .draft
                .as_ref()
                .is_some_and(|draft| self.matches_draft(draft))
    }

    fn matches_inspection_time(&self, at: u16) -> bool {
        match self.comparison {
            QuickCompare::Scalar(_) => true,
            QuickCompare::Curve(_, requested) => requested == at,
        }
    }

    fn matches_draft(&self, draft: &Draft) -> bool {
        self.stamp.seam == draft.seam
            && self.duration_ms == draft.duration_ms
            && self.candidate == draft.preset
    }
}

struct QuickUi {
    rename: Option<(Knob, String)>,
    editor: Option<Knob>,
    review_at: u16,
    job: Option<QuickJob>,
    review: Option<QuickReview>,
    notice: Option<(String, bool)>,
}
impl Default for QuickUi {
    fn default() -> Self {
        Self {
            rename: None,
            editor: None,
            review_at: 500,
            job: None,
            review: None,
            notice: None,
        }
    }
}

impl Drop for QuickUi {
    fn drop(&mut self) {
        self.cancel();
    }
}
impl QuickUi {
    fn cancel(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Release);
        }
    }
    fn invalidate(&mut self) {
        self.cancel();
        self.review = None;
    }
    fn discard(&mut self) {
        self.invalidate();
        self.rename = None;
        self.editor = None;
        self.review_at = 500;
        self.notice = None;
    }
    fn notice(&mut self, text: impl Into<String>, error: bool) {
        self.notice = Some((text.into(), error));
    }
}
struct PairedReviewSources([MediaSourceWitness; 2]);

impl PairedReviewSources {
    fn capture(a: &Path, b: &Path) -> Result<Self> {
        Ok(Self([
            MediaSourceWitness::capture(a)?,
            MediaSourceWitness::capture(b)?,
        ]))
    }

    fn revalidate(&self) -> Result<()> {
        for source in &self.0 {
            source.revalidate().context(
                "Исходник Twin Drift изменился после кадра A/B. Проверьте стык заново.",
            )?;
        }
        Ok(())
    }
}

struct QuickJob {
    scope: QuickScope,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<(ImpactAbFrame, Option<Arc<PairedReviewSources>>)>>,
}
struct QuickReview {
    scope: QuickScope,
    originals: Option<Arc<PairedReviewSources>>,
    before: egui::TextureHandle,
    after: egui::TextureHandle,
    frame: u64,
    fps: u32,
}
struct QuickView {
    comparison: Option<QuickCompare>,
    can_apply: bool,
    needs_twin_mix_review: bool,
    other_worker: bool,
    twin_installed: bool,
}

#[derive(Default)]
struct TwinUi {
    working: Option<MotionTransition>,
    origin: Option<TwinStamp>,
    reviewed: Option<TwinFrame>,
    job: Option<TwinJob>,
    status: Option<(String, bool)>,
}
impl Drop for TwinUi {
    fn drop(&mut self) {
        self.cancel();
    }
}
impl TwinUi {
    fn cancel(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Release);
        }
    }
    fn discard(&mut self) {
        self.cancel();
        self.working = None;
        self.origin = None;
        self.reviewed = None;
        self.status = None;
    }
    fn set(&mut self, working: Option<MotionTransition>, origin: TwinStamp) {
        self.discard();
        self.working = working;
        self.origin = Some(origin);
    }
    fn status(&mut self, message: impl Into<String>, error: bool) {
        self.status = Some((message.into(), error));
    }
    fn has_review(&self) -> bool {
        self.working
            .as_ref()
            .zip(self.reviewed.as_ref())
            .is_some_and(|(working, frame)| working == &frame.candidate)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TwinWork {
    Analyze,
    Compare,
    VerifyApply,
}

struct TwinJob {
    stamp: TwinStamp,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<TwinOutcome>>,
    work: TwinWork,
}
enum TwinOutcome {
    Fit(MotionTransition),
    Pair {
        candidate: MotionTransition,
        frame: ImpactAbFrame,
        originals: Option<Arc<PairedReviewSources>>,
    },
    Verified(MotionTransition),
}
struct TwinFrame {
    candidate: MotionTransition,
    originals: Option<Arc<PairedReviewSources>>,
    frame: u64,
    fps: u32,
    before: egui::TextureHandle,
    after: egui::TextureHandle,
}

struct TwinAvailability {
    issue: Option<String>,
    installed: bool,
    structural_stale: bool,
    changed: bool,
    exporter_busy: bool,
    can_clear: bool,
}

struct Draft {
    seam: u64,
    duration_ms: u64,
    preset: TransitionPreset,
    original_transition: Option<Transition>,
    original_preset: Option<TransitionPreset>,
}
impl Draft {
    fn is_saved(&self) -> bool {
        self.original_transition
            .as_ref()
            .is_some_and(|t| t.kind == TransitionKind::Graph && t.duration_ms == self.duration_ms)
            && self.original_preset.as_ref() == Some(&self.preset)
    }

    fn has_hold(&self) -> bool {
        self.preset.outgoing_hold.is_some()
            || self
                .original_preset
                .as_ref()
                .is_some_and(|p| p.outgoing_hold.is_some())
    }
}

#[derive(Clone)]
struct Seam {
    after: u64,
    right_id: u64,
    left: String,
    right: String,
    left_end: u64,
    right_start: u64,
    min: u64,
    max: u64,
}
impl Seam {
    fn review_time(&self) -> u64 {
        // With no overlap, inspect A's last frame; otherwise the actual midpoint.
        if self.right_start < self.left_end {
            self.right_start + (self.left_end - self.right_start) / 2
        } else {
            self.left_end.saturating_sub(self.min)
        }
    }
    fn label(&self) -> String {
        format!(
            "A: {}  /  B: {}",
            abbreviated(&self.left),
            abbreviated(&self.right)
        )
    }
}
fn abbreviated(name: &str) -> String {
    if name.chars().count() > 25 {
        let mut result = name.chars().take(22).collect::<String>();
        result.push_str("...");
        result
    } else {
        name.to_owned()
    }
}
fn seam_list(cut: &Timeline) -> Vec<Seam> {
    let spans = cut.video_spans();
    cut.base
        .clips
        .windows(2)
        .zip(spans.windows(2))
        .filter_map(|(clips, spans)| {
            let [a, b] = clips else { return None };
            let after = a.id;
            let file = |clip: &Clip| {
                clip.media
                    .path
                    .file_name()
                    .unwrap_or(clip.media.path.as_os_str())
                    .to_string_lossy()
                    .into_owned()
            };
            let max = cut.max_transition_ms(after)?;
            Some(Seam {
                after,
                right_id: b.id,
                left: file(a),
                right: file(b),
                left_end: spans[0].end_ms,
                right_start: spans[1].start_ms,
                min: cut.min_transition_ms(),
                max,
            })
        })
        .collect()
}
fn preferred_node(graph: &TransitionGraph) -> Pick {
    graph
        .nodes
        .iter()
        .find(|node| matches!(node.kind, GraphNodeKind::WeightCombine { .. }))
        .or_else(|| {
            graph
                .nodes
                .iter()
                .find(|node| matches!(node.kind, GraphNodeKind::Reveal { .. }))
        })
        .map_or(Pick::Output, |node| Pick::Node(node.id))
}

#[derive(Clone, Copy)]
enum Action {
    Close,
    Seam(u64),
    Review(u64),
    OpenPreset,
    SavePreset,
    #[cfg(debug_assertions)]
    OpenQaPreset,
    #[cfg(debug_assertions)]
    SaveQaPreset,
    Apply,
    AnalyzeTwin,
    CompareTwin,
    ApplyTwin,
    ClearTwin,
    RejectTwin,
    CancelTwin,
    Publish(Knob),
    CompareQuick,
    CancelQuick,
    RejectQuick,
    ChooseCatalog(&'static str),
    CompareCatalog,
    ApplyCatalog,
    CancelCatalog,
    RejectCatalog,
    ReviewHold,
    ApplyHold,
    CancelHold,
    RejectHold,
    ClearHold,
    ReviewWires,
    CancelWires,
    RejectWires,
    InspectNode(NodeId),
    DismissNodeInspection,
    CopyBlock(NodeId),
    PasteBlock,
    OpenBeat,
    LeaveBeat,
    SelectBeatMarker(kadrs::rhythm::BeatMarker),
    ReviewBeat,
    CancelBeat,
    ApplyBeat,
}

impl Studio {
    pub(super) fn transition_lab_open(&mut self, ctx: &egui::Context) {
        if self.transition17.open {
            return;
        }
        let seams = seam_list(&self.cut);
        let selected = match self.choice {
            Some(Selection::Video(id)) => seams
                .iter()
                .find(|s| s.after == id)
                .or_else(|| seams.iter().find(|s| s.right_id == id)),
            _ => None,
        };
        let target = selected
            .or_else(|| {
                seams
                    .iter()
                    .find(|s| s.right_start <= self.at && self.at < s.left_end)
            })
            .or_else(|| {
                seams
                    .iter()
                    .min_by_key(|s| self.at.abs_diff(s.review_time()))
            });
        if let Some(target) = target {
            self.transition_lab_pick(target);
        } else {
            self.stop();
            self.transition17.draft = None;
            self.transition17.status = None;
        }
        self.transition17.view = LabView::Graph;
        self.transition17.open = true;
        ctx.request_repaint();
    }

    pub(super) fn transition_lab_open_at(&mut self, ctx: &egui::Context, after_id: u64) {
        if self.transition17.open {
            return;
        }
        if let Some(seam) = seam_list(&self.cut).iter().find(|s| s.after == after_id) {
            self.transition_lab_pick(seam);
        } else {
            let lang = self.transition17.lang;
            self.stop();
            self.transition17.draft = None;
            self.transition17.status(
                lang.t(
                    "На этом стыке нет запаса кадров.",
                    "This seam has no usable handles.",
                ),
                true,
            );
        }
        self.transition17.view = LabView::Graph;
        self.transition17.open = true;
        ctx.request_repaint();
    }

    fn transition_lab_pick(&mut self, seam: &Seam) {
        let original_transition = self
            .cut
            .transitions
            .iter()
            .find(|t| t.after_id == seam.after)
            .cloned();
        let original_preset = self.cut.transition_graph(seam.after).cloned();
        let duration_ms = original_transition
            .as_ref()
            .map_or(500, |t| t.duration_ms)
            .clamp(seam.min, seam.max);
        self.seek(seam.review_time());
        self.transition_lab_load_twin(seam.after);
        self.transition17.set_draft(Draft {
            seam: seam.after,
            duration_ms,
            preset: original_preset
                .clone()
                .unwrap_or_else(TransitionPreset::sweep),
            original_transition,
            original_preset,
        });
    }

    pub(super) fn transition_lab_window(&mut self, ctx: &egui::Context) {
        let paired_authoring = self.transition17.open
            && self.transition17.draft.as_ref().is_some_and(|draft| {
                (is_twin_mix_curve(&draft.preset)
                    || draft.original_preset.as_ref().is_some_and(is_twin_mix_curve))
                    && (self.transition17.view == LabView::Twin
                        || self.cut.motion_transition(draft.seam).is_some())
            });
        if !paired_authoring {
            self.poll_transition_twin(ctx);
        }
        self.poll_quick_review(ctx);
        if !self.transition17.open {
            return;
        }
        let seams = seam_list(&self.cut);
        let current = self
            .transition17
            .draft
            .as_ref()
            .and_then(|draft| seams.iter().find(|s| s.after == draft.seam));
        if self
            .transition17
            .twin
            .origin
            .as_ref()
            .is_some_and(|origin| !origin.matches(self))
        {
            if let Some(id) = current.map(|seam| seam.after) {
                self.transition_lab_load_twin(id);
                let lang = self.transition17.lang;
                self.transition17.twin.status(
                    lang.t(
                        "Проект изменился. Проверьте стык и заново постройте кадр сравнения.",
                        "The project changed. Check the seam and render the comparison again.",
                    ),
                    true,
                );
            } else {
                self.transition17.twin.discard();
            }
        }
        if !self.transition_twin_saved_graph()
            && (self.transition17.twin.reviewed.is_some() || self.transition17.twin.job.is_some())
        {
            self.transition17.twin.reviewed = None;
            self.transition17.twin.cancel();
        }
        let twin_available = if self.transition17.view == LabView::Twin {
            Some(self.transition_twin_availability())
        } else {
            None
        };
        if self
            .transition17
            .quick
            .review
            .as_ref()
            .is_some_and(|review| !review.scope.matches(self))
            || self
                .transition17
                .quick
                .job
                .as_ref()
                .is_some_and(|job| !job.scope.matches(self))
        {
            self.transition17.quick.invalidate();
        }
        let quick = self.quick_view(current);
        let catalog = self.transition_catalog_gate(current);
        let hold = self.transition_hold_gate(current);
        let wire_gate = self.transition_wire_gate();
        let inspection_available = self.transition_node_inspection_available()
            && !self.transition17.motion_preview_busy();
        let was_beat = self.transition17.view == LabView::Beat;
        let beat_escape = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let beat_available = self.beat_ui_available(ctx);
        if self.transition17.view == LabView::Graph
            && self.transition17.wires.has_arm()
            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.transition17.wires.cancel_arm(self.transition17.lang);
        }
        let texture = self.texture.as_ref().filter(|_| {
            !self.still_busy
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
        let width = (screen.width() - 52.0).clamp(300.0, 932.0);
        let body = (screen.height() - 190.0).clamp(204.0, 615.0);
        let frame = egui::Frame::popup(&ctx.style())
            .fill(design::PANEL)
            .stroke(Stroke::new(1.0_f32, design::LINE))
            .corner_radius(6_u8)
            .inner_margin(16);
        let response = egui::Modal::new(egui::Id::new(MODAL))
            .frame(frame)
            .backdrop_color(C::from_black_alpha(157))
            .show(ctx, |ui| {
                ui.set_width(width);
                form(
                    ui,
                    &mut self.transition17,
                    &seams,
                    current,
                    texture,
                    self.at,
                    body,
                    twin_available.as_ref(),
                    &quick,
                    &catalog,
                    &hold,
                    &wire_gate,
                    inspection_available,
                    &self.cut.beat_markers,
                    beat_available,
                    #[cfg(debug_assertions)]
                    self.qa.is_some(),
                )
            });
        let should_close = response.should_close();
        let is_beat = self.transition17.view == LabView::Beat
            || matches!(response.inner, Some(Action::OpenBeat));
        let action = if beat_ui::dismiss_action(was_beat, is_beat, beat_escape, should_close) {
            Some(Action::Close)
        } else if (was_beat || is_beat) && !response.is_top_modal {
            self.transition17.beat.retire();
            None
        } else if should_close
            && (paired_authoring
                || matches!(self.transition17.view, LabView::Catalog | LabView::Hold)
                || block_ui::close_wins(self.transition17.wires.block_pending(), response.inner)
                || self.transition17.inspect.active()
                || matches!(response.inner, Some(Action::InspectNode(_) | Action::DismissNodeInspection)))
        {
            Some(Action::Close)
        } else {
            response.inner.or_else(|| should_close.then_some(Action::Close))
        };
        if let Some(action) = action {
            self.transition_lab_action(ctx, action);
            ctx.request_repaint();
        }
        // An Apply result can arrive on the same tick as Escape, backdrop
        // close, or Cancel. Process the modal action first for paired edits.
        if paired_authoring {
            self.poll_transition_twin(ctx);
        }
        self.publish_transition_catalog(ctx);
    }

    fn transition_lab_action(&mut self, ctx: &egui::Context, action: Action) {
        let lang = self.transition17.lang;
        let hides_reviewed_wires = match action {
            Action::OpenPreset | Action::SavePreset | Action::Publish(_) | Action::ApplyTwin
                | Action::ClearTwin | Action::ApplyCatalog | Action::ApplyHold | Action::ClearHold => true,
            #[cfg(debug_assertions)]
            Action::OpenQaPreset | Action::SaveQaPreset => true,
            _ => false,
        };
        if self.transition17.wires.engaged() && hides_reviewed_wires {
            self.transition17.status(lang.t(
                "Сначала проверьте и примените или отклоните черновик связей.",
                "First review and apply or discard the wire draft.",
            ), true);
            return;
        }
        match action {
            Action::OpenBeat => self.open_beat_phase(ctx),
            Action::LeaveBeat => {
                if self.transition17.view == LabView::Beat {
                    self.transition17.beat.retire();
                    self.transition17.view = LabView::Quick;
                }
            }
            Action::SelectBeatMarker(marker) => self.choose_beat_phase(ctx, marker),
            Action::ReviewBeat => self.start_beat_phase_review(ctx),
            Action::CancelBeat => self.cancel_beat_phase(),
            Action::ApplyBeat => self.apply_beat_phase(ctx),
            Action::CopyBlock(id) => self.copy_transition_block(ctx, id),
            Action::PasteBlock => self.paste_transition_block(ctx),
            Action::InspectNode(node) => self.start_transition_node_inspection(ctx, node),
            Action::DismissNodeInspection => self.dismiss_transition_node_inspection(),
            Action::ReviewWires => self.start_transition_wire_review(ctx),
            Action::CancelWires => self.cancel_transition_wire_review(),
            Action::RejectWires => {
                let current = self.transition17.draft.as_ref().map(|d| d.seam);
                if let Some(seam) = seam_list(&self.cut).into_iter().find(|s| Some(s.after) == current) {
                    self.transition_lab_pick(&seam);
                } else {
                    self.transition17.wires.discard();
                    self.transition17.draft = None;
                }
                self.transition17.status(lang.t(
                    "Связи отклонены. Монтаж не изменён.",
                    "Wire draft discarded. The edit is unchanged.",
                ), false);
            }
            Action::Publish(knob) => self.publish_draft_knob(knob),
            Action::CompareQuick => self.start_quick_review(ctx),
            Action::CancelQuick => self.transition17.quick.cancel(),
            Action::RejectQuick => self.reset_quick_draft(),
            Action::ChooseCatalog(recipe) => self.choose_transition_catalog(recipe),
            Action::CompareCatalog => self.start_transition_catalog(ctx, CatalogWork::Review),
            Action::ApplyCatalog => self.start_transition_catalog(ctx, CatalogWork::Apply),
            Action::CancelCatalog => {
                self.transition17.catalog.invalidate();
                self.transition17.catalog.status(
                    lang.t(
                        "Проверка остановлена. Монтаж не изменён.",
                        "Review cancelled. The edit is unchanged.",
                    ),
                    false,
                );
            }
            Action::RejectCatalog => {
                self.transition17.catalog.discard();
                self.transition17.catalog.status(
                    lang.t(
                        "Черновик каталога отклонён. Монтаж не изменён.",
                        "Catalog draft discarded. The edit is unchanged.",
                    ),
                    false,
                );
            }
            Action::AnalyzeTwin => self.start_transition_twin(ctx, TwinWork::Analyze),
            Action::CompareTwin => self.start_transition_twin(ctx, TwinWork::Compare),
            Action::ApplyTwin => self.start_transition_twin(ctx, TwinWork::VerifyApply),
            Action::ClearTwin => self.commit_transition_twin(None),
            Action::RejectTwin => {
                if let Some(id) = self.transition17.draft.as_ref().map(|draft| draft.seam) {
                    self.transition_lab_load_twin(id);
                    self.transition17.twin.status(
                        lang.t(
                            "Черновик отброшен. Монтаж не изменён.",
                            "Draft discarded. The edit is unchanged.",
                        ),
                        false,
                    );
                }
            }
            Action::CancelTwin => self.transition17.twin.cancel(),
            Action::Close => {
                self.transition17.beat.retire();
                self.transition17.inspect.discard();
                self.transition17.twin.discard();
                self.transition17.quick.discard();
                self.transition17.catalog.discard();
                self.transition17.hold.invalidate();
                self.transition17.wires.discard();
                self.transition17.open = false;
                self.transition17.draft = None;
                self.transition17.status = None;
            }
            Action::Seam(id) => {
                if let Some(seam) = seam_list(&self.cut).iter().find(|s| s.after == id) {
                    self.transition_lab_pick(seam);
                }
            }
            Action::Review(t) => self.seek(t),
            Action::ReviewHold => self.start_transition_hold_review(ctx),
            Action::ApplyHold => self.publish_transition_hold(ctx),
            Action::CancelHold => {
                self.transition17.hold.invalidate();
                self.transition17.hold.status(
                    lang.t(
                        "Проверка отменена. Монтаж не изменён.",
                        "Review cancelled. The edit is unchanged.",
                    ),
                    false,
                );
            }
            Action::RejectHold => {
                if let Some(seam) = self.transition17.draft.as_ref().map(|draft| draft.seam) {
                    if let Some(target) =
                        seam_list(&self.cut).iter().find(|item| item.after == seam)
                    {
                        self.transition_lab_pick(target);
                    }
                }
                self.transition17.hold.status(
                    lang.t(
                        "Черновик маски отклонён. Монтаж не изменён.",
                        "The mask draft was discarded. The edit is unchanged.",
                    ),
                    false,
                );
            }
            Action::ClearHold => self.clear_transition_hold(ctx),
            Action::OpenPreset => {
                let Some(path) = rfd::FileDialog::new()
                    .set_title(lang.t("Открыть граф перехода", "Open transition graph"))
                    .add_filter("Kadrs transition", &["ktransition"])
                    .pick_file()
                else {
                    return;
                };
                self.transition_lab_load_path(&path);
            }
            Action::SavePreset => {
                let Some(mut path) = rfd::FileDialog::new()
                    .set_title(lang.t("Сохранить граф перехода", "Save transition graph"))
                    .add_filter("Kadrs transition", &["ktransition"])
                    .set_file_name("transition.ktransition")
                    .save_file()
                else {
                    return;
                };
                if path.extension().is_none() {
                    path.set_extension("ktransition");
                }
                self.transition_lab_save_path(&path);
            }
            #[cfg(debug_assertions)]
            Action::OpenQaPreset => {
                if let Some(dir) = self.qa.clone() {
                    self.transition_lab_load_path(&dir.join("gui-v17.ktransition"));
                }
            }
            #[cfg(debug_assertions)]
            Action::SaveQaPreset => {
                if let Some(dir) = self.qa.clone() {
                    self.transition_lab_save_path(&dir.join("gui-v17.ktransition"));
                }
            }
            Action::Apply => {
                if self.transition17.wires.engaged() {
                    self.apply_transition_wire_review(ctx);
                    return;
                }
                if self.transition17.wires.has_arm() {
                    return;
                }
                if self
                    .transition17
                    .draft
                    .as_ref()
                    .is_some_and(Draft::has_hold)
                {
                    self.transition17.status(lang.t(
                        "Используйте «Стоп-кадр A»: маску нужно проверить, а перед правкой графа снять.",
                        "Use Hold A to review the mask, or clear it before editing this graph.",
                    ), true);
                    return;
                }
                if self.transition17.view == LabView::Catalog {
                    self.transition17.catalog.status(
                        lang.t(
                            "Рецепт каталога применяется только после его A/B проверки.",
                            "A catalog recipe can only be applied after its A/B review.",
                        ),
                        true,
                    );
                    return;
                }
                if self.transition17.motion_preview_busy() || self.progress.is_some() {
                    return;
                }
                let Some(draft) = &self.transition17.draft else {
                    return;
                };
                let id = draft.seam;
                if self.cut.transitions.iter().find(|t| t.after_id == id)
                    != draft.original_transition.as_ref()
                    || self.cut.transition_graph(id) != draft.original_preset.as_ref()
                {
                    self.transition17.status(
                        lang.t(
                            "Стык уже изменился. Откройте его заново.",
                            "The seam changed. Reopen it before applying.",
                        ),
                        true,
                    );
                    return;
                }
                let twin_installed = self.cut.motion_transition(id).is_some();
                if twin_installed
                    && draft.preset.animation.is_some()
                    && !is_twin_mix_curve(&draft.preset)
                {
                    self.transition17.status(
                        lang.t(
                            "С Twin Drift совместима только прямая кривая Mix A/B.",
                            "Only a direct A/B Mix curve can be combined with Twin Drift.",
                        ),
                        true,
                    );
                    return;
                }
                let mut reviewed_originals = None;
                if requires_twin_mix_review(draft, twin_installed) {
                    if !self.has_current_twin_mix_review() {
                        self.transition17.status(lang.t(
                            "Перед применением проверьте текущую кривую Mix и Twin Drift в A/B.",
                            "Review this Mix curve with Twin Drift in A/B before applying.",
                        ), true);
                        return;
                    }
                    reviewed_originals = self.transition17.quick.review.as_ref()
                        .and_then(|review| review.originals.clone());
                    if reviewed_originals.is_none() {
                        return;
                    }
                }
                if draft.preset.graph.has_weight_combine()
                    && self.cut.motion_transition(id).is_some()
                {
                    self.transition17.status(lang.t(
                        "На стыке включён Twin Drift. Сначала снимите его, чтобы применить две маски.",
                        "Twin Drift is installed on this seam. Remove it before applying two masks.",
                    ), true);
                    return;
                }
                let duration = draft.duration_ms;
                let paired_edit = twin_installed
                    && (is_twin_mix_curve(&draft.preset)
                        || draft.original_preset.as_ref().is_some_and(is_twin_mix_curve));
                let preset = draft.preset.clone();
                self.transition17.quick.invalidate();
                self.transition17.quick.rename = None;
                self.transition17.quick.notice = None;
                let edit = |cut: &mut Timeline| cut.set_transition_graph(id, duration, preset);
                let applied = if paired_edit {
                    self.commit_exact_paired_transition(edit, reviewed_originals.as_deref())
                } else {
                    self.mutate(edit).is_some()
                };
                if !applied && paired_edit {
                    self.transition17.quick.notice(self.note.0.clone(), true);
                }
                if applied {
                    let original = self
                        .cut
                        .transitions
                        .iter()
                        .find(|t| t.after_id == id)
                        .cloned();
                    let preset = self.cut.transition_graph(id).cloned();
                    if let Some(draft) = &mut self.transition17.draft {
                        draft.duration_ms = original.as_ref().map_or(duration, |t| t.duration_ms);
                        draft.original_transition = original;
                        draft.original_preset = preset;
                    }
                    self.transition_lab_load_twin(id);
                    self.sync_edit();
                    if let Some(seam) = seam_list(&self.cut).iter().find(|s| s.after == id) {
                        self.seek(seam.review_time());
                    }
                    self.transition17.status(
                        lang.t(
                            "Переход применён. Кадр программы пересчитывается.",
                            "Transition applied. The program frame is rendering.",
                        ),
                        false,
                    );
                    self.note(lang.t(
                        "Переход Transition Lab применён.",
                        "Transition Lab seam applied.",
                    ));
                } else {
                    self.transition17.status(self.note.0.clone(), true);
                }
            }
        }
    }

    fn transition_hold_gate(&self, seam: Option<&Seam>) -> HoldGate {
        let lang = self.transition17.lang;
        let draft = self.transition17.draft.as_ref();
        let live = seam.and_then(|s| self.cut.transitions.iter().find(|t| t.after_id == s.after));
        let saved = seam.and_then(|s| self.cut.transition_graph(s.after));
        let installed = saved.and_then(|p| p.outgoing_hold);
        let other_worker = self.transition17.quick.job.is_some()
            || self.transition17.twin.job.is_some()
            || self.transition17.catalog.job.is_some()
            || self.progress.is_some()
            || self.pending.is_some()
            || self.closing
            || self.exiting
            || self.stream.is_some()
            || self.autoplay
            || self.recovery_blocks_editor()
            || self.branch_busy();
        let locked = self.cut.track_locks.is_edit_locked(EditLane::V1);
        let current = draft.is_some_and(|d| {
            live == d.original_transition.as_ref() && saved == d.original_preset.as_ref()
        });
        let can_clear = installed.is_some() && current && !locked && !other_worker;
        let issue = match (seam, draft, live, saved) {
            (Some(s), Some(d), Some(t), Some(p)) if t.kind == TransitionKind::Graph => {
                if locked {
                    Some(lang.t("Снимите EDIT LOCK с V1.", "Unlock V1 to edit the mask."))
                } else if !current {
                    Some(lang.t(
                        "Стык изменился. Откройте его заново.",
                        "The seam changed. Reopen it.",
                    ))
                } else if self.cut.native_v1.is_some()
                    || !matches!(self.cut.base.fps, 24 | 60 | 120)
                    || self.cut.base.clips.len() != 2
                    || self.cut.transitions.len() != 1
                {
                    Some(lang.t(
                        "Нужны два обычных клипа V1 и один стык при 24, 60 или 120 кадр/с.",
                        "Use two ordinary V1 clips and one seam at 24, 60 or 120 fps.",
                    ))
                } else if p.graph.version != 1
                    || p.animation.is_some()
                    || p.graph.has_weight_combine()
                    || self.cut.motion_transition(s.after).is_some()
                {
                    Some(lang.t("Нужен сохранённый статический граф v1 без двух масок, кривой и Twin Drift.", "A saved static graph v1 without Two masks, a curve or Twin Drift is required."))
                } else if t.duration_ms != d.duration_ms || !same_hold_baseline(&d.preset, p) {
                    Some(lang.t("Черновик должен совпадать с сохранённым базовым графом и длиной стыка. Сначала примените обычный граф или отклоните черновик.", "The draft must use the saved graph and overlap duration. Apply the ordinary graph first or discard the draft."))
                } else {
                    None
                }
            }
            _ => Some(lang.t(
                "Выберите стык с уже применённым статическим графом Transition Lab.",
                "Select a seam with an already applied static Transition Lab graph.",
            )),
        };
        HoldGate {
            issue,
            installed,
            ids: seam.map(|s| [s.after, s.right_id]),
            canvas: [self.cut.base.width, self.cut.base.height],
            other_worker,
            can_clear,
        }
    }

    fn transition_hold_scope(&self) -> Result<HoldScope> {
        let lang = self.transition17.lang;
        anyhow::ensure!(
            self.transition17.open && self.transition17.view == LabView::Hold,
            "{}",
            lang.t("Вкладка стоп-кадра закрыта.", "The Hold A tab is closed.")
        );
        let draft = self
            .transition17
            .draft
            .as_ref()
            .context("No selected Hold A seam")?;
        let seam = seam_list(&self.cut)
            .into_iter()
            .find(|s| s.after == draft.seam);
        let gate = self.transition_hold_gate(seam.as_ref());
        if let Some(issue) = gate.issue {
            bail!("{issue}");
        }
        anyhow::ensure!(
            !gate.other_worker,
            "{}",
            lang.t(
                "Дождитесь завершения текущей работы.",
                "Wait for the current operation to finish."
            )
        );
        let rect = hold_rect(&self.transition17.hold.fields)
            .context("Invalid normalized Hold A rectangle")?;
        let mut candidate = self
            .cut
            .transition_graph(draft.seam)
            .context("The saved Hold A graph is missing")?
            .clone();
        let proposed = Some(OutgoingHold::FirstOverlapA { rect });
        anyhow::ensure!(
            candidate.outgoing_hold != proposed,
            "{}",
            lang.t(
                "Координаты совпадают с сохранённой маской.",
                "These coordinates match the saved mask."
            )
        );
        candidate.set_outgoing_hold(proposed)?;
        Ok(HoldScope {
            stamp: TwinStamp::of(self, draft.seam),
            duration_ms: draft.duration_ms,
            candidate,
        })
    }

    fn start_transition_hold_review(&mut self, ctx: &egui::Context) {
        if self.transition17.motion_preview_busy() {
            return;
        }
        let result = self
            .transition_hold_scope()
            .and_then(|scope| Ok((scope, self.tools()?)));
        let (scope, tools) = match result {
            Ok(pair) => pair,
            Err(error) => {
                self.transition17.hold.status(format!("{error:#}"), true);
                return;
            }
        };
        self.transition17.hold.invalidate();
        self.transition17.hold.status = None;
        let generation = self.transition17.hold.generation;
        if let Some(token) = &self.draft_cancel {
            token.store(true, Ordering::Release);
        }
        let before = self.cut.clone();
        let gate = self.render_gate.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = Arc::clone(&cancel);
        let checked = scope.clone();
        let wake = ctx.clone();
        let (tx, rx) = mpsc::channel();
        match thread::Builder::new()
            .name("kadrs-transition-hold-ab".into())
            .spawn(move || {
                let result = (|| {
                    let mut after = before.clone();
                    after.set_transition_graph(
                        checked.stamp.seam,
                        checked.duration_ms,
                        checked.candidate,
                    )?;
                    let _gate = twin_gate(&gate, &token)?;
                    render_transition_hold_ab(&tools, &before, &after, checked.stamp.seam, &token)
                })();
                let _ = tx.send(result);
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.transition17.hold.job = Some(HoldJob {
                    scope,
                    generation,
                    cancel,
                    rx,
                });
                ctx.request_repaint_after(Duration::from_millis(100));
            }
            Err(error) => self.transition17.hold.status(format!("{error:#}"), true),
        }
    }

    fn tick_transition_hold(&mut self, ctx: &egui::Context) {
        if self.transition17.hold.job.is_none() && self.transition17.hold.review.is_none() {
            return;
        }
        let current = self.transition_hold_scope().ok();
        let state = &self.transition17.hold;
        let stale = state
            .review
            .as_ref()
            .is_some_and(|r| current.as_ref() != Some(&r.scope))
            || state.job.as_ref().is_some_and(|j| {
                !j.cancel.load(Ordering::Acquire) && current.as_ref() != Some(&j.scope)
            });
        if stale {
            let lang = self.transition17.lang;
            self.transition17.hold.invalidate();
            self.transition17.hold.status(
                lang.t(
                    "Стык или проект изменился. Проверьте маску заново.",
                    "The seam or project changed. Review the mask again.",
                ),
                true,
            );
        }
        let state = &mut self.transition17.hold;
        let reply = state.job.as_ref().and_then(|job| match job.rx.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(anyhow::anyhow!(
                "Hold A review worker ended without a result"
            ))),
            Err(mpsc::TryRecvError::Empty) => None,
        });
        if let Some(reply) = reply {
            let Some(job) = state.job.take() else {
                return;
            };
            if !job.cancel.load(Ordering::Acquire)
                && job.generation == state.generation
                && current.as_ref() == Some(&job.scope)
            {
                match reply.and_then(|proof| Ok((catalog_textures(ctx, &proof.frame)?, proof))) {
                    Ok((picture, proof)) => {
                        state.review = Some(HoldReview {
                            scope: job.scope,
                            generation: job.generation,
                            proof,
                            picture,
                        })
                    }
                    Err(error) => state.status(format!("{error:#}"), true),
                }
            }
        }
        if state.job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn publish_transition_hold(&mut self, ctx: &egui::Context) {
        let lang = self.transition17.lang;
        let current = self.transition_hold_scope().ok();
        let Some(review) = self.transition17.hold.review.take() else {
            return;
        };
        if self.transition17.motion_preview_busy()
            || current.as_ref() != Some(&review.scope)
            || review.generation != self.transition17.hold.generation
        {
            self.transition17.hold.status(
                lang.t(
                    "Проверка устарела. Снова откройте A/B.",
                    "The review is stale. Render A/B again.",
                ),
                true,
            );
            return;
        }
        let HoldScope {
            stamp,
            duration_ms,
            candidate,
        } = review.scope;
        // The worker has sealed the originals. Check retained file identity on
        // the UI thread immediately before the single committed transaction.
        if let Err(error) = review.proof.revalidate() {
            self.transition17.hold.status(format!("{error:#}"), true);
            return;
        }
        if self
            .mutate(|cut| cut.set_transition_graph(stamp.seam, duration_ms, candidate))
            .is_some()
        {
            self.finish_transition_hold(ctx, stamp.seam, false);
        } else {
            self.transition17.hold.status(self.note.0.clone(), true);
        }
    }

    fn clear_transition_hold(&mut self, ctx: &egui::Context) {
        let Some(id) = self.transition17.draft.as_ref().map(|d| d.seam) else {
            return;
        };
        let seam = seam_list(&self.cut).into_iter().find(|s| s.after == id);
        if !self.transition17.open
            || self.transition17.view != LabView::Hold
            || self.transition17.motion_preview_busy()
            || !self.transition_hold_gate(seam.as_ref()).can_clear
        {
            return;
        }
        let Some(mut preset) = self.cut.transition_graph(id).cloned() else {
            return;
        };
        let Some(duration) = self
            .cut
            .transitions
            .iter()
            .find(|t| t.after_id == id)
            .map(|t| t.duration_ms)
        else {
            return;
        };
        if let Err(error) = preset.set_outgoing_hold(None) {
            self.transition17.hold.status(format!("{error:#}"), true);
            return;
        }
        if self
            .mutate(|cut| cut.set_transition_graph(id, duration, preset))
            .is_some()
        {
            self.finish_transition_hold(ctx, id, true);
        } else {
            self.transition17.hold.status(self.note.0.clone(), true);
        }
    }

    fn finish_transition_hold(&mut self, ctx: &egui::Context, id: u64, cleared: bool) {
        if let Some(seam) = seam_list(&self.cut).iter().find(|s| s.after == id) {
            self.transition_lab_pick(seam);
        }
        self.transition17.view = LabView::Hold;
        self.sync_edit();
        let lang = self.transition17.lang;
        let message = if cleared {
            lang.t("Маска снята. Базовый переход и звук сохранены. Отмена: Ctrl+Z после закрытия.",
                "Mask cleared. The baseline transition and audio are unchanged. Undo: Ctrl+Z after closing.")
        } else {
            lang.t("Маска стоп-кадра применена. Перекрытие и звук не изменены. Отмена: Ctrl+Z после закрытия.",
                "The Hold A mask is applied. Overlap and audio are unchanged. Undo: Ctrl+Z after closing.")
        };
        self.transition17.hold.status(message, false);
        self.note(message);
        ctx.request_repaint();
    }

    fn transition_catalog_gate(&self, seam: Option<&Seam>) -> CatalogGate {
        let lang = self.transition17.lang;
        let found = seam.and_then(|seam| {
            self.cut
                .transitions
                .iter()
                .find(|t| t.after_id == seam.after)
        });
        let issue = match (seam, found) {
            (None, _) | (_, None) => Some(lang.t(
                "Выберите стык с уже применённым «Растворением» или обычным графом.",
                "Select a seam with an already applied Dissolve or ordinary graph.",
            )),
            (Some(_), Some(t)) if !matches!(t.kind, TransitionKind::Dissolve | TransitionKind::Graph) => Some(lang.t(
                "Каталог заменяет только «Растворение» или обычный граф.", "Catalog replaces only a Dissolve or an ordinary graph.",
            )),
            (Some(seam), Some(_)) if self.cut.transition_graph(seam.after).is_some_and(|preset| preset.outgoing_hold.is_some()) => Some(lang.t(
                "Сначала снимите маску стоп-кадра A.", "Clear the Hold A mask first.",
            )),
            (Some(seam), Some(_)) if self.cut.motion_transition(seam.after).is_some()
                || self.cut.transition_graph(seam.after).is_some_and(|preset| preset.animation.is_some()) => Some(lang.t(
                "Снимите Twin Drift или анимацию графа. Каталог их не заменяет.", "Remove Twin Drift or graph animation first. The catalog will not replace them.",
            )),
            _ if self.cut.track_locks.is_edit_locked(EditLane::V1) => Some(lang.t("Снимите EDIT LOCK с V1.", "Unlock V1 first.")),
            _ if self.cut.native_v1.is_some() || !matches!(self.cut.base.fps, 24 | 60 | 120) => Some(lang.t(
                "Нужен обычный V1 при 24, 60 или 120 кадр/с.", "Use ordinary V1 at 24, 60, or 120 fps.",
            )),
            _ => None,
        };
        CatalogGate {
            issue,
            duration_ms: found.map(|t| t.duration_ms),
            other_worker: self.transition17.quick.job.is_some()
                || self.transition17.twin.job.is_some()
                || self.progress.is_some(),
        }
    }

    fn transition_catalog_scope(&self) -> Option<CatalogScope> {
        if !self.transition17.open
            || self.transition17.view != LabView::Catalog
            || self.pending.is_some()
            || self.closing
            || self.exiting
            || self.progress.is_some()
            || self.stream.is_some()
            || self.autoplay
            || self.recovery_blocks_editor()
            || self.branch_busy()
        {
            return None;
        }
        let seam = self.transition17.draft.as_ref()?.seam;
        let values = self.transition17.catalog.values?;
        let duration_ms = self
            .cut
            .transitions
            .iter()
            .find(|t| t.after_id == seam)?
            .duration_ms;
        let pair = self
            .cut
            .base
            .clips
            .windows(2)
            .find(|pair| pair[0].id == seam)?;
        Some(CatalogScope {
            stamp: TwinStamp::of(self, seam),
            selection: self.choice,
            paths: [pair[0].media.path.clone(), pair[1].media.path.clone()],
            duration_ms,
            values,
        })
    }

    fn choose_transition_catalog(&mut self, recipe: &'static str) {
        if self.transition17.view != LabView::Catalog {
            return;
        }
        let lang = self.transition17.lang;
        let Some(entry) = get_catalog(recipe) else {
            return;
        };
        let result = entry.preset().and_then(|preset| {
            preset
                .published_value(FEATHER_NODE, PublishedField::RevealFeather)
                .context("Catalog recipe has no published Feather")
        });
        match result {
            Ok(feather) => {
                self.transition17.catalog.invalidate();
                self.transition17.catalog.values = Some(CatalogValues::new(recipe, feather));
                self.transition17.catalog.status = None;
            }
            Err(error) => self.transition17.catalog.status(
                format!(
                    "{}: {error:#}",
                    lang.t("Рецепт недоступен", "Recipe unavailable")
                ),
                true,
            ),
        }
    }

    fn start_transition_catalog(&mut self, ctx: &egui::Context, phase: CatalogWork) {
        let lang = self.transition17.lang;
        if self.transition_catalog_busy()
            || self.transition17.quick.job.is_some()
            || self.transition17.twin.job.is_some()
        {
            return;
        }
        let Some(scope) = self.transition_catalog_scope() else {
            self.transition17.catalog.status(
                lang.t(
                    "Текущий стык недоступен.",
                    "The current seam is unavailable.",
                ),
                true,
            );
            return;
        };
        let before = if phase == CatalogWork::Review {
            self.transition17.catalog.invalidate();
            if let Err(error) = TransitionCatalogDraft::preflight_capture(&self.cut) {
                self.transition17.catalog.status(
                    format!(
                        "{}: {error:#}",
                        lang.t("Каталог недоступен", "Catalog unavailable")
                    ),
                    true,
                );
                return;
            }
            Some(self.cut.clone())
        } else {
            if !self
                .transition17
                .catalog
                .review
                .as_ref()
                .is_some_and(|review| review.scope == scope)
            {
                self.transition17.catalog.status(
                    lang.t(
                        "Сначала проверьте эту копию.",
                        "Review this exact draft first.",
                    ),
                    true,
                );
                return;
            }
            self.transition17.catalog.ready = None;
            None
        };
        let tools = if phase == CatalogWork::Review {
            match self.tools() {
                Ok(tools) => Some(tools),
                Err(error) => {
                    self.transition17.catalog.status(format!("{error:#}"), true);
                    return;
                }
            }
        } else {
            None
        };
        let sources = self
            .transition17
            .catalog
            .review
            .as_ref()
            .map(|review| Arc::clone(&review.sources));
        if let Some(token) = &self.draft_cancel {
            token.store(true, Ordering::Release);
        }
        let gate = self.render_gate.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = Arc::clone(&cancel);
        let work = scope.clone();
        let wake = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.transition17.catalog.status = None;
        match thread::Builder::new()
            .name("kadrs-transition-catalog".into())
            .spawn(move || {
                let result = (|| {
                    if phase == CatalogWork::Apply {
                        let sources = sources.context("Catalog review sources are missing")?;
                        sources.verify(&work.paths, &token)?;
                        return Ok(CatalogReply::ApplyReady);
                    }
                    let before = before.context("Catalog timeline snapshot is missing")?;
                    let tools = tools.context("Catalog renderer is unavailable")?;
                    let draft = TransitionCatalogDraft::new(
                        &before,
                        work.stamp.seam,
                        work.values.recipe,
                        work.values.feather(),
                    )?;
                    let _held = twin_gate(&gate, &token)?;
                    let sources = CatalogSources::read(&work.paths, &token)?;
                    let frame = render_transition_catalog_ab(&tools, &before, &draft, &token)?;
                    sources.verify(&work.paths, &token)?;
                    Ok(CatalogReply::Review {
                        draft,
                        frame,
                        sources: Arc::new(sources),
                    })
                })();
                let _ = tx.send(result);
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.transition17.catalog.job = Some(CatalogJob {
                    scope,
                    phase,
                    cancel,
                    rx,
                });
                ctx.request_repaint_after(Duration::from_millis(100));
            }
            Err(error) => self.transition17.catalog.status(
                format!(
                    "{}: {error}",
                    lang.t("Проверка не запущена", "Could not start the review")
                ),
                true,
            ),
        }
    }

    pub(super) fn transition_catalog_busy(&self) -> bool {
        self.transition17.catalog.job.is_some()
            || self.transition17.hold.job.is_some()
            || self.transition17.wires.busy()
            || self.transition17.inspect.busy()
            || self.transition17.beat.busy()
    }

    pub(super) fn transition_catalog_abort(&mut self) {
        if self.transition_catalog_busy()
            || self.transition17.wires.active()
            || self.transition17.inspect.active()
            || matches!(self.transition17.view, LabView::Catalog | LabView::Hold | LabView::Beat)
        {
            self.transition17.beat.retire();
            self.transition17.inspect.discard();
            self.transition17.catalog.discard();
            self.transition17.hold.invalidate();
            self.transition17.wires.discard();
            self.transition17.open = false;
            self.transition17.draft = None;
        }
    }

    pub(super) fn transition_catalog_tick(&mut self, ctx: &egui::Context) {
        self.tick_transition_hold(ctx);
        self.tick_transition_wire_review(ctx);
        self.tick_transition_node_inspection(ctx);
        self.tick_beat_phase(ctx);
        if self.transition17.catalog.job.is_none() && self.transition17.catalog.review.is_none() {
            return;
        }
        let current = self.transition_catalog_scope();
        let catalog = &self.transition17.catalog;
        let stale = catalog
            .review
            .as_ref()
            .is_some_and(|review| current.as_ref() != Some(&review.scope))
            || catalog.job.as_ref().is_some_and(|job| {
                !job.cancel.load(Ordering::Acquire) && current.as_ref() != Some(&job.scope)
            });
        if stale {
            let lang = self.transition17.lang;
            self.transition17.catalog.invalidate();
            self.transition17.catalog.status(
                lang.t(
                    "Стык или проект изменился. Проверьте рецепт заново.",
                    "The seam or project changed. Review the recipe again.",
                ),
                true,
            );
        }
        let result =
            self.transition17
                .catalog
                .job
                .as_ref()
                .and_then(|job| match job.rx.try_recv() {
                    Ok(result) => Some(result),
                    Err(mpsc::TryRecvError::Disconnected) => Some(Err(anyhow::anyhow!(
                        "Catalog worker ended without a result"
                    ))),
                    Err(mpsc::TryRecvError::Empty) => None,
                });
        if let Some(result) = result {
            let Some(job) = self.transition17.catalog.job.take() else {
                return;
            };
            if job.cancel.load(Ordering::Acquire) || current.as_ref() != Some(&job.scope) {
                return;
            }
            let lang = self.transition17.lang;
            match result {
                Ok(CatalogReply::Review {
                    draft,
                    frame,
                    sources,
                }) if job.phase == CatalogWork::Review => match catalog_textures(ctx, &frame) {
                    Ok(frame) => {
                        self.transition17.catalog.review = Some(CatalogReview {
                            scope: job.scope,
                            draft,
                            frame,
                            sources,
                        });
                    }
                    Err(error) => self.transition17.catalog.status(format!("{error:#}"), true),
                },
                Ok(CatalogReply::ApplyReady) if job.phase == CatalogWork::Apply => {
                    self.transition17.catalog.ready = Some(job.scope);
                }
                Ok(_) => self.transition17.catalog.status(
                    lang.t("Получен неверный результат.", "Unexpected review result."),
                    true,
                ),
                Err(error) => {
                    self.transition17.catalog.invalidate();
                    self.transition17.catalog.status(
                        format!(
                            "{}: {error:#}",
                            lang.t("Проверка не завершена", "Review did not finish")
                        ),
                        true,
                    );
                }
            }
        }
        if self.transition17.catalog.job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn publish_transition_catalog(&mut self, ctx: &egui::Context) {
        // Selection, editing or Close later in the UI pass wins over an async reply.
        let current = self.transition_catalog_scope();
        let Some(ready) = self.transition17.catalog.ready.take() else {
            return;
        };
        let Some(review) = self.transition17.catalog.review.take() else {
            return;
        };
        let lang = self.transition17.lang;
        if current.as_ref() != Some(&ready)
            || review.scope != ready
            || review.draft.seam() != ready.stamp.seam
            || review.draft.duration_ms() != ready.duration_ms
        {
            self.transition17.catalog.status(
                lang.t(
                    "Рецепт устарел. Проверьте его снова.",
                    "The recipe is stale. Review it again.",
                ),
                true,
            );
            return;
        }
        if let Err(error) = review.sources.quick(&ready.paths) {
            self.transition17.catalog.status(
                format!(
                    "{}: {error:#}",
                    lang.t(
                        "Оригинал изменился после проверки",
                        "An original changed after the review"
                    )
                ),
                true,
            );
            return;
        }
        if self.mutate(|cut| review.draft.apply(cut)).is_none() {
            self.transition17.catalog.status(self.note.0.clone(), true);
            return;
        }
        if let Some(seam) = seam_list(&self.cut)
            .into_iter()
            .find(|s| s.after == ready.stamp.seam)
        {
            self.transition_lab_pick(&seam);
        }
        self.transition17.view = LabView::Graph;
        self.sync_edit();
        let message = lang.t(
            "Переход из каталога применён. Перекрытие и звук без изменений. Отмена после закрытия: Ctrl+Z.",
            "Catalog transition applied. Overlap and audio are unchanged. Undo after closing: Ctrl+Z.",
        );
        self.transition17.status(message, false);
        self.note(message);
        ctx.request_repaint();
    }

    fn transition_lab_load_twin(&mut self, seam: u64) {
        let origin = TwinStamp::of(self, seam);
        self.transition17
            .twin
            .set(self.cut.motion_transition(seam).cloned(), origin);
    }

    fn transition_twin_saved_graph(&self) -> bool {
        self.transition17.draft.as_ref().is_some_and(|draft| {
            draft.is_saved()
                && self
                    .cut
                    .transitions
                    .iter()
                    .find(|t| t.after_id == draft.seam)
                    == draft.original_transition.as_ref()
                && self.cut.transition_graph(draft.seam) == draft.original_preset.as_ref()
        })
    }

    fn transition_twin_availability(&self) -> TwinAvailability {
        let lang = self.transition17.lang;
        let seam = self.transition17.draft.as_ref().map(|draft| draft.seam);
        let saved = self.transition_twin_saved_graph();
        let installed = seam.is_some_and(|id| self.cut.motion_transition(id).is_some());
        let unlocked = !self.cut.track_locks.is_edit_locked(EditLane::V1);
        let exporter_busy = self.progress.is_some();
        let mut issue = None;
        if seam.is_some_and(|id| {
            self.cut
                .transition_graph(id)
                .is_some_and(|p| p.outgoing_hold.is_some())
        }) || self
            .transition17
            .draft
            .as_ref()
            .is_some_and(|d| d.preset.outgoing_hold.is_some())
        {
            issue = Some(
                lang.t(
                    "Сначала снимите маску стоп-кадра A.",
                    "Clear the Hold A mask first.",
                )
                .into(),
            );
        } else if self
            .transition17
            .draft
            .as_ref()
            .is_some_and(|draft| draft.preset.graph.has_weight_combine())
        {
            issue = Some(lang.t(
                "Twin Drift не работает с двумя масками. Сначала примените граф без узла «Две маски».",
                "Twin Drift is unavailable with two masks. Apply a graph without Two masks first.",
            ).into());
        } else if self.transition17.draft.as_ref().is_some_and(|draft| {
            draft.preset.animation.is_some() && !is_twin_mix_curve(&draft.preset)
        }) {
            issue = Some(lang.t(
                "Twin Drift работает только с прямой кривой Mix A/B. Этот параметр пока не поддерживается.",
                "Twin Drift only supports a direct A/B Mix curve. This animated parameter is not supported.",
            ).into());
        } else if !saved {
            issue = Some(lang.t(
                "Сначала примените обычный граф на этом стыке. Twin Drift не вставляет и не меняет длину перехода.",
                "Apply an ordinary graph on this seam first. Twin Drift does not create or retime transitions."
            ).into());
        } else if !unlocked {
            issue = Some(
                lang.t(
                    "Снимите EDIT LOCK с V1 для правки.",
                    "Unlock V1 to make changes.",
                )
                .into(),
            );
        } else if let Some(id) = seam {
            if let Err(error) = review_pair(&self.cut, id) {
                issue = Some(format!(
                    "{}: {error:#}",
                    lang.t("Этот стык недоступен", "This seam is ineligible")
                ));
            }
        }
        let structural_stale = self
            .transition17
            .twin
            .working
            .as_ref()
            .zip(seam)
            .is_some_and(|(motion, id)| !motion.matches_timeline(&self.cut, id));
        let changed = self.transition17.twin.working.as_ref()
            != seam.and_then(|id| self.cut.motion_transition(id));
        TwinAvailability {
            issue,
            installed,
            structural_stale,
            changed,
            exporter_busy,
            can_clear: saved && unlocked && !exporter_busy && installed,
        }
    }

    fn start_transition_twin(&mut self, ctx: &egui::Context, work: TwinWork) {
        let lang = self.transition17.lang;
        if self.transition17.motion_preview_busy() {
            return;
        }
        let Some(seam) = self.transition17.draft.as_ref().map(|draft| draft.seam) else {
            return;
        };
        let available = self.transition_twin_availability();
        if let Some(issue) = available.issue {
            self.transition17.twin.status(issue, true);
            return;
        }
        if available.exporter_busy {
            self.transition17.twin.status(
                lang.t(
                    "Дождитесь окончания экспорта.",
                    "Wait for export to finish.",
                ),
                true,
            );
            return;
        }

        let checked = self
            .transition17
            .twin
            .origin
            .as_ref()
            .is_some_and(|origin| origin.matches(self));
        let mut candidate = None;
        if work != TwinWork::Analyze {
            if !checked || available.structural_stale {
                self.transition17.twin.status(
                    lang.t(
                        "Стык изменился. Измерьте обе стороны заново.",
                        "The seam changed. Measure both sides again.",
                    ),
                    true,
                );
                return;
            }
            candidate = self.transition17.twin.working.clone();
            if candidate.is_none() {
                return;
            }
        }
        if work == TwinWork::VerifyApply
            && (!self.transition17.twin.has_review() || !available.changed)
        {
            self.transition17.twin.status(
                lang.t(
                    "Сначала проверьте кадр A/B текущего черновика.",
                    "Review the current draft's A/B frame first.",
                ),
                true,
            );
            return;
        }
        // Clone the real authored operation, never edit the live seam during Analyse or Review.
        let current = self.cut.clone();
        let tools = match self.tools() {
            Ok(tools) => tools,
            Err(error) => {
                self.transition17.twin.status(format!("{error:#}"), true);
                return;
            }
        };
        if work != TwinWork::VerifyApply {
            self.transition17.twin.reviewed = None;
        }
        if let Some(cancel) = &self.draft_cancel {
            cancel.store(true, Ordering::Release);
        }
        let stamp = TwinStamp::of(self, seam);
        let gate = self.render_gate.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = cancel.clone();
        let wake = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.transition17.twin.status = None;
        match thread::Builder::new()
            .name("kadrs-twin-drift".into())
            .spawn(move || {
                let outcome = (|| {
                    let _held = twin_gate(&gate, &token)?;
                    match work {
                        TwinWork::Analyze => Ok(TwinOutcome::Fit(analyze_motion_transition(
                            &tools, &current, seam, &token,
                        )?)),
                        TwinWork::Compare => {
                            let candidate =
                                candidate.context("Missing reviewed Twin Drift draft")?;
                            let originals = if current
                                .transition_graph(seam)
                                .is_some_and(is_twin_mix_curve)
                            {
                                let pair = review_pair(&current, seam)?;
                                Some(Arc::new(PairedReviewSources::capture(&pair.a.media.path, &pair.b.media.path)?))
                            } else {
                                None
                            };
                            let mut before = current;
                            before.set_motion_transition(seam, None)?;
                            let mut after = before.clone();
                            after.set_motion_transition(seam, Some(candidate.clone()))?;
                            let frame =
                                render_motion_transition_ab(&tools, &before, &after, seam, &token)?;
                            if let Some(originals) = &originals {
                                originals.revalidate()?;
                            }
                            Ok(TwinOutcome::Pair { candidate, frame, originals })
                        }
                        TwinWork::VerifyApply => {
                            let candidate =
                                candidate.context("Missing reviewed Twin Drift draft")?;
                            let pair = review_pair(&current, seam)?;
                            anyhow::ensure!(
                                candidate.matches_timeline(&current, seam)
                                    && candidate.sources_match(&pair),
                                "Source files or seam no longer match this Twin Drift review"
                            );
                            anyhow::ensure!(!token.load(Ordering::Acquire), "Twin Drift cancelled");
                            Ok(TwinOutcome::Verified(candidate))
                        }
                    }
                })();
                let _ = tx.send(outcome);
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.transition17.twin.job = Some(TwinJob {
                    stamp,
                    cancel,
                    rx,
                    work,
                })
            }
            Err(error) => self.transition17.twin.status(
                format!(
                    "{}: {error}",
                    lang.t("Не удалось запустить задачу", "Could not start task")
                ),
                true,
            ),
        }
    }

    fn poll_transition_twin(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.transition17.twin.job else {
            return;
        };
        let result = match job.rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(90));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Twin Drift task stopped unexpectedly"))
            }
        };
        let job = self
            .transition17
            .twin
            .job
            .take()
            .expect("polled Twin Drift job");
        if !self.transition17.open
            || !job.stamp.matches(self)
            || !self.transition_twin_saved_graph()
        {
            return;
        }
        let lang = self.transition17.lang;
        if job.cancel.load(Ordering::Acquire) {
            self.transition17.twin.status(
                lang.t(
                    "Задача отменена. Монтаж не изменён.",
                    "Task cancelled. The edit is unchanged.",
                ),
                false,
            );
            return;
        }
        match result {
            Ok(TwinOutcome::Fit(working)) => {
                self.transition17.twin.set(Some(working), job.stamp);
                self.transition17.twin.status(
                    lang.t(
                        "Обе стороны измерены. Проверьте результат кадром A/B.",
                        "Both sides measured. Review the result with an A/B frame.",
                    ),
                    false,
                );
            }
            Ok(TwinOutcome::Pair { candidate, frame, originals }) => {
                if self.transition17.twin.working.as_ref() != Some(&candidate) {
                    return;
                }
                match twin_textures(ctx, candidate, frame) {
                    Ok(mut frame) => {
                        frame.originals = originals;
                        self.transition17.twin.reviewed = Some(frame);
                    }
                    Err(error) => self.transition17.twin.status(format!("{error:#}"), true),
                }
            }
            Ok(TwinOutcome::Verified(candidate)) => {
                if self.transition17.twin.has_review()
                    && self.transition17.twin.working.as_ref() == Some(&candidate)
                {
                    self.commit_transition_twin(Some(candidate));
                }
            }
            Err(error) => {
                self.transition17.twin.reviewed = None;
                self.transition17.twin.status(
                    format!(
                        "{}: {error:#}",
                        lang.t(
                            "Twin Drift не готов; монтаж не изменён",
                            "Twin Drift is not ready; the edit is unchanged"
                        )
                    ),
                    true,
                );
            }
        }
    }

    fn commit_transition_twin(&mut self, working: Option<MotionTransition>) {
        let lang = self.transition17.lang;
        let available = self.transition_twin_availability();
        let Some(seam) = self.transition17.draft.as_ref().map(|draft| draft.seam) else {
            return;
        };
        let remove = working.is_none();
        let admissible = if remove {
            available.can_clear
        } else {
            available.issue.is_none()
                && !available.exporter_busy
                && !available.structural_stale
                && self.transition17.twin.has_review()
        };
        if !admissible || self.transition17.twin.job.is_some() {
            self.transition17.twin.status(
                lang.t(
                    "Стык больше не готов к изменению.",
                    "The seam is no longer ready for this edit.",
                ),
                true,
            );
            return;
        }
        let paired_edit = self.cut.transition_graph(seam).is_some_and(is_twin_mix_curve);
        let reviewed_originals = if paired_edit && !remove {
            let Some(originals) = self.transition17.twin.reviewed.as_ref()
                .and_then(|review| review.originals.clone())
            else {
                self.transition17.twin.status(
                    "Не найдена проверка исходников Mix с Twin Drift. Повторите A/B.",
                    true,
                );
                return;
            };
            Some(originals)
        } else {
            None
        };
        let edit = |cut: &mut Timeline| cut.set_motion_transition(seam, working);
        let committed = if paired_edit {
            let applied = self.commit_exact_paired_transition(edit, reviewed_originals.as_deref());
            if !applied {
                self.transition17.twin.reviewed = None;
                self.transition17.twin.status(self.note.0.clone(), true);
            }
            applied
        } else {
            self.mutate(edit).is_some()
        };
        if committed {
            self.transition_lab_load_twin(seam);
            let message = if remove {
                lang.t(
                    "Twin Drift убран. Обычный граф остался.",
                    "Twin Drift cleared. The ordinary graph remains.",
                )
            } else {
                lang.t(
                    "Twin Drift применён. Стык и звук не передвинуты.",
                    "Twin Drift applied. The seam and audio timing are unchanged.",
                )
            };
            self.transition17.twin.status(message, false);
            self.note(message);
        } else {
            self.transition17.twin.reviewed = None;
            self.transition17.twin.status(self.note.0.clone(), true);
        }
    }

    /// The new paired authoring routes are single-field transactions
    /// validated by the model. Do not repair unrelated dormant tracks/FX
    /// during the user’s one atomic Apply/Undo.
    fn commit_exact_paired_transition(
        &mut self,
        edit: impl FnOnce(&mut Timeline) -> Result<()>,
        reviewed_originals: Option<&PairedReviewSources>,
    ) -> bool {
        let mut candidate = self.cut.clone();
        let checked = edit(&mut candidate).and_then(|()| -> Result<()> {
            candidate.validate()?;
            authorize_edit(&self.cut, &candidate)?;
            if let Some(reviewed) = reviewed_originals {
                reviewed.revalidate()?;
            }
            Ok(())
        });
        if let Err(error) = checked {
            self.err(format!("{error:#}"));
            return false;
        }
        if self.cut != candidate {
            let previous = std::mem::replace(&mut self.cut, candidate);
            push(&mut self.history, previous);
            self.redo.clear();
            self.invalidate();
        }
        true
    }

    fn has_current_twin_mix_review(&self) -> bool {
        self.transition17
            .quick
            .review
            .as_ref()
            .is_some_and(|review| {
                matches!(
                    review.scope.comparison,
                    QuickCompare::Curve(
                        Knob {
                            field: PublishedField::ConstantValue,
                            ..
                        },
                        _
                    )
                ) && review.originals.is_some() && review.scope.matches(self)
            })
    }

    fn quick_view(&self, seam: Option<&Seam>) -> QuickView {
        let idle = !self.transition17.motion_preview_busy() && self.progress.is_none();
        let unlocked = !self.cut.track_locks.is_edit_locked(EditLane::V1);
        let Some(draft) = self.transition17.draft.as_ref() else {
            return QuickView {
                comparison: None,
                can_apply: false,
                needs_twin_mix_review: false,
                other_worker: !idle,
                twin_installed: false,
            };
        };
        let current = self
            .cut
            .transitions
            .iter()
            .find(|t| t.after_id == draft.seam)
            == draft.original_transition.as_ref()
            && self.cut.transition_graph(draft.seam) == draft.original_preset.as_ref();
        let twin_installed = self.cut.motion_transition(draft.seam).is_some();
        let valid = seam.is_some_and(|seam| (seam.min..=seam.max).contains(&draft.duration_ms))
            && draft.preset.validate().is_ok()
            && !draft.has_hold()
            && current
            && unlocked
            && idle
            && (!twin_installed || supports_twin_drift_graph(&draft.preset));
        let needs_twin_mix_review =
            requires_twin_mix_review(draft, twin_installed) && !self.has_current_twin_mix_review();
        QuickView {
            comparison: valid
                .then(|| quick_comparison(draft, self.transition17.quick.review_at))
                .flatten(),
            can_apply: valid && !draft.is_saved() && !needs_twin_mix_review,
            needs_twin_mix_review,
            other_worker: !idle && self.transition17.quick.job.is_none(),
            twin_installed,
        }
    }

    fn publish_draft_knob(&mut self, knob: Knob) {
        let lang = self.transition17.lang;
        let Some(draft) = &mut self.transition17.draft else {
            return;
        };
        match draft.preset.publish_parameter(PublishedParameter {
            node: knob.node,
            field: knob.field,
            label: format!("{} #{}", knob_field_name(knob.field, lang), knob.node.0),
        }) {
            Ok(()) => {
                self.transition17.quick.discard();
                self.transition17.view = LabView::Quick;
                self.transition17.quick.notice(
                    lang.t(
                        "Параметр опубликован в черновике. Измените имя или примените переход.",
                        "Parameter exposed in the draft. Rename it or apply the transition.",
                    ),
                    false,
                );
            }
            Err(error) => self.transition17.status(format!("{error:#}"), true),
        }
    }

    fn reset_quick_draft(&mut self) {
        let Some(seam) = self.transition17.draft.as_ref().map(|draft| draft.seam) else {
            return;
        };
        let fallback = seam_list(&self.cut)
            .into_iter()
            .find(|s| s.after == seam)
            .map_or(500, |s| 500_u64.clamp(s.min, s.max));
        if let Some(draft) = self.transition17.draft.as_mut() {
            draft.preset = draft
                .original_preset
                .clone()
                .unwrap_or_else(TransitionPreset::sweep);
            draft.duration_ms = draft
                .original_transition
                .as_ref()
                .map_or(fallback, |t| t.duration_ms);
            self.transition17.selected = preferred_node(&draft.preset.graph);
        }
        let lang = self.transition17.lang;
        self.transition17.quick.discard();
        self.transition17.quick.notice(
            lang.t(
                "Черновик отклонён. Монтаж не изменён.",
                "Draft discarded. The edit is unchanged.",
            ),
            false,
        );
    }

    fn start_quick_review(&mut self, ctx: &egui::Context) {
        let lang = self.transition17.lang;
        let Some(draft) = self.transition17.draft.as_ref() else {
            return;
        };
        let seam = draft.seam;
        let Some(comparison) = self
            .quick_view(seam_list(&self.cut).iter().find(|s| s.after == seam))
            .comparison
        else {
            return;
        };
        let mut clips = self
            .cut
            .base
            .clips
            .iter()
            .skip_while(|clip| clip.id != seam);
        let (Some(a), Some(b)) = (clips.next(), clips.next()) else {
            return;
        };
        let paths = [a.media.path.clone(), b.media.path.clone()];
        let tools = match self.tools() {
            Ok(tools) => tools,
            Err(error) => {
                self.transition17.quick.notice(format!("{error:#}"), true);
                return;
            }
        };
        let scope = QuickScope {
            stamp: TwinStamp::of(self, seam),
            candidate: draft.preset.clone(),
            duration_ms: draft.duration_ms,
            comparison,
        };
        let paired_edit = requires_twin_mix_review(draft, self.cut.motion_transition(seam).is_some());
        let before = self.cut.clone();
        let candidate = scope.candidate.clone();
        let duration = scope.duration_ms;
        self.stop();
        if let Some(cancel) = &self.draft_cancel {
            cancel.store(true, Ordering::Release);
        }
        let gate = self.render_gate.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.transition17.quick.invalidate();
        self.transition17.quick.notice = None;
        match thread::Builder::new()
            .name("kadrs-quick-parameter".into())
            .spawn(move || {
                let result = (|| {
                    let _held = twin_gate(&gate, &token)?;
                    let [a, b] = paths;
                    let originals = paired_edit
                        .then(|| PairedReviewSources::capture(&a, &b).map(Arc::new))
                        .transpose()?;
                    let seals = [SourceStamp::read(&a)?, SourceStamp::read(&b)?];
                    let mut after = before.clone();
                    after.set_transition_graph(seam, duration, candidate)?;
                    let frame = match comparison {
                        QuickCompare::Scalar(knob) => render_transition_parameter_ab(
                            &tools, &before, &after, seam, knob.node, knob.field, &token,
                        ),
                        QuickCompare::Curve(knob, at) => render_transition_curve_ab(
                            &tools, &before, &after, seam, knob.node, knob.field, at, &token,
                        ),
                    }?;
                    anyhow::ensure!(
                        !token.load(Ordering::Acquire),
                        "Quick parameter review cancelled"
                    );
                    anyhow::ensure!(
                        [SourceStamp::read(&a)?, SourceStamp::read(&b)?] == seals,
                        "An original changed during the quick parameter review"
                    );
                    if let Some(originals) = &originals {
                        originals.revalidate()?;
                    }
                    Ok((frame, originals))
                })();
                let _ = tx.send(result);
                wake.request_repaint();
            }) {
            Ok(_) => self.transition17.quick.job = Some(QuickJob { scope, cancel, rx }),
            Err(error) => self.transition17.quick.notice(
                format!(
                    "{}: {error}",
                    lang.t("Кадр A/B не запущен", "A/B could not start")
                ),
                true,
            ),
        }
    }

    fn poll_quick_review(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.transition17.quick.job else {
            return;
        };
        let result = match job.rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Preview worker ended without a frame"))
            }
        };
        let job = self
            .transition17
            .quick
            .job
            .take()
            .expect("polled Quick review");
        if !self.transition17.open
            || self.transition17.view != LabView::Quick
            || !job.scope.matches(self)
        {
            return;
        }
        let lang = self.transition17.lang;
        if job.cancel.load(Ordering::Acquire) {
            self.transition17.quick.notice(
                lang.t(
                    "Сравнение отменено. Монтаж не изменён.",
                    "Comparison cancelled. The edit is unchanged.",
                ),
                false,
            );
            return;
        }
        let requires_review = self.transition17.draft.as_ref().is_some_and(|draft| {
            requires_twin_mix_review(draft, self.cut.motion_transition(draft.seam).is_some())
        });
        match result.and_then(|(frame, originals)| {
            let mut review = quick_textures(ctx, job.scope, frame)?;
            review.originals = originals;
            Ok(review)
        }) {
            Ok(review) => self.transition17.quick.review = Some(review),
            Err(error) => self.transition17.quick.notice(
                format!(
                    "{}: {error:#}",
                    if requires_review {
                        lang.t(
                            "Кадр A/B не готов; без него связку Mix и Twin Drift применить нельзя",
                            "A/B was unavailable; review is required for Mix with Twin Drift",
                        )
                    } else {
                        lang.t(
                            "Кадр A/B не готов; черновик можно применить отдельно",
                            "A/B was unavailable; you can apply the draft separately",
                        )
                    }
                ),
                true,
            ),
        }
    }

    fn transition_lab_load_path(&mut self, path: &Path) {
        let lang = self.transition17.lang;
        match TransitionPreset::load(path) {
            Ok(preset) => {
                self.transition17.inspect.discard();
                self.transition17.wires.discard();
                self.transition17.quick.discard();
                if let Some(draft) = &mut self.transition17.draft {
                    let hold = preset.outgoing_hold;
                    self.transition17.selected = preferred_node(&preset.graph);
                    draft.preset = preset;
                    self.transition17.hold.load(hold);
                    if hold.is_some() {
                        self.transition17.view = LabView::Hold;
                        self.transition17.hold.status(lang.t(
                            "Пресет открыт как черновик. Сначала проверьте эту маску на сохранённом базовом графе.",
                            "The preset is a draft. Review this mask on the saved baseline graph first.",
                        ), false);
                    }
                    self.transition17.status(
                        lang.t(
                            "Пресет открыт в черновике. Проект не изменён.",
                            "Preset loaded into the draft. The project is unchanged.",
                        ),
                        false,
                    );
                }
            }
            Err(error) => self.transition17.status(
                format!(
                    "{}: {error:#}",
                    lang.t("Не удалось открыть пресет", "Could not open preset")
                ),
                true,
            ),
        }
    }

    fn transition_lab_save_path(&mut self, path: &Path) {
        let lang = self.transition17.lang;
        let Some(draft) = &self.transition17.draft else {
            return;
        };
        match draft.preset.save_new(path) {
            Ok(()) => self.transition17.status(
                lang.t(
                    "Пресет сохранён. Проект не изменён.",
                    "Preset saved. The project is unchanged.",
                ),
                false,
            ),
            Err(error) => self.transition17.status(
                format!(
                    "{}: {error:#}",
                    lang.t("Не удалось сохранить пресет", "Could not save preset")
                ),
                true,
            ),
        }
    }
}

fn twin_gate<'a>(
    gate: &'a Mutex<()>,
    cancel: &AtomicBool,
) -> Result<std::sync::MutexGuard<'a, ()>> {
    loop {
        anyhow::ensure!(!cancel.load(Ordering::Acquire), "Twin Drift cancelled");
        match gate.try_lock() {
            Ok(held) => return Ok(held),
            Err(std::sync::TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(12)),
            Err(std::sync::TryLockError::Poisoned(_)) => bail!("Shared renderer unavailable"),
        }
    }
}

fn twin_textures(
    ctx: &egui::Context,
    candidate: MotionTransition,
    frame: ImpactAbFrame,
) -> Result<TwinFrame> {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let expected = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(4))
        .context("Invalid Twin Drift frame size")?;
    anyhow::ensure!(
        w > 0 && h > 0 && frame.before.len() == expected && frame.after.len() == expected,
        "Incomplete Twin Drift RGB frame"
    );
    let load = |name, rgba| {
        ctx.load_texture(
            name,
            egui::ColorImage::from_rgba_unmultiplied([w, h], rgba),
            egui::TextureOptions::LINEAR,
        )
    };
    Ok(TwinFrame {
        candidate,
        originals: None,
        frame: frame.frame,
        fps: frame.fps,
        before: load("Twin Drift / Graph", &frame.before),
        after: load("Twin Drift / Draft", &frame.after),
    })
}

fn quick_textures(
    ctx: &egui::Context,
    scope: QuickScope,
    frame: ImpactAbFrame,
) -> Result<QuickReview> {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let count = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(4))
        .context("Invalid A/B extent")?;
    anyhow::ensure!(
        w > 0 && h > 0 && frame.before.len() == count && frame.after.len() == count,
        "Incomplete quick parameter A/B frame"
    );
    let make = |name, values| {
        ctx.load_texture(
            name,
            egui::ColorImage::from_rgba_unmultiplied([w, h], values),
            egui::TextureOptions::LINEAR,
        )
    };
    Ok(QuickReview {
        scope,
        originals: None,
        before: make("Quick / current", &frame.before),
        after: make("Quick / draft", &frame.after),
        frame: frame.frame,
        fps: frame.fps,
    })
}

fn graph_knob_value(graph: &TransitionGraph, knob: Knob) -> Option<f32> {
    let node = graph.nodes.iter().find(|node| node.id == knob.node)?;
    match (node.kind, knob.field) {
        (GraphNodeKind::Constant { value }, PublishedField::ConstantValue) => Some(value),
        (GraphNodeKind::Reveal { feather, .. }, PublishedField::RevealFeather) => Some(feather),
        _ => None,
    }
}

fn knob_field_name(field: PublishedField, lang: Language) -> &'static str {
    match field {
        PublishedField::ConstantValue => lang.t("Постоянный вес", "Constant weight"),
        PublishedField::RevealFeather => lang.t("Растушёвка", "Feather"),
    }
}

fn comparable_knob(draft: &Draft) -> Option<Knob> {
    let saved = draft.original_preset.as_ref()?;
    let transition = draft.original_transition.as_ref()?;
    if transition.kind != TransitionKind::Graph || transition.duration_ms != draft.duration_ms {
        return None;
    }
    for parameter in &saved.published {
        let knob = Knob {
            node: parameter.node,
            field: parameter.field,
        };
        if curve_keys(saved, knob).is_some() {
            // That scalar is retained as the base but is not sampled in the animated overlap.
            continue;
        }
        let Some(value) = draft.preset.published_value(knob.node, knob.field) else {
            continue;
        };
        if saved.published_value(knob.node, knob.field) == Some(value) {
            continue;
        }
        let mut candidate = saved.clone();
        if candidate
            .set_published_value(knob.node, knob.field, value)
            .is_ok()
            && candidate == draft.preset
        {
            return Some(knob);
        }
    }
    None
}

fn curve_keys(preset: &TransitionPreset, knob: Knob) -> Option<&[PublishedCurveKey]> {
    let curve = preset.animation.as_ref()?;
    (curve.node == knob.node && curve.field == knob.field).then_some(curve.keys.as_slice())
}

fn comparable_curve(draft: &Draft) -> Option<Knob> {
    let saved = draft.original_preset.as_ref()?;
    let t = draft.original_transition.as_ref()?;
    if t.kind != TransitionKind::Graph || t.duration_ms != draft.duration_ms {
        return None;
    }
    let curve = draft
        .preset
        .animation
        .as_ref()
        .or(saved.animation.as_ref())?;
    let knob = Knob {
        node: curve.node,
        field: curve.field,
    };
    let before = curve_keys(saved, knob);
    let after = curve_keys(&draft.preset, knob);
    if before == after || saved.published_value(knob.node, knob.field).is_none() {
        return None;
    }
    let mut exact = saved.clone();
    if exact
        .set_published_animation(knob.node, knob.field, after.map(|keys| keys.to_vec()))
        .is_ok()
        && exact == draft.preset
    {
        Some(knob)
    } else {
        None
    }
}

fn quick_comparison(draft: &Draft, at: u16) -> Option<QuickCompare> {
    comparable_curve(draft)
        .map(|knob| QuickCompare::Curve(knob, at))
        .or_else(|| comparable_knob(draft).map(QuickCompare::Scalar))
}

fn curve_upper(field: PublishedField) -> f32 {
    match field {
        PublishedField::ConstantValue => 1.0,
        PublishedField::RevealFeather => 0.25,
    }
}

fn starter_curve(field: PublishedField) -> Vec<PublishedCurveKey> {
    let keys = match field {
        PublishedField::ConstantValue => [(0, 0.0), (500, 0.5), (1000, 1.0)],
        PublishedField::RevealFeather => [(0, 0.0), (500, 0.18), (1000, 0.0)],
    };
    keys.into_iter()
        .map(|(at_permille, value)| PublishedCurveKey { at_permille, value })
        .collect()
}

fn insert_curve_key(keys: &mut Vec<PublishedCurveKey>) -> bool {
    if keys.len() >= MAX_PUBLISHED_CURVE_KEYS {
        return false;
    }
    let Some((index, [a, b])) = keys
        .windows(2)
        .enumerate()
        .filter_map(|(index, keys)| {
            let [a, b] = keys else {
                return None;
            };
            (b.at_permille.saturating_sub(a.at_permille) > 1).then_some((index, [*a, *b]))
        })
        // Deterministically use the earliest of equally wide gaps.
        .max_by_key(|(index, [a, b])| (b.at_permille - a.at_permille, std::cmp::Reverse(*index)))
    else {
        return false;
    };
    let time = a.at_permille + (b.at_permille - a.at_permille) / 2;
    let fraction = f64::from(time - a.at_permille) / f64::from(b.at_permille - a.at_permille);
    let value = f64::from(a.value) + (f64::from(b.value) - f64::from(a.value)) * fraction;
    keys.insert(
        index + 1,
        PublishedCurveKey {
            at_permille: time,
            value: value as f32,
        },
    );
    true
}

fn exact_permille(ui: &mut egui::Ui, value: &mut u16, min: u16, max: u16) -> bool {
    let mut next = *value;
    let response = ui.add(
        egui::DragValue::new(&mut next)
            .range(min..=max)
            .clamp_existing_to_range(false)
            .speed(1),
    );
    if response.changed() && (min..=max).contains(&next) && next != *value {
        *value = next;
        true
    } else {
        false
    }
}

fn paint_curve(
    ui: &mut egui::Ui,
    keys: &[PublishedCurveKey],
    at: u16,
    field: PublishedField,
    lang: Language,
) {
    let upper = curve_upper(field);
    ui.horizontal_wrapped(|ui| {
        ui.weak(match field {
            PublishedField::ConstantValue => lang.t(
                "Линейно между ключами · доля B 0..1",
                "Linear between keys · B weight 0..1",
            ),
            PublishedField::RevealFeather => {
                lang.t("Линейно · растушёвка 0..0.25", "Linear · feather 0..0.25")
            }
        });
        ui.weak(lang.t(
            "Пункт наблюдения отмечен линией",
            "Line marks the requested review time",
        ));
    });
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(1.0), 66.0),
        egui::Sense::hover(),
    );
    let canvas = rect.shrink2(egui::vec2(7.0, 6.0));
    let paint = ui.painter_at(rect);
    paint.rect_filled(rect, 4.0, design::BACKGROUND);
    if !canvas.is_positive() {
        return;
    }
    let pos = |time: u16, value: f32| {
        egui::pos2(
            egui::lerp(canvas.x_range(), f32::from(time) / 1000.0),
            egui::lerp(canvas.y_range(), 1.0 - value / upper),
        )
    };
    for tick in [0_u16, 250, 500, 750, 1000] {
        paint.line_segment(
            [pos(tick, 0.0), pos(tick, upper)],
            Stroke::new(1.0_f32, design::LINE),
        );
    }
    paint.line_segment(
        [pos(0, upper / 2.0), pos(1000, upper / 2.0)],
        Stroke::new(1.0_f32, design::LINE),
    );
    paint.line_segment([pos(at, 0.0), pos(at, upper)], Stroke::new(1.0_f32, MUTE));
    for keys in keys.windows(2) {
        let [a, b] = keys else {
            continue;
        };
        paint.line_segment(
            [pos(a.at_permille, a.value), pos(b.at_permille, b.value)],
            Stroke::new(2.0_f32, design::MINT),
        );
    }
    for key in keys {
        paint.circle_filled(pos(key.at_permille, key.value), 3.0, design::MINT);
    }
}

fn requires_twin_mix_review(draft: &Draft, twin_installed: bool) -> bool {
    twin_installed && !draft.is_saved() && is_twin_mix_curve(&draft.preset)
}

fn curve_issue(
    preset: &TransitionPreset,
    knob: Knob,
    twin_installed: bool,
    lang: Language,
) -> Option<&'static str> {
    if preset.graph.has_weight_combine() {
        Some(lang.t(
            "В графе «Две маски» можно менять статические параметры, но не анимировать их.",
            "Two-masks graphs support static parameters, not animation.",
        ))
    } else if preset.animation.is_some() && curve_keys(preset, knob).is_none() {
        Some(lang.t(
            "В этом графе уже есть другая кривая. Сначала уберите её.",
            "This graph already has another curve. Remove it first.",
        ))
    } else if twin_installed && knob.field != PublishedField::ConstantValue {
        Some(lang.t(
            "С Twin Drift можно анимировать только прямой Mix A/B.",
            "Only a direct A/B Mix can be animated with Twin Drift.",
        ))
    } else if !preset.can_animate_published(knob.node, knob.field) {
        Some(match knob.field {
            PublishedField::ConstantValue => lang.t(
                "Кривая Mix доступна, когда эта константа напрямую задаёт вес выходного смешивания A и B.",
                "Mix animation requires this constant to directly control the root blend of A and B.",
            ),
            PublishedField::RevealFeather => lang.t(
                "Этот параметр растушёвки не поддерживает анимацию.",
                "This feather parameter does not support animation.",
            ),
        })
    } else {
        None
    }
}

fn animation_editor(
    ui: &mut egui::Ui,
    draft: &mut Draft,
    quick: &mut QuickUi,
    knob: Knob,
    twin_installed: bool,
    lang: Language,
) {
    if let Some(issue) = curve_issue(&draft.preset, knob, twin_installed, lang) {
        ui.weak(issue);
        return;
    }
    let is_mix = knob.field == PublishedField::ConstantValue;
    let upper = curve_upper(knob.field);
    ui.weak(lang.t(
        "Кривая действует только в перекрытии. Базовое значение остаётся неизменным и вернётся без анимации.",
        "The curve applies only within the overlap. The base value is retained and returns when animation is removed.",
    ));
    if is_mix {
        ui.weak(lang.t(
            "Доля B: 0 — только A, 1 — только B. Крайние ключи закреплены; виртуальный конец не является последним кадром.",
            "B weight: 0 is all A, 1 is all B. End keys are fixed; the virtual endpoint is not the final frame.",
        ));
    }

    let saved = draft.original_preset.as_ref();
    let other_saved_target = saved
        .is_some_and(|preset| preset.animation.is_some() && curve_keys(preset, knob).is_none());
    let saved_keys = saved
        .and_then(|preset| curve_keys(preset, knob))
        .map(|keys| keys.to_vec());
    let current_keys = curve_keys(&draft.preset, knob).map(|keys| keys.to_vec());
    let mut proposed = None;
    if let Some(mut keys) = current_keys.clone() {
        paint_curve(ui, &keys, quick.review_at, knob.field, lang);
        ui.weak(if is_mix {
            lang.t("Время, ‰ · Доля B", "Time, ‰ · B weight")
        } else {
            lang.t("Время, ‰ · Растушёвка", "Time, ‰ · Feather")
        });
        egui::Grid::new("curve-keys")
            .num_columns(4)
            .spacing([10.0, 2.0])
            .show(ui, |ui| {
                let last = keys.len() - 1;
                let mut remove = None;
                for idx in 0..keys.len() {
                    let endpoint = idx == 0 || idx == last;
                    ui.label(format!("#{}", idx + 1));
                    if endpoint {
                        ui.label(format!("{} ‰", keys[idx].at_permille));
                    } else {
                        let lo = keys[idx - 1].at_permille + 1;
                        let hi = keys[idx + 1].at_permille - 1;
                        ui.push_id(("time", idx), |ui| {
                            exact_permille(ui, &mut keys[idx].at_permille, lo, hi);
                        });
                    }
                    if is_mix && endpoint {
                        ui.label(keys[idx].value.to_string());
                    } else {
                        ui.push_id(("value", idx), |ui| {
                            exact_numeric(ui, &mut keys[idx].value, upper, 0.002);
                        });
                    }
                    if idx == 0 {
                        ui.weak(lang.t("Первый кадр", "First frame"));
                    } else if idx == last {
                        ui.weak(lang.t("Виртуальный конец", "Virtual endpoint"));
                    } else {
                        if ui
                            .push_id(("remove", idx), |ui| {
                                ui.small_button(lang.t("Удалить", "Delete")).clicked()
                            })
                            .inner
                        {
                            remove = Some(idx);
                        }
                    }
                    ui.end_row();
                }
                if let Some(index) = remove {
                    keys.remove(index);
                }
            });
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    keys.len() < MAX_PUBLISHED_CURVE_KEYS,
                    egui::Button::new(lang.t("Добавить ключ", "Add key")),
                )
                .clicked()
            {
                insert_curve_key(&mut keys);
            }
            if ui
                .button(lang.t("Убрать анимацию", "Clear animation"))
                .on_hover_text(lang.t(
                    "Удаляет кривую в черновике, оставляет базовое значение.",
                    "Removes the draft curve but retains the base value.",
                ))
                .clicked()
            {
                proposed = Some(None);
            }
        });
        if proposed.is_none() && current_keys.as_ref() != Some(&keys) {
            proposed = Some(Some(keys));
        }
    } else if ui
        .button(lang.t("Создать кривую", "Create curve"))
        .clicked()
    {
        proposed = Some(Some(starter_curve(knob.field)));
    }

    if !other_saved_target
        && current_keys != saved_keys
        && ui
            .small_button(lang.t("Сбросить кривую к сохранённой", "Reset curve to saved"))
            .on_hover_text(lang.t(
                "Восстанавливает только сохранённую кривую, не базовое значение.",
                "Restores only the saved curve, not the base value.",
            ))
            .clicked()
    {
        proposed = Some(saved_keys);
    }
    if let Some(keys) = proposed {
        let result = draft
            .preset
            .set_published_animation(knob.node, knob.field, keys);
        quick_result(quick, result);
    }
}

fn form(
    ui: &mut egui::Ui,
    state: &mut TransitionLabUi,
    seams: &[Seam],
    seam: Option<&Seam>,
    texture: Option<&egui::TextureHandle>,
    at: u64,
    body: f32,
    twin_available: Option<&TwinAvailability>,
    quick: &QuickView,
    catalog: &CatalogGate,
    hold: &HoldGate,
    wire_gate: &WireGate,
    inspection_available: bool,
    beat_markers: &[kadrs::rhythm::BeatMarker],
    beat_available: bool,
    #[cfg(debug_assertions)] qa: bool,
) -> Option<Action> {
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        ui.label(
            Rich::new("Transition Lab")
                .size(23.0)
                .strong()
                .color(design::TEXT),
        );
        ui.label(Rich::new("V1 / CPU").small().strong().color(design::MINT));
        ui.separator();
        ui.selectable_value(&mut state.lang, Language::Ru, "RU");
        ui.selectable_value(&mut state.lang, Language::En, "EN");
    });
    let lang = state.lang;
    ui.label(
        Rich::new(lang.t(
            "Соберите переход между двумя соседними клипами. Звук сохраняет обычное перекрытие.",
            "Author a transition between adjacent clips. Audio keeps its normal crossfade.",
        ))
        .color(MUTE),
    );
    ui.add_space(5.0);
    ui.horizontal_wrapped(|ui| {
        ui.label(Rich::new(lang.t("Стык V1", "V1 seam")).strong());
        let title = seam.map_or_else(
            || lang.t("Выберите стык", "Choose a seam").to_owned(),
            Seam::label,
        );
        egui::ComboBox::from_id_salt("transition17.seam")
            .selected_text(title)
            .width(ui.available_width().clamp(200.0, 524.0))
            .show_ui(ui, |ui| {
                for option in seams {
                    let chosen = seam.is_some_and(|s| s.after == option.after);
                    if ui
                        .selectable_label(chosen, option.label())
                        .on_hover_text(format!("A: {}\nB: {}", option.left, option.right))
                        .clicked()
                    {
                        action = Some(Action::Seam(option.after));
                    }
                }
            });
        if let Some(seam) = seam {
            if ui.button(lang.t("К стыку", "Seek to seam")).clicked() {
                action = Some(Action::Review(seam.review_time()));
            }
        }
    });
    let previous_view = state.view;
    ui.horizontal_wrapped(|ui| {
        ui.selectable_value(
            &mut state.view,
            LabView::Graph,
            lang.t("Граф перехода", "Transition graph"),
        );
        ui.add_enabled_ui(!state.wires.engaged(), |ui| {
            if ui
                .selectable_label(
                    matches!(state.view, LabView::Quick | LabView::Beat),
                    lang.t("Быстрые параметры", "Quick parameters"),
                )
                .clicked()
            {
                state.view = LabView::Quick;
            }
            ui.selectable_value(
                &mut state.view,
                LabView::Twin,
                lang.t("Согласование дрейфа", "Twin Drift review"),
            );
            ui.selectable_value(
                &mut state.view,
                LabView::Catalog,
                lang.t("Каталог", "Catalog"),
            );
            ui.selectable_value(
                &mut state.view,
                LabView::Hold,
                lang.t("Стоп-кадр A", "Hold A"),
            );
        });
    });
    if previous_view == LabView::Graph && state.view != LabView::Graph {
        state.inspect.discard();
        state.wires.discard();
    }
    if previous_view == LabView::Quick && state.view != LabView::Quick {
        state.quick.discard();
    }
    if previous_view == LabView::Beat && state.view != LabView::Beat {
        state.beat.retire();
    }
    if previous_view == LabView::Catalog && state.view != LabView::Catalog {
        state.catalog.discard();
    }
    if previous_view == LabView::Hold && state.view != LabView::Hold {
        state.hold.invalidate();
    }
    ui.separator();
    if action.is_some() {
        return action;
    }
    match state.view {
        LabView::Twin => return twin_panel(ui, state, twin_available, lang, body),
        LabView::Quick => return quick_panel(ui, state, quick, lang, body, texture, at),
        LabView::Beat => return beat_ui::panel(ui, state, beat_markers, body, beat_available),
        LabView::Catalog => {
            return transition_catalog_panel(ui, &mut state.catalog, catalog, lang, body)
        }
        LabView::Hold => return transition_hold_panel(ui, &mut state.hold, hold, lang, body),
        LabView::Graph => {}
    }
    egui::ScrollArea::vertical()
        .id_salt("transition17.body")
        .max_height(body)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            let (Some(draft), Some(seam)) = (&mut state.draft, seam) else {
                ui.label(
                    Rich::new(lang.t(
                        "Нужны два соседних клипа V1 без пустого промежутка и с запасом кадров.",
                        "Use adjacent V1 clips with no gap and enough material on both sides.",
                    ))
                    .color(MUTE),
                );
                return;
            };
            let wires_active = state.wires.active();
            let inspect_input = state.inspect.watching() && ui.input(|input| !input.events.is_empty());
            let before = (wires_active || inspect_input).then(|| {
                (draft.duration_ms, serde_json::to_vec(&draft.preset).ok())
            });
            let mut observed_pick = state.selected;
            let mut picked_again = false;
            let mut note_pick = |now| {
                picked_again |= now != observed_pick;
                observed_pick = now;
            };
            ui.horizontal_wrapped(|ui| {
                ui.label(lang.t("Пресеты", "Presets"));
                ui.add_enabled_ui(!state.wires.engaged(), |ui| {
                    if ui
                        .button(lang.t("Шторка", "Sweep"))
                        .on_hover_text(lang.t(
                            "Линейное раскрытие слева направо.",
                            "Linear left-to-right reveal.",
                        ))
                        .clicked()
                    {
                        draft.preset = TransitionPreset::sweep();
                        state.selected = preferred_node(&draft.preset.graph);
                        state.status = None;
                    }
                    if ui
                        .button(lang.t("Диафрагма", "Iris"))
                        .on_hover_text(lang.t(
                            "Плавное раскрытие из центра.",
                            "Smooth radial reveal from the center.",
                        ))
                        .clicked()
                    {
                        draft.preset = TransitionPreset::iris();
                        state.selected = preferred_node(&draft.preset.graph);
                        state.status = None;
                    }
                    if ui
                        .add_enabled(
                            draft.preset.animation.is_none(),
                            egui::Button::new(lang.t("Две маски", "Two masks")),
                        )
                        .on_hover_text(lang.t(
                            "Шторки слева направо и сверху вниз, объединённые как пересечение. Меняет только черновик.",
                            "Left-to-right and top-to-bottom reveals, combined as an intersection. Draft only.",
                        ))
                        .on_disabled_hover_text(lang.t(
                            "Сначала уберите кривую в «Быстрых параметрах».",
                            "Clear the curve in Quick parameters first.",
                        ))
                        .clicked()
                    {
                        draft.preset = TransitionPreset::weight_combine(WeightCombineOp::Min);
                        state.selected = preferred_node(&draft.preset.graph);
                        state.quick.discard();
                        state.status = None;
                    }
                    if ui.button("Twin Drift")
                        .on_hover_text(lang.t(
                            "Обычный стартовый граф. Чтобы согласовать дрейф, сначала примените его к стыку.",
                            "An ordinary starter graph. Apply it to the seam before reviewing motion."
                        )).clicked()
                    {
                        draft.preset = TransitionPreset::twin_drift();
                        state.selected = preferred_node(&draft.preset.graph);
                        state.status = None;
                    }
                    if ui.button(lang.t("Микс A/B", "A/B Mix"))
                        .on_hover_text(lang.t(
                            "Черновик прямого смешивания A и B. База 0.5; кривую задают «Быстрые параметры».",
                            "Direct A/B blend draft. Base 0.5; add a curve in Quick parameters.",
                        )).clicked()
                    {
                        draft.preset = TransitionPreset::keyframed_mix();
                        state.selected = preferred_node(&draft.preset.graph);
                        state.quick.discard();
                        state.status = None;
                    }
                    if ui.button(lang.t("Открыть…", "Open…")).clicked() {
                        action = Some(Action::OpenPreset);
                    }
                    if ui
                        .add_enabled(
                            draft.preset.validate().is_ok(),
                            egui::Button::new(lang.t("Сохранить…", "Save…")),
                        )
                        .clicked()
                    {
                        action = Some(Action::SavePreset);
                    }
                    #[cfg(debug_assertions)]
                    if qa {
                        if ui.button("QA Load .ktransition").clicked() {
                            action = Some(Action::OpenQaPreset);
                        }
                        if ui
                            .add_enabled(
                                draft.preset.validate().is_ok(),
                                egui::Button::new("QA Save .ktransition"),
                            )
                            .clicked()
                        {
                            action = Some(Action::SaveQaPreset);
                        }
                    }
                });
                ui.separator();
                ui.label(lang.t("Перекрытие", "Overlap"));
                ui.add(
                    egui::DragValue::new(&mut draft.duration_ms)
                        .range(seam.min..=seam.max)
                        .speed(5.0)
                        .suffix(lang.t(" мс", " ms")),
                )
                .on_hover_text(format!(
                    "{}–{} {}",
                    seam.min,
                    seam.max,
                    lang.t("мс", "ms")
                ));
            });
            if draft.preset.graph.has_weight_combine() {
                ui.weak(lang.t(
                    "Граф v3 / .ktransition v4. Статические параметры доступны; кривая и Twin Drift не поддерживаются.",
                    "Graph v3 / .ktransition v4. Static parameters are available; curves and Twin Drift are not supported.",
                ));
            }
            ui.separator();
            let avail = ui.available_width();
            let program_height = if body <= 470.0 { 125.0 } else { 167.0 };
            wire_ui::wire_banner(ui, &state.wires, wire_gate, lang);
            if let Some(next) =
                block_ui::panel(ui, draft, state.selected, &state.wires, wire_gate, lang)
            {
                action = Some(next);
            }
            if avail >= 676.0 {
                ui.horizontal(|ui| {
                    let left = avail - 270.0;
                    ui.vertical(|ui| {
                        ui.set_width(left);
                        let paint = wire_gate.canvas_allowed().then(|| state.wires.paint_state());
                        let (_, canvas_event) = graph_canvas(
                            ui, &draft.preset.graph, &mut state.selected, lang, 214.0, paint,
                        );
                        note_pick(state.selected);
                        if let Some(clicked) = canvas_event {
                            state.wires.canvas_click(clicked, &mut draft.preset, &mut state.selected, lang);
                            note_pick(state.selected);
                        }
                        program_panel(ui, texture, at, draft.is_saved(), lang, program_height);
                    });
                    ui.vertical(|ui| {
                        ui.set_width(258.0);
                        if let Some(next) = property_panel(ui, &mut draft.preset, &mut state.selected, lang, &mut state.status) {
                            action = Some(next);
                        }
                    });
                });
            } else {
                let paint = wire_gate.canvas_allowed().then(|| state.wires.paint_state());
                let (_, clicked) =
                    graph_canvas(ui, &draft.preset.graph, &mut state.selected, lang, 194.0, paint);
                note_pick(state.selected);
                if let Some(clicked) = clicked {
                    state.wires.canvas_click(clicked, &mut draft.preset, &mut state.selected, lang);
                    note_pick(state.selected);
                }
                if let Some(next) = property_panel(ui, &mut draft.preset, &mut state.selected, lang, &mut state.status) {
                    action = Some(next);
                }
                program_panel(ui, texture, at, draft.is_saved(), lang, program_height);
            }
            note_pick(state.selected);
            let edited = before.is_some_and(|(duration, preset)| {
                duration != draft.duration_ms || preset.is_none()
                    || serde_json::to_vec(&draft.preset).ok() != preset
            });
            if wires_active && edited {
                state.wires.edited(lang);
            }
            if edited || picked_again || state.wires.active() {
                // Retire before painting a stale texture in this same input pass,
                // including a canvas selection followed by a property selection.
                state.inspect.retire_changed(lang);
            }
            if !state.wires.active() {
                inspect_ui::panel(ui, &state.inspect, draft, state.selected,
                    inspection_available, lang, &mut action);
            }
            wire_ui::wire_review_panel(ui, &state.wires, wire_gate, lang);
            if let Err(error) = draft.preset.validate() {
                ui.label(
                    Rich::new(format!(
                        "{}: {error:#}",
                        lang.t("Проверьте граф", "Check graph")
                    ))
                    .small()
                    .color(C::LIGHT_RED),
                );
            }
        });
    if let Some((message, error)) = &state.status {
        ui.label(Rich::new(message).small().color(if *error {
            C::LIGHT_RED
        } else {
            design::MINT
        }));
    }
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if ui.button(lang.t("Закрыть", "Close")).clicked() {
            action = Some(Action::Close);
        }
        if state.wires.engaged() {
            wire_ui::wire_buttons(ui, &state.wires, wire_gate, state.draft.as_ref(), lang, &mut action);
            return;
        }
        let enabled = quick.can_apply && !state.wires.has_arm();
        if state.draft.as_ref().is_some_and(Draft::has_hold) {
            ui.weak(lang.t(
                "Маска применяется на вкладке «Стоп-кадр A» после проверки A/B. Снимите установленную маску перед правкой базового графа.",
                "Review and apply the mask on Hold A. Clear an installed mask before editing the baseline graph.",
            ));
        }
        if quick.twin_installed {
            if state
                .draft
                .as_ref()
                .is_some_and(|draft| draft.preset.graph.has_weight_combine())
            {
                ui.weak(lang.t(
                    "Сначала снимите Twin Drift на этом стыке, чтобы применить две маски.",
                    "Remove Twin Drift from this seam before applying two masks.",
                ));
            } else if state
                .draft
                .as_ref()
                .is_some_and(|draft| {
                    draft.preset.animation.is_some() && !is_twin_mix_curve(&draft.preset)
                })
            {
                ui.weak(lang.t(
                    "Twin Drift на этом стыке работает только с прямой кривой Mix A/B.",
                    "Twin Drift on this seam supports only a direct A/B Mix curve.",
                ));
            } else if quick.needs_twin_mix_review {
                ui.weak(lang.t(
                    "Откройте «Быстрые параметры» и проверьте кадр A/B этой кривой перед применением.",
                    "Open Quick parameters and review an A/B frame of this curve before applying.",
                ));
            }
        }
        let apply = egui::Button::new(
            Rich::new(lang.t("Применить переход", "Apply transition"))
                .strong()
                .color(design::MINT),
        )
        .fill(design::MINT_DARK)
        .stroke(Stroke::new(1.0_f32, design::MINT.gamma_multiply(0.65)));
        if ui.add_enabled(enabled, apply).clicked() {
            action = Some(Action::Apply);
        }
        ui.label(
            Rich::new(lang.t(
                "Черновик не меняет проект. Отмена доступна после закрытия.",
                "Draft edits leave the project unchanged. Undo is available after closing.",
            ))
            .small()
            .color(MUTE),
        );
    });
    action
}

fn catalog_textures(ctx: &egui::Context, frame: &ImpactAbFrame) -> Result<CatalogFrame> {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let count = w
        .checked_mul(h)
        .and_then(|pixels| pixels.checked_mul(4))
        .context("Invalid catalog A/B extent")?;
    anyhow::ensure!(
        w > 0 && h > 0 && frame.before.len() == count && frame.after.len() == count,
        "Incomplete catalog A/B frame"
    );
    let make = |name, values| {
        ctx.load_texture(
            name,
            egui::ColorImage::from_rgba_unmultiplied([w, h], values),
            egui::TextureOptions::LINEAR,
        )
    };
    Ok(CatalogFrame {
        same_pixels: frame.before == frame.after,
        before: make("Catalog / current", &frame.before),
        after: make("Catalog / recipe", &frame.after),
        frame: frame.frame,
        fps: frame.fps,
    })
}

fn catalog_picture(ui: &mut egui::Ui, frame: &CatalogFrame, lang: Language) {
    transition_ab_picture(
        ui,
        frame,
        lang,
        lang.t("После: черновик каталога", "After: catalog draft"),
    );
}

fn transition_ab_picture(ui: &mut egui::Ui, frame: &CatalogFrame, lang: Language, after: &str) {
    ui.label(
        Rich::new(format!(
            "{} #{} · {} fps",
            lang.t("Кадр A/B", "A/B frame"),
            frame.frame,
            frame.fps
        ))
        .strong()
        .monospace(),
    );
    transition_still_tiles(ui, frame, [lang.t("До: сохранённый переход", "Before: saved transition"), after]);
    if frame.same_pixels {
        ui.weak(lang.t(
            "На этом материале проверенные кадры совпали.",
            "The compared frames match on this material.",
        ));
    }
    ui.weak(lang.t(
        "Один и тот же точный кадр. Звук здесь не воспроизводится.",
        "The same exact frame on both sides. Audio is not played here.",
    ));
}

fn transition_still_tiles(ui: &mut egui::Ui, frame: &CatalogFrame, captions: [&str; 2]) {
    let tile = |ui: &mut egui::Ui, label, texture: &egui::TextureHandle, width: f32| {
        ui.weak(label);
        let native = texture.size_vec2();
        let factor = (width / native.x).min(172.0 / native.y).min(1.0);
        ui.add(egui::Image::new((texture.id(), native * factor)));
    };
    let [before, after] = captions;
    let width = ui.available_width();
    if width >= 406.0 {
        let half = (width - ui.spacing().item_spacing.x) * 0.5;
        ui.horizontal(|ui| {
            ui.vertical(|ui| tile(ui, before, &frame.before, half));
            ui.vertical(|ui| tile(ui, after, &frame.after, half));
        });
    } else {
        tile(ui, before, &frame.before, width);
        tile(ui, after, &frame.after, width);
    }
}

fn transition_hold_panel(
    ui: &mut egui::Ui,
    state: &mut HoldUi,
    gate: &HoldGate,
    lang: Language,
    height: f32,
) -> Option<Action> {
    let mut action = None;
    egui::ScrollArea::vertical()
        .id_salt("transition.hold.body")
        .max_height(height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            section(ui, lang.t("ЖЁСТКАЯ МАСКА СТОП-КАДРА A", "HARD HOLD A MASK"), design::MINT);
            ui.weak(lang.t(
                "A — левый исходящий клип. Внутри прямоугольника берётся его первый физический кадр перекрытия. Первый и последний кадры стыка, пиксели вне маски и звук не меняются.",
                "A is the left/outgoing clip. The rectangle holds its first physical overlap frame. The first and last seam frames, all pixels outside the rectangle and the audio stay unchanged.",
            ));
            if let Some([a, b]) = gate.ids {
                ui.monospace(format!("V1 A #{a} · B #{b} · {}×{}", gate.canvas[0], gate.canvas[1]));
            }
            if let Some(issue) = gate.issue {
                ui.label(Rich::new(issue).small().color(C::LIGHT_RED));
            }
            if let Some(OutgoingHold::FirstOverlapA { rect }) = gate.installed {
                ui.label(format!("{}: X[{}, {}) · Y[{}, {}) · .ktransition v6",
                    lang.t("Сохранённая маска", "Saved mask"), rect.x0, rect.x1, rect.y0, rect.y1));
            }
            ui.weak(lang.t(
                "Координаты X/Y: 0–10 000 от левого верхнего угла кадра. Правая и нижняя границы не входят в область; края кадра округляются к чётному пикселю вниз.",
                "X/Y coordinates are 0–10,000 from the upper-left frame corner. Right and bottom are excluded; boundaries round down to even pixels.",
            ));
            let mut changed = false;
            ui.add_enabled_ui(gate.issue.is_none(), |ui| {
                for (axis, from, to) in [("X", 0, 2), ("Y", 1, 3)] {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(format!("{axis}0"));
                        changed |= ui.add(egui::TextEdit::singleline(&mut state.fields[from])
                            .id_salt(("hold edge", from)).desired_width(68.0)
                            .font(egui::TextStyle::Monospace).char_limit(12)).changed();
                        ui.label(format!("{axis}1"));
                        changed |= ui.add(egui::TextEdit::singleline(&mut state.fields[to])
                            .id_salt(("hold edge", to)).desired_width(68.0)
                            .font(egui::TextStyle::Monospace).char_limit(12)).changed();
                    });
                }
            });
            if changed {
                state.invalidate();
                state.status(lang.t("Маска изменена. Проверьте A/B заново.", "The rectangle changed. Review A/B again."), false);
            }
            match hold_rect(&state.fields) {
                Some(r) => {
                    let pixel = |n, d| 2 * (u32::from(n) * (d / 2) / 10_000);
                    ui.monospace(format!("{}: X[{}, {}) · Y[{}, {}) px",
                        lang.t("На холсте проекта", "On the project canvas"),
                        pixel(r.x0, gate.canvas[0]), pixel(r.x1, gate.canvas[0]),
                        pixel(r.y0, gate.canvas[1]), pixel(r.y1, gate.canvas[1])));
                }
                None => {
                    ui.label(Rich::new(lang.t("Введите целые границы 0–10 000: X0 < X1 и Y0 < Y1.", "Use integer boundaries 0–10,000, with X0 < X1 and Y0 < Y1.")).color(C::LIGHT_RED));
                }
            }
            if let Some(review) = state.review.as_ref().filter(|r| r.generation == state.generation) {
                let active = review.proof.affected_program_frames();
                ui.monospace(format!("A Source #{} · Program [{}, {})", review.proof.donor_source_frame(), active.start, active.end));
                transition_ab_picture(ui, &review.picture, lang, lang.t("После: черновик маски", "After: mask draft"));
            }
        });
    if let Some(job) = &state.job {
        let cancelled = job.cancel.load(Ordering::Acquire);
        ui.horizontal_wrapped(|ui| {
            ui.spinner();
            ui.weak(if cancelled {
                lang.t("Останавливаем проверку…", "Stopping the review…")
            } else {
                lang.t(
                    "Проверяем оригиналы и рендерим общий A/B…",
                    "Checking originals and rendering both frames with the shared compositor…",
                )
            });
            if ui
                .add_enabled(
                    !cancelled,
                    egui::Button::new(lang.t("Отменить проверку", "Cancel review")),
                )
                .clicked()
            {
                action = Some(Action::CancelHold);
            }
        });
    }
    if let Some((text, error)) = &state.status {
        ui.label(
            Rich::new(text)
                .small()
                .color(if *error { C::LIGHT_RED } else { design::MINT }),
        );
    }
    ui.separator();
    let idle = state.job.is_none() && !gate.other_worker;
    let proposed = hold_rect(&state.fields).map(|rect| OutgoingHold::FirstOverlapA { rect });
    let ready = idle
        && gate.issue.is_none()
        && state.review.as_ref().is_some_and(|r| {
            r.generation == state.generation && r.scope.candidate.outgoing_hold == proposed
        });
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                idle && gate.issue.is_none()
                    && proposed.is_some()
                    && proposed != gate.installed
                    && !ready,
                egui::Button::new(lang.t("Проверить A/B маски", "Review mask A/B")),
            )
            .clicked()
        {
            action = Some(Action::ReviewHold);
        }
        if ui
            .add_enabled(
                ready,
                egui::Button::new(lang.t("Применить маску", "Apply mask")).fill(design::MINT_DARK),
            )
            .clicked()
        {
            action = Some(Action::ApplyHold);
        }
        if gate.installed.is_some()
            && ui
                .add_enabled(
                    idle && gate.can_clear,
                    egui::Button::new(lang.t("Снять маску", "Clear mask")),
                )
                .clicked()
        {
            action = Some(Action::ClearHold);
        }
        if ui
            .button(lang.t("Отклонить черновик", "Discard draft"))
            .clicked()
        {
            action = Some(Action::RejectHold);
        }
        if ui.button(lang.t("Закрыть", "Close")).clicked() {
            action = Some(Action::Close);
        }
    });
    action
}

fn transition_catalog_panel(
    ui: &mut egui::Ui,
    state: &mut TransitionCatalogUi,
    gate: &CatalogGate,
    lang: Language,
    height: f32,
) -> Option<Action> {
    let mut action = None;
    let active_job = state.job.is_some() || state.ready.is_some();
    egui::ScrollArea::vertical()
        .id_salt("kadrs61.catalog.body")
        .max_height(height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            section(ui, lang.t("ОРИГИНАЛЬНЫЕ ПЕРЕХОДЫ KADRS", "ORIGINAL KADRS TRANSITIONS"), design::MINT);
            ui.weak(lang.t("Собственные пространственные графы. Ничего не скачивается.",
                "Original spatial graphs. Nothing is downloaded."));
            if let Some(issue) = gate.issue {
                ui.label(Rich::new(issue).small().color(C::LIGHT_RED));
            }
            if let Some(duration) = gate.duration_ms {
                ui.label(Rich::new(format!(
                    "{}: {} {}",
                    lang.t("Сохранённое перекрытие", "Saved overlap"), duration, lang.t("мс", "ms")
                )).small().monospace());
            }
            ui.weak(lang.t(
                "Применение заменит сохранённый переход. Перекрытие и звук не меняются. Обычный V1 1×, до 30 с и 40 элементов.",
                "Apply replaces the saved transition. Overlap and audio stay unchanged. Ordinary 1× V1, up to 30 s and 40 items.",
            ));
            ui.horizontal_wrapped(|ui| {
                for entry in CATALOG {
                    let selected = state.values.is_some_and(|value| value.recipe == entry.id);
                    let title = lang.t(entry.title_ru, entry.title_en);
                    if ui.selectable_label(selected, title).on_hover_text(format!(
                        "{} · {}\n{}", title, entry.id, lang.t(entry.detail_ru, entry.detail_en)
                    )).clicked() && !selected {
                        action = Some(Action::ChooseCatalog(entry.id));
                    }
                }
            });
            if let Some(values) = state.values {
                if let Some(entry) = get_catalog(values.recipe) {
                    ui.separator();
                    section(ui, lang.t("РЕДАКТИРУЕМАЯ КОПИЯ", "EDITABLE COPY"), design::MINT);
                    ui.label(lang.t(entry.detail_ru, entry.detail_en));
                    let mut feather = values.feather();
                    let mut changed = false;
                    ui.horizontal_wrapped(|ui| {
                        ui.label(lang.t("Растушёвка", "Feather"));
                        changed = exact_numeric(ui, &mut feather, 0.25, 0.002);
                        ui.weak("0–0.25");
                        if ui.small_button(lang.t("Сбросить растушёвку", "Reset feather")).clicked() {
                            action = Some(Action::ChooseCatalog(values.recipe));
                        }
                    });
                    if changed {
                        state.invalidate();
                        state.values = Some(CatalogValues::new(values.recipe, feather));
                        state.status(lang.t("Растушёвка изменена. Проверьте A/B заново.",
                            "Feather changed. Review A/B again."), false);
                    }
                }
            } else {
                ui.weak(lang.t("Выберите рецепт, чтобы подготовить отдельную копию.",
                    "Choose a recipe to prepare a separate draft."));
            }
            if let Some(review) = state.review.as_ref().filter(|review| Some(review.scope.values) == state.values) {
                ui.separator();
                catalog_picture(ui, &review.frame, lang);
            }
        });
    if let Some(job) = &state.job {
        ui.horizontal_wrapped(|ui| {
            ui.spinner();
            let cancelled = job.cancel.load(Ordering::Acquire);
            ui.weak(if cancelled {
                lang.t("Останавливаем проверку…", "Stopping the review…")
            } else if job.phase == CatalogWork::Apply {
                lang.t(
                    "Проверяем оба оригинала перед применением…",
                    "Checking both originals before applying…",
                )
            } else {
                lang.t(
                    "Рендерим A/B в общем композиторе…",
                    "Rendering A/B with the shared compositor…",
                )
            });
            if ui
                .add_enabled(
                    !cancelled,
                    egui::Button::new(lang.t("Отменить проверку", "Cancel review")),
                )
                .clicked()
            {
                action = Some(Action::CancelCatalog);
            }
        });
    }
    if let Some((message, error)) = &state.status {
        ui.label(Rich::new(message).small().color(if *error {
            C::LIGHT_RED
        } else {
            design::MINT
        }));
    }
    ui.separator();
    let ready = state
        .review
        .as_ref()
        .is_some_and(|review| Some(review.scope.values) == state.values);
    let idle = !active_job && !gate.other_worker && gate.issue.is_none();
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                idle && state.values.is_some() && !ready,
                egui::Button::new(lang.t("Проверить A/B", "Review A/B")),
            )
            .on_disabled_hover_text(lang.t(
                "Нужен подходящий сохранённый стык и выбранный рецепт.",
                "Choose an eligible saved seam and a recipe.",
            ))
            .clicked()
        {
            action = Some(Action::CompareCatalog);
        }
        if ui
            .add_enabled(
                idle && ready,
                egui::Button::new(lang.t("Применить из каталога", "Apply from catalog"))
                    .fill(design::MINT_DARK),
            )
            .on_disabled_hover_text(lang.t(
                "Сначала получите A/B для этой копии.",
                "Review A/B for this draft first.",
            ))
            .clicked()
        {
            action = Some(Action::ApplyCatalog);
        }
        if state.values.is_some()
            && ui
                .button(lang.t("Отклонить черновик", "Discard draft"))
                .clicked()
        {
            action = Some(Action::RejectCatalog);
        }
        if ui.button(lang.t("Закрыть", "Close")).clicked() {
            action = Some(Action::Close);
        }
    });
    action
}

fn exact_numeric(ui: &mut egui::Ui, value: &mut f32, upper: f32, speed: f64) -> bool {
    let mut next = *value;
    let response = ui.add(
        egui::DragValue::new(&mut next)
            .range(0.0..=upper)
            .clamp_existing_to_range(false)
            .max_decimals(6)
            .speed(speed),
    );
    if response.changed() && (0.0..=upper).contains(&next) && next != *value {
        *value = next;
        true
    } else {
        false
    }
}

fn quick_panel(
    ui: &mut egui::Ui,
    state: &mut TransitionLabUi,
    gate: &QuickView,
    lang: Language,
    body: f32,
    texture: Option<&egui::TextureHandle>,
    at: u64,
) -> Option<Action> {
    let mut action = None;
    let busy = state.quick.job.is_some();
    ui.horizontal_wrapped(|ui| {
        ui.label(
            Rich::new(lang.t("Быстрые параметры", "Quick parameters"))
                .strong()
                .color(design::MINT),
        );
        if let Some(draft) = &state.draft {
            ui.weak(format!(
                "{}/{} · .ktransition v{}",
                draft.preset.published.len(),
                MAX_PUBLISHED_PARAMETERS,
                draft.preset.version
            ));
        }
        if beat_ui::visible(state.draft.as_ref()) {
            let rename_pending = state.quick.rename.is_some();
            let draft_ready = beat_ui::quick_draft_ready(state.draft.as_ref(), rename_pending);
            let button = ui.add_enabled(
                draft_ready && !state.motion_preview_busy(),
                egui::Button::new(lang.t("Mix по метке…", "Mix by marker…")),
            );
            let button = if rename_pending {
                button.on_disabled_hover_text(lang.t(
                    "Сначала завершите редактирование имени.",
                    "Finish editing the parameter name first.",
                ))
            } else if !draft_ready {
                button.on_disabled_hover_text(lang.t(
                    "Сначала примените или отклоните черновик перехода.",
                    "Apply or discard the transition draft first.",
                ))
            } else {
                button
            };
            if button.clicked() {
                action = Some(Action::OpenBeat);
            }
        }
    });
    ui.weak(lang.t(
        "Имена видны только в интерфейсе. На граф можно задать одну кривую: растушёвка или вес смешивания A/B.",
        "Names are display-only. A graph may have one curve: feather or A/B mix weight."
    ));
    egui::ScrollArea::vertical().id_salt("transition42.quick").max_height(body).auto_shrink([false,true]).show(ui, |ui| {
        let Some(draft) = &mut state.draft else {
            ui.weak(lang.t("Выберите стык V1.", "Choose a V1 seam."));
            return;
        };
        let labels = draft.preset.published.clone();
        if labels.is_empty() {
            ui.weak(lang.t("В графе выберите достижимую константу или раскрытие, затем «Опубликовать параметр».",
                "In the graph, choose a reachable Constant or Reveal node, then select Publish parameter."));
        }
        for parameter in labels {
            let knob = Knob { node: parameter.node, field: parameter.field };
            let Some(mut value) = draft.preset.published_value(knob.node,knob.field) else { continue; };
            let reset = draft.original_preset.as_ref().and_then(|saved| graph_knob_value(&saved.graph, knob));
            let animated = curve_keys(&draft.preset, knob).is_some();
            let can_label_as_base = animated
                || knob.field == PublishedField::RevealFeather
                || draft.preset.can_animate_published(knob.node, knob.field);
            ui.push_id(("published-knob", knob.node.0), |ui| {
                egui::Frame::new().fill(design::SURFACE).corner_radius(5_u8)
                    .inner_margin(egui::Margin::symmetric(9,6)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.label(Rich::new(&parameter.label).strong());
                        ui.weak(format!("#{} · {}", knob.node.0, knob_field_name(knob.field,lang)));
                    });
                    ui.add_enabled_ui(!busy, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            let upper = curve_upper(knob.field);
                            ui.label(if can_label_as_base {
                                lang.t("Базовое значение", "Base value")
                            } else {
                                lang.t("Значение", "Value")
                            });
                            if exact_numeric(ui, &mut value, upper, 0.002) {
                                let result = draft.preset.set_published_value(knob.node,knob.field,value);
                                quick_result(&mut state.quick,result);
                            }
                            ui.weak(format!("0..{upper}"));
                            if ui.add_enabled(reset.is_some_and(|saved| saved != value), egui::Button::new(lang.t(
                                "Сбросить к сохранённому", "Reset to saved"))).clicked() {
                                if let Some(saved) = reset {
                                    let result = draft.preset.set_published_value(knob.node,knob.field,saved);
                                    quick_result(&mut state.quick,result);
                                }
                            }
                        });
                        ui.horizontal_wrapped(|ui| {
                            let picked = state.quick.editor == Some(knob);
                            let issue = curve_issue(&draft.preset, knob, gate.twin_installed, lang);
                            let toggle = ui.add_enabled(
                                issue.is_none(),
                                egui::Button::new(lang.t("Анимация", "Animation")).selected(picked),
                            );
                            let toggle = if let Some(reason) = issue {
                                toggle.on_disabled_hover_text(reason)
                            } else {
                                toggle
                            };
                            if toggle.clicked() {
                                state.quick.editor = (!picked).then_some(knob);
                            }
                            if animated {
                                ui.weak(lang.t("Кривая в черновике", "Curve in draft"));
                            }
                            if ui.small_button(lang.t("Название", "Rename")).clicked() {
                                state.quick.rename = Some((knob,parameter.label.clone()));
                            }
                            let unpublish = if animated {
                                lang.t("Снять публикацию и кривую", "Unpublish and clear curve")
                            } else {
                                lang.t("Снять публикацию", "Unpublish")
                            };
                            if ui.small_button(unpublish)
                                .on_hover_text(lang.t("Базовое значение узла останется.", "The node’s base value is retained.")).clicked() {
                                let result = draft.preset.unpublish_parameter(knob.node,knob.field);
                                if result.is_ok() {
                                    state.quick.rename = None;
                                    if state.quick.editor == Some(knob) { state.quick.editor = None; }
                                }
                                quick_result(&mut state.quick,result);
                            }
                        });
                        let mut save = None;
                        if let Some((target,label)) = state.quick.rename.as_mut().filter(|(target,_)| *target == knob) {
                            ui.horizontal_wrapped(|ui| {
                                ui.add(egui::TextEdit::singleline(label).char_limit(MAX_PUBLISHED_LABEL_CHARS)
                                    .hint_text(lang.t("Название параметра", "Parameter name")).desired_width(190.0));
                                if ui.button(lang.t("Сохранить имя", "Save name")).clicked() { save = Some((*target,label.clone())); }
                            });
                        }
                        if let Some((target,label)) = save {
                            let result = draft.preset.set_published_label(target.node,target.field,label);
                            if result.is_ok() { state.quick.rename = None; }
                            quick_result(&mut state.quick,result);
                        }
                        if state.quick.editor == Some(knob)
                            && draft.preset.published_value(knob.node, knob.field).is_some() {
                            ui.separator();
                            animation_editor(ui, draft, &mut state.quick, knob, gate.twin_installed, lang);
                        }
                    });
                });
            });
        }
        ui.separator();
        if state.quick.editor.is_some() || comparable_curve(draft).is_some() {
            ui.horizontal_wrapped(|ui| {
                ui.label(lang.t("Кадр A/B, ‰", "A/B time, ‰"));
                ui.add_enabled_ui(!busy, |ui| {
                    if exact_permille(ui, &mut state.quick.review_at, 0, 1000) {
                        state.quick.invalidate();
                        state.quick.notice = None;
                    }
                });
                ui.weak(lang.t(
                    "Ближайший кадр перекрытия; 1000 показывает последний доступный.",
                    "Nearest overlap frame; 1000 shows the last available frame.",
                ));
            });
        }
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(gate.comparison.is_some() && !busy,egui::Button::new(lang.t("Кадр до и после", "Render before and after")))
                .on_disabled_hover_text(lang.t("Нужен применённый граф и одна правка опубликованного параметра: число или кривая.",
                   "Use an applied graph and make one edit to a published parameter: a value or a curve.")).clicked() {
                 action = Some(Action::CompareQuick);
            }
            if let Some(job) = &state.quick.job {
                ui.spinner();
                let cancel = job.cancel.load(Ordering::Acquire);
                ui.weak(if cancel { lang.t("Останавливаем…", "Stopping…") } else { lang.t("Строим кадр A/B…", "Rendering A/B…") });
                if ui.add_enabled(!cancel,egui::Button::new(lang.t("Отменить рендер", "Cancel render"))).clicked() {
                    action = Some(Action::CancelQuick);
                }
            } else if gate.other_worker {
                ui.weak(lang.t("Другая задача ещё выполняется.", "Another task is running."));
            }
        });
        if let Some(review) = state.quick.review.as_ref().filter(|review|
            review.scope.matches_draft(draft) && review.scope.matches_inspection_time(state.quick.review_at)
        ) {
            quick_images(ui,review,lang);
        } else {
            program_panel(ui,texture,at,draft.is_saved(),lang,130.0);
        }
        if gate.twin_installed && is_twin_mix_curve(&draft.preset) {
            ui.weak(lang.t(
                "Для правки Mix с Twin Drift нужен кадр A/B (проект до 30 секунд). Если уменьшенный предпросмотр скрывает дрейф, сравнение недоступно.",
                "Editing Mix with Twin Drift requires an A/B still (projects up to 30 seconds). Review is unavailable if the smaller canvas hides the drift.",
            ));
        } else {
            ui.weak(lang.t("A/B необязателен: один кадр внутри перехода, до 30 секунд проекта. Иногда оба кадра совпадают.",
                "A/B is optional: one frame inside the transition, for projects up to 30 seconds. The stills can be identical."));
        }
    });
    if let Some((message, error)) = state.quick.notice.as_ref().or(state.status.as_ref()) {
        ui.label(Rich::new(message).small().color(if *error {
            C::LIGHT_RED
        } else {
            design::MINT
        }));
    }
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if ui.button(lang.t("Закрыть", "Close")).clicked() {
            action = Some(Action::Close);
        }
        if state.draft.as_ref().is_some_and(|draft| !draft.is_saved())
            && ui
                .button(lang.t("Отклонить черновик", "Discard draft"))
                .clicked()
        {
            action = Some(Action::RejectQuick);
        }
        if ui
            .add_enabled(
                gate.can_apply && !busy,
                egui::Button::new(
                    Rich::new(lang.t("Применить переход", "Apply transition"))
                        .strong()
                        .color(design::MINT),
                )
                .fill(design::MINT_DARK),
            )
            .clicked()
        {
            action = Some(Action::Apply);
        }
        let animated_field = state.draft.as_ref().and_then(|draft| draft.preset.animation.as_ref()).map(|curve| curve.field);
        ui.weak(match animated_field {
            Some(PublishedField::ConstantValue) if gate.twin_installed => lang.t(
                "Mix с Twin Drift: проект v64. В .ktransition v5 сохраняется только граф и кривая, без измерений.",
                "Mix with Twin Drift uses project v64. A .ktransition v5 file stores the graph and curve, not measurements.",
            ),
            Some(PublishedField::ConstantValue) => lang.t(
                "Кривая Mix: проект v53 и .ktransition v5. Применение отменяется одним шагом.",
                "Mix curve: project v53 and .ktransition v5. Applying is a single Undo step.",
            ),
            Some(PublishedField::RevealFeather) => lang.t(
                "Кривая требует проект v32 и .ktransition v3. Применение отменяется одним шагом.",
                "A curve needs project v32 and .ktransition v3. Applying is a single Undo step.",
            ),
            None => lang.t(
                "Публикация без кривой сохраняется в формате проекта v31; отмена действует одним шагом.",
                "Publishing without a curve uses project schema v31; applying is a single Undo step.",
            ),
        });
    });
    action
}

fn quick_result(state: &mut QuickUi, result: Result<()>) {
    match result {
        Ok(()) => {
            state.invalidate();
            state.notice = None;
        }
        Err(error) => state.notice(format!("{error:#}"), true),
    }
}

fn quick_images(ui: &mut egui::Ui, frame: &QuickReview, lang: Language) {
    if let QuickCompare::Curve(_, requested) = frame.scope.comparison {
        ui.weak(format!(
            "{}: {} ‰",
            lang.t("Запрошено", "Requested"),
            requested
        ));
    }
    ui.label(
        Rich::new(format!(
            "{} {} · {} fps",
            lang.t("Кадр A/B", "A/B frame"),
            frame.frame,
            frame.fps
        ))
        .strong(),
    );
    let tile = |ui: &mut egui::Ui, label, texture: &egui::TextureHandle, limit: f32| {
        ui.weak(label);
        let native = texture.size_vec2();
        let scale = (limit / native.x).min(177.0 / native.y).min(1.0);
        ui.add(egui::Image::new((texture.id(), native * scale)));
    };
    let width = ui.available_width();
    if width >= 410.0 {
        let half = ((width - ui.spacing().item_spacing.x) / 2.0).max(1.0);
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                tile(
                    ui,
                    lang.t("Текущий монтаж", "Current edit"),
                    &frame.before,
                    half,
                )
            });
            ui.vertical(|ui| {
                tile(
                    ui,
                    lang.t("Черновик параметра", "Parameter draft"),
                    &frame.after,
                    half,
                )
            });
        });
    } else {
        tile(
            ui,
            lang.t("Текущий монтаж", "Current edit"),
            &frame.before,
            width,
        );
        tile(
            ui,
            lang.t("Черновик параметра", "Parameter draft"),
            &frame.after,
            width,
        );
    }
}

fn twin_panel(
    ui: &mut egui::Ui,
    state: &mut TransitionLabUi,
    available: Option<&TwinAvailability>,
    lang: Language,
    body: f32,
) -> Option<Action> {
    let mut action = None;
    let paired_mix = state
        .draft
        .as_ref()
        .is_some_and(|draft| is_twin_mix_curve(&draft.preset));
    let twin = &mut state.twin;
    let Some(available) = available else {
        return None;
    };
    egui::ScrollArea::vertical()
        .id_salt("transition38.motion")
        .max_height(body)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(Rich::new("Twin Drift").size(18.0).strong().color(design::MINT));
                ui.weak(lang.t("Согласование 2D-дрейфа", "2D drift matching"));
                if available.installed {
                    ui.label(Rich::new(lang.t("Сохранён на стыке", "Stored on this seam")).small().color(design::TITLE));
                }
            });
            if paired_mix {
                ui.weak(lang.t(
                    "Twin Drift смещает кадры A и B. Сохранённая кривая Mix по-прежнему задаёт долю B.",
                    "Twin Drift shifts A and B. The saved Mix curve still controls the amount of B."
                ));
            }
            ui.weak(lang.t(
                "Измеряется только общий сдвиг XY в кадре A и B. Фаза между разными исходниками не измеряется; её можно задать вручную. Граф, длина и звук не меняются.",
                "Only global XY drift is measured in A and B. Phase between distinct sources is not measured; set it manually if desired. The graph, overlap and audio are unchanged."
            ));
            ui.weak(lang.t(
                "При смене FPS вывода, устаревшем стыке или изменённых исходниках действует обычный граф.",
                "A different output FPS, a stale seam or changed media falls back to the ordinary graph."
            ));
            if let Some(issue) = &available.issue {
                ui.label(Rich::new(issue).small().color(C::LIGHT_RED));
            } else {
                ui.weak(lang.t("Требуются обычный Graph-стык 500–1000 мс и два оригинала. Доступны 24, 30, 60 и 120 кадр/с.",
                    "Requires an ordinary Graph seam of 500–1000 ms and both originals. Supported rates: 24, 30, 60 and 120 fps."));
            }
            let can_work = available.issue.is_none() && !available.exporter_busy && twin.job.is_none();
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(can_work, egui::Button::new(lang.t("Измерить стороны A/B", "Measure sides A/B")))
                    .on_disabled_hover_text(lang.t("Примените подходящий граф и дождитесь завершения другой задачи.", "Apply an eligible graph and wait for other work to finish."))
                    .clicked()
                {
                    action = Some(Action::AnalyzeTwin);
                }
                if let Some(job) = &twin.job {
                    let cancelling = job.cancel.load(Ordering::Acquire);
                    ui.spinner();
                    ui.weak(if cancelling { lang.t("Останавливаем…", "Stopping…") } else {
                        match job.work {
                            TwinWork::Analyze => lang.t("Анализируем оригиналы…", "Analyzing originals…"),
                            TwinWork::Compare => lang.t("Строим один кадр A/B…", "Rendering one A/B frame…"),
                            TwinWork::VerifyApply => lang.t("Проверяем источники перед применением…", "Rechecking sources before apply…"),
                        }
                    });
                    if ui.add_enabled(!cancelling, egui::Button::new(lang.t("Отменить задачу", "Cancel task"))).clicked() {
                        action = Some(Action::CancelTwin);
                    }
                }
            });
            if let Some(working) = twin.working.as_mut() {
                ui.separator();
                if available.structural_stale {
                    ui.label(Rich::new(lang.t(
                        "Данные не соответствуют текущему стыку. Снова измерьте стороны A/B.",
                        "The measurements no longer match this seam. Measure both sides again."
                    )).small().color(C::LIGHT_RED));
                }
                let width = ui.available_width();
                if width >= 650.0 {
                    ui.horizontal(|ui| {
                        let card_width = 0.5 * (width - 2.0 * ui.spacing().item_spacing.x).max(0.0);
                        ui.vertical(|ui| { ui.set_max_width(card_width); twin_side_card(ui, "A", &working.a, lang); });
                        ui.vertical(|ui| { ui.set_max_width(card_width); twin_side_card(ui, "B", &working.b, lang); });
                    });
                } else {
                    twin_side_card(ui, "A", &working.a, lang);
                    twin_side_card(ui, "B", &working.b, lang);
                }
                ui.weak(lang.t(
                    "PTS относятся к окнам анализа после поиска в файле, не к исходной эпохе контейнера. Перед применением исходники проверяются ещё раз.",
                    "PTS are in the seeked decoder window, not the container epoch. Source fingerprints are checked again before apply."
                ));
                let mut strength = working.strength * 100.0;
                let mut phase_x = working.phase_x * 100.0;
                let mut phase_y = working.phase_y * 100.0;
                let mut edited = false;
                ui.add_enabled_ui(can_work && !available.structural_stale, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(lang.t("Сила, %", "Strength, %"));
                        edited |= ui.add(egui::DragValue::new(&mut strength).range(0.0..=100.0)
                            .speed(1.0).fixed_decimals(1)).changed();
                        ui.label(lang.t("Фаза X, %", "Phase X, %"));
                        edited |= ui.add(egui::DragValue::new(&mut phase_x).range(-5.0..=5.0)
                            .speed(0.1).fixed_decimals(2)).changed();
                        ui.label(lang.t("Фаза Y, %", "Phase Y, %"));
                        edited |= ui.add(egui::DragValue::new(&mut phase_y).range(-5.0..=5.0)
                            .speed(0.1).fixed_decimals(2)).changed();
                    });
                });
                if edited {
                    if let Some((strength, phase_x, phase_y)) = twin_parameters(strength, phase_x, phase_y) {
                        if (strength, phase_x, phase_y) != (working.strength, working.phase_x, working.phase_y) {
                            (working.strength, working.phase_x, working.phase_y) = (strength, phase_x, phase_y);
                            twin.reviewed = None;
                            twin.status = Some((lang.t("Черновик изменён. Постройте кадр A/B заново.", "Draft changed. Render a fresh A/B frame.").into(), false));
                        }
                    }
                }
                ui.weak(lang.t(
                    "Фаза в процентах от размера холста; 0% силы оставляет обычный граф.",
                    "Phase is a percentage of canvas dimensions; 0% strength leaves the ordinary graph."
                ));
                if ui.add_enabled(can_work && !available.structural_stale, egui::Button::new(lang.t("Кадр до и после", "Render before and after")))
                    .on_hover_text(lang.t(
                        "Один настоящий кадр из общего рендера, не воспроизведение. До 30 с проекта; без звука.",
                        "One real frame from the shared compositor, not playback. Projects up to 30 s; no audio."
                    )).clicked() {
                    action = Some(Action::CompareTwin);
                }
                if let Some(frame) = &twin.reviewed {
                    ui.weak(format!("{} {} · {} fps", lang.t("Кадр", "Frame"), frame.frame, frame.fps));
                    twin_images(ui, frame, lang);
                }
            } else {
                ui.weak(lang.t("В черновике пока нет измерений. Низкая фактура, склейки и большие разрывы могут привести к отказу.",
                    "No measurements are staged yet. Low texture, scene cuts and large gaps may be rejected."));
            }
        });
    if let Some((message, error)) = &twin.status {
        ui.label(Rich::new(message).small().color(if *error {
            C::LIGHT_RED
        } else {
            design::MINT
        }));
    }
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if ui.button(lang.t("Закрыть", "Close")).clicked() {
            action = Some(Action::Close);
        }
        if (twin.working.is_some() || twin.job.is_some())
            && ui
                .button(lang.t("Отклонить черновик", "Discard draft"))
                .on_hover_text(lang.t(
                    "Не изменяет установленный переход.",
                    "Keeps the applied transition unchanged.",
                ))
                .clicked()
        {
            action = Some(Action::RejectTwin);
        }
        let approved = available.issue.is_none()
            && !available.structural_stale
            && available.changed
            && !available.exporter_busy
            && twin.job.is_none()
            && twin.has_review();
        if ui
            .add_enabled(
                approved,
                egui::Button::new(
                    Rich::new(lang.t("Применить Twin Drift", "Apply Twin Drift"))
                        .strong()
                        .color(design::MINT),
                )
                .fill(design::MINT_DARK)
                .stroke(Stroke::new(1.0_f32, design::MINT.gamma_multiply(0.65))),
            )
            .on_disabled_hover_text(lang.t(
                "Нужен кадр A/B текущего изменённого черновика.",
                "Render the current changed draft's A/B frame first.",
            ))
            .clicked()
        {
            action = Some(Action::ApplyTwin);
        }
        if available.installed
            && ui
                .add_enabled(
                    available.can_clear && twin.job.is_none(),
                    egui::Button::new(lang.t("Убрать Twin Drift", "Clear Twin Drift")),
                )
                .on_hover_text(lang.t(
                    "Удаляет только согласование. Обычный граф останется, действие отменяемо.",
                    "Removes the matching only. Keeps the graph and supports Undo.",
                ))
                .clicked()
        {
            action = Some(Action::ClearTwin);
        }
    });
    action
}

fn twin_parameters(strength: f32, x: f32, y: f32) -> Option<(f32, f32, f32)> {
    if !(0.0..=100.0).contains(&strength)
        || !(-5.0..=5.0).contains(&x)
        || !(-5.0..=5.0).contains(&y)
    {
        return None;
    }
    Some((strength / 100.0, x / 100.0, y / 100.0))
}

fn twin_side_card(ui: &mut egui::Ui, label: &str, side: &MotionTransitionSide, lang: Language) {
    let last = i128::from(side.observed.first_pts)
        + i128::from(side.observed.ticks.last().copied().unwrap_or(0));
    ui.group(|ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                Rich::new(format!("{label} · #{}", side.clip_id))
                    .strong()
                    .color(design::MINT),
            );
            ui.weak(format!(
                "{} {:.0}%",
                lang.t("доверие", "confidence"),
                side.confidence * 100.0
            ));
        });
        ui.weak(format!(
            "{} [{}, {}) {} · {} [{}, {}) {}",
            lang.t("Обрезка", "Trim"),
            side.in_ms,
            side.out_ms,
            lang.t("мс", "ms"),
            lang.t("анализ", "analysis"),
            side.seek_ms,
            side.seek_ms.saturating_add(side.window_ms),
            lang.t("мс", "ms")
        ));
        ui.label(
            Rich::new(format!(
                "PTS {}..{last} · {}/{} {} · {} {}",
                side.observed.first_pts,
                side.observed.time_base_num,
                side.observed.time_base_den,
                lang.t("с/тик", "s/tick"),
                side.observed.ticks.len(),
                lang.t("кадров", "frames")
            ))
            .small()
            .monospace(),
        );
        ui.weak(format!(
            "XY {:+.4} / {:+.4} {} · {} {:.4} · {}×{}",
            side.vx,
            side.vy,
            lang.t("доли/с", "fractions/s"),
            lang.t("остаток", "residual"),
            side.residual,
            side.fit_width,
            side.fit_height
        ));
    });
}

fn twin_images(ui: &mut egui::Ui, frame: &TwinFrame, lang: Language) {
    let width = ui.available_width();
    let card = |ui: &mut egui::Ui, title, texture: &egui::TextureHandle, limit: f32| {
        ui.label(Rich::new(title).small().strong().color(design::TITLE));
        let native = texture.size_vec2();
        let scale = (limit / native.x).min(158.0 / native.y).min(1.0);
        ui.add(egui::Image::new((texture.id(), native * scale)));
    };
    if width >= 444.0 {
        let limit = (width - ui.spacing().item_spacing.x) * 0.5;
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                card(
                    ui,
                    lang.t("Обычный граф", "Ordinary graph"),
                    &frame.before,
                    limit,
                )
            });
            ui.vertical(|ui| {
                card(
                    ui,
                    lang.t("Черновик Twin Drift", "Twin Drift draft"),
                    &frame.after,
                    limit,
                )
            });
        });
    } else {
        card(
            ui,
            lang.t("Обычный граф", "Ordinary graph"),
            &frame.before,
            width,
        );
        card(
            ui,
            lang.t("Черновик Twin Drift", "Twin Drift draft"),
            &frame.after,
            width,
        );
    }
}

fn program_panel(
    ui: &mut egui::Ui,
    texture: Option<&egui::TextureHandle>,
    at: u64,
    saved: bool,
    lang: Language,
    height: f32,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label(Rich::new(lang.t("Программа", "Program")).strong());
        ui.label(
            Rich::new(format!("{}{}", at, lang.t(" мс", " ms")))
                .monospace()
                .small()
                .color(MUTE),
        );
        ui.label(
            Rich::new(if saved {
                lang.t("Применённый граф", "Applied graph")
            } else {
                lang.t("Текущий монтаж, не черновик", "Current edit, not the draft")
            })
            .small()
            .color(if saved { design::MINT } else { MUTE }),
        );
    });
    let (outer, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), height), Sense::hover());
    let p = ui.painter_at(outer);
    p.rect_filled(outer, 4.0, design::MONITOR);
    if let Some(texture) = texture {
        let native = texture.size_vec2();
        let scale = (outer.width() / native.x).min(outer.height() / native.y);
        p.image(
            texture.id(),
            Rect::from_center_size(outer.center(), native * scale),
            Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            C::WHITE,
        );
    } else {
        p.text(
            outer.center(),
            Align2::CENTER_CENTER,
            lang.t(
                "Кадр программы ещё не готов",
                "The program frame is not ready yet",
            ),
            FontId::proportional(14.0),
            MUTE,
        );
    }
}

fn inputs(kind: GraphNodeKind) -> Vec<PortRef> {
    match kind {
        GraphNodeKind::Crossfade { a, b, weight } => vec![a, b, weight],
        GraphNodeKind::Reveal { progress, .. } => vec![progress],
        GraphNodeKind::WeightCombine { a, b, .. } => vec![a, b],
        _ => Vec::new(),
    }
}
fn node_type(kind: GraphNodeKind, lang: Language) -> &'static str {
    match kind {
        GraphNodeKind::SourceA => lang.t("Источник A", "Source A"),
        GraphNodeKind::SourceB => lang.t("Источник B", "Source B"),
        GraphNodeKind::Progress { .. } => lang.t("Прогресс", "Progress"),
        GraphNodeKind::Constant { .. } => lang.t("Константа", "Constant"),
        GraphNodeKind::Reveal { .. } => lang.t("Раскрытие", "Reveal"),
        GraphNodeKind::Crossfade { .. } => lang.t("Смешивание", "Blend"),
        GraphNodeKind::WeightCombine { .. } => lang.t("Две маски", "Two masks"),
    }
}
fn port_name(port: OutputPort, lang: Language) -> &'static str {
    match port {
        OutputPort::Rgba => "RGBA",
        OutputPort::Weight => lang.t("ВЕС", "WEIGHT"),
    }
}
fn port_color(port: OutputPort) -> C {
    match port {
        OutputPort::Rgba => design::VIDEO,
        OutputPort::Weight => design::MINT,
    }
}

fn ranks(graph: &TransitionGraph) -> BTreeMap<NodeId, usize> {
    fn get(
        id: NodeId,
        graph: &TransitionGraph,
        memo: &mut BTreeMap<NodeId, usize>,
        stack: &mut BTreeSet<NodeId>,
    ) -> usize {
        if let Some(rank) = memo.get(&id) {
            return *rank;
        }
        if !stack.insert(id) {
            return 0;
        }
        let rank = graph
            .nodes
            .iter()
            .find(|node| node.id == id)
            .into_iter()
            .flat_map(|node| inputs(node.kind))
            .map(|source| 1 + get(source.node, graph, memo, stack))
            .max()
            .unwrap_or(0);
        stack.remove(&id);
        memo.insert(id, rank);
        rank
    }
    let mut ranks = BTreeMap::new();
    for node in &graph.nodes {
        get(node.id, graph, &mut ranks, &mut BTreeSet::new());
    }
    ranks
}

fn graph_canvas(
    ui: &mut egui::Ui,
    graph: &TransitionGraph,
    selected: &mut Pick,
    lang: Language,
    viewport: f32,
    wiring: Option<WirePaint>,
) -> (Rect, Option<CanvasEvent>) {
    ui.horizontal_wrapped(|ui| {
        ui.label(Rich::new(lang.t("Граф перехода", "Transition graph")).strong());
        for port in [OutputPort::Rgba, OutputPort::Weight] {
            ui.label(
                Rich::new(port_name(port, lang))
                    .small()
                    .monospace()
                    .color(port_color(port)),
            );
        }
        ui.label(
            Rich::new(lang.t("Выберите узел", "Select a node"))
                .small()
                .color(MUTE),
        );
    });
    let available = ui.available_width();
    let ranks = ranks(graph);
    let output_rank = ranks.values().max().copied().unwrap_or(0) + 1;
    let mut rows = vec![0; output_rank + 1];
    let mut tiles = BTreeMap::new();
    for node in &graph.nodes {
        let x = ranks.get(&node.id).copied().unwrap_or(0);
        let y = rows[x];
        rows[x] += 1;
        tiles.insert(node.id, (x, y));
    }
    let row_count = rows.into_iter().max().unwrap_or(1);
    let step_x = if graph.has_weight_combine() {
        132.0
    } else {
        STEP_X
    };
    let content = egui::vec2(
        (output_rank as f32 * step_x + NODE_W + 28.0).max(available - 13.0),
        (row_count as f32 * STEP_Y + 20.0).max(viewport - 12.0),
    );
    let scrolled = egui::ScrollArea::both()
        .id_salt("transition17.graph")
        .max_width(available)
        .max_height(viewport)
        // The horizontal split's child starts with only one row of available
        // height. Reserve the graph viewport instead of egui's 64 px fallback.
        .min_scrolled_height(viewport)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let (bounds, _) = ui.allocate_exact_size(content, Sense::hover());
            let p = ui.painter_at(bounds);
            p.rect_filled(bounds, 4.0, design::MONITOR);
            for x in (8..bounds.width() as usize).step_by(18) {
                for y in (8..bounds.height() as usize).step_by(18) {
                    p.circle_filled(
                        bounds.min + egui::vec2(x as f32, y as f32),
                        0.75,
                        design::LINE.gamma_multiply(0.60),
                    );
                }
            }
            let tile = |x: usize, y: usize| {
                let count = tiles.values().filter(|(col, _)| *col == x).count().max(1);
                let free = (content.y - count as f32 * STEP_Y).max(16.0);
                Rect::from_min_size(
                    bounds.min
                        + egui::vec2(13.0 + x as f32 * step_x, free * 0.48 + y as f32 * STEP_Y),
                    egui::vec2(NODE_W, NODE_H),
                )
            };
            let output = tile(output_rank, 0);
            let wire = |from: PortRef, dest: Rect, idx: usize, count: usize, target: Option<WireTarget>| {
                if let Some(&(x, y)) = tiles.get(&from.node) {
                    let src = tile(x, y);
                    let a = egui::pos2(src.right(), src.center().y);
                    let b = egui::pos2(
                        dest.left(),
                        dest.top() + NODE_H * (idx + 1) as f32 / (count + 1) as f32,
                    );
                    let gap = ((b.x - a.x) * 0.52).clamp(14.0, 49.0);
                    let col = port_color(from.port);
                    let highlighted = wiring.zip(target).is_some_and(|(paint, target)|
                        paint.highlights(from, target));
                    p.add(egui::epaint::CubicBezierShape::from_points_stroke(
                        [a, a + egui::vec2(gap, 0.0), b - egui::vec2(gap, 0.0), b],
                        false,
                        C::TRANSPARENT,
                        Stroke::new(
                            if highlighted { 2.45_f32 } else { 1.55_f32 },
                            if highlighted { col } else { col.gamma_multiply(0.82) },
                        ),
                    ));
                    p.circle_filled(b, 3.2, col);
                }
            };
            for node in &graph.nodes {
                let &(x, y) = tiles.get(&node.id).unwrap_or(&(0, 0));
                let dest = tile(x, y);
                let list = inputs(node.kind);
                for (idx, source) in list.iter().copied().enumerate() {
                    let target = wire_ui::node_ports(node).get(idx).map(|make| make(node.id));
                    wire(source, dest, idx, list.len(), target);
                }
            }
            wire(graph.output, output, 0, 1, Some(WireTarget::Output));
            let mut draw = |rect: Rect, key: Pick, head: &str, desc: &str, port: OutputPort| {
                let id = match key {
                    Pick::Node(id) => id.0,
                    Pick::Output => 0,
                };
                let response = ui
                    .interact(
                        if wiring.is_some() { rect.shrink2(egui::vec2(8.0, 0.0)) } else { rect },
                        ui.id().with(("transition17.tile", id)),
                        Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if response.clicked() {
                    *selected = key
                }
                let active = *selected == key;
                p.rect_filled(
                    rect,
                    4.0,
                    if active {
                        design::MINT_DARK
                    } else {
                        design::SURFACE
                    },
                );
                p.rect_stroke(
                    rect,
                    4.0,
                    Stroke::new(
                        1.0_f32,
                        if active || response.hovered() {
                            design::MINT
                        } else {
                            design::LINE
                        },
                    ),
                    egui::StrokeKind::Inside,
                );
                p.text(
                    rect.left_top() + egui::vec2(8.0, 8.0),
                    Align2::LEFT_TOP,
                    head,
                    FontId::proportional(12.5),
                    design::TEXT,
                );
                p.text(
                    rect.left_bottom() + egui::vec2(8.0, -7.0),
                    Align2::LEFT_BOTTOM,
                    desc,
                    FontId::monospace(9.5),
                    port_color(port),
                );
                if key != Pick::Output {
                    p.circle_filled(
                        egui::pos2(rect.right(), rect.center().y),
                        3.3,
                        port_color(port),
                    );
                }
            };
            for node in &graph.nodes {
                let &(x, y) = tiles.get(&node.id).unwrap_or(&(0, 0));
                let port = node.kind.output_port();
                let mut desc = format!("#{}  {}", node.id.0, port_name(port, lang));
                if let GraphNodeKind::WeightCombine { op, .. } = node.kind {
                    desc.push_str(match op {
                        WeightCombineOp::Min => " · MIN",
                        WeightCombineOp::Max => " · MAX",
                    });
                }
                draw(
                    tile(x, y),
                    Pick::Node(node.id),
                    node_type(node.kind, lang),
                    &desc,
                    port,
                );
            }
            draw(
                output,
                Pick::Output,
                lang.t("Выход", "Output"),
                "RGBA",
                OutputPort::Rgba,
            );
            wiring.and_then(|paint| wire_ui::draw_canvas_ports(ui, &p, graph, &tiles, &tile, output, lang, paint))
        });
    (scrolled.inner_rect, scrolled.inner)
}

fn depends_on(graph: &TransitionGraph, candidate: NodeId, target: NodeId) -> bool {
    let mut stack = vec![candidate];
    let mut found = BTreeSet::new();
    while let Some(id) = stack.pop() {
        if id == target {
            return true;
        }
        if found.insert(id) {
            if let Some(node) = graph.nodes.iter().find(|node| node.id == id) {
                stack.extend(
                    inputs(node.kind)
                        .into_iter()
                        .map(|reference| reference.node),
                );
            }
        }
    }
    false
}
fn link_choices(graph: &TransitionGraph, port: OutputPort, dest: Option<NodeId>) -> Vec<PortRef> {
    graph
        .nodes
        .iter()
        .filter(|node| node.kind.output_port() == port)
        .filter(|node| dest.is_none_or(|id| !depends_on(graph, node.id, id)))
        .map(|node| match port {
            OutputPort::Rgba => PortRef::rgba(node.id),
            OutputPort::Weight => PortRef::weight(node.id),
        })
        .collect()
}
fn label_ref(graph: &TransitionGraph, reference: PortRef, lang: Language) -> String {
    graph
        .nodes
        .iter()
        .find(|node| node.id == reference.node)
        .map_or_else(
            || format!("#{}", reference.node.0),
            |node| format!("#{} {}", node.id.0, node_type(node.kind, lang)),
        )
}
fn port_editor(
    ui: &mut egui::Ui,
    graph: &TransitionGraph,
    dest: Option<NodeId>,
    key: &str,
    label: &str,
    reference: &mut PortRef,
    port: OutputPort,
    lang: Language,
) {
    ui.label(
        Rich::new(format!("{label} / {}", port_name(port, lang)))
            .small()
            .color(port_color(port)),
    );
    egui::ComboBox::from_id_salt(("transition17.link", dest.map(|id| id.0), key))
        .selected_text(label_ref(graph, *reference, lang))
        .width(ui.available_width().min(244.0))
        .show_ui(ui, |ui| {
            for source in link_choices(graph, port, dest) {
                ui.selectable_value(reference, source, label_ref(graph, source, lang));
            }
        });
}

#[derive(Clone, Copy)]
enum NewKind {
    Progress,
    Constant,
    Reveal,
    Blend,
    WeightCombine,
}

fn insert_node(graph: &mut TransitionGraph, choice: NewKind) -> Option<NodeId> {
    if graph.nodes.len() >= MAX_GRAPH_NODES {
        return None;
    }
    let id = (1..=MAX_GRAPH_NODES as u16 + 1)
        .map(NodeId)
        .find(|id| graph.nodes.iter().all(|node| node.id != *id))?;
    let weight = || {
        link_choices(graph, OutputPort::Weight, None)
            .first()
            .copied()
    };
    let rgba = |predicate: fn(GraphNodeKind) -> bool| {
        graph
            .nodes
            .iter()
            .find(|node| predicate(node.kind))
            .map(|node| PortRef::rgba(node.id))
    };
    let kind = match choice {
        NewKind::Progress => GraphNodeKind::Progress {
            ease: GraphEase::Linear,
        },
        NewKind::Constant => GraphNodeKind::Constant { value: 0.5 },
        NewKind::Reveal => {
            let progress = weight()?;
            // Reveal is in graph schema v2; legacy presets remain v1 unless
            // this new operation is explicitly added.
            graph.version = graph.version.max(2);
            GraphNodeKind::Reveal {
                progress,
                shape: RevealShape::LeftToRight,
                feather: 0.10,
            }
        }
        NewKind::Blend => GraphNodeKind::Crossfade {
            a: rgba(|kind| matches!(kind, GraphNodeKind::SourceA))?,
            b: rgba(|kind| matches!(kind, GraphNodeKind::SourceB))?,
            weight: weight()?,
        },
        NewKind::WeightCombine => {
            // Prefer authored spatial masks, then other distinct Weight
            // outputs. The node can be wired to a Blend in a separate edit.
            let mut choices = graph
                .nodes
                .iter()
                .filter(|n| matches!(n.kind, GraphNodeKind::Reveal { .. }))
                .chain(graph.nodes.iter().filter(|n| {
                    n.kind.output_port() == OutputPort::Weight
                        && !matches!(n.kind, GraphNodeKind::Reveal { .. })
                }))
                .map(|n| PortRef::weight(n.id));
            GraphNodeKind::WeightCombine {
                a: choices.next()?,
                b: choices.next()?,
                op: WeightCombineOp::Min,
            }
        }
    };
    graph.nodes.push(GraphNode { id, kind });
    Some(id)
}
fn removable(graph: &TransitionGraph, id: NodeId) -> bool {
    graph.output.node != id
        && graph
            .nodes
            .iter()
            .find(|node| node.id == id)
            .is_some_and(|node| {
                !matches!(node.kind, GraphNodeKind::SourceA | GraphNodeKind::SourceB)
            })
        && !graph
            .nodes
            .iter()
            .any(|node| inputs(node.kind).iter().any(|source| source.node == id))
}
fn shape_label(shape: RevealShape, lang: Language) -> &'static str {
    match shape {
        RevealShape::LeftToRight => lang.t("Слева направо", "Left to right"),
        RevealShape::RightToLeft => lang.t("Справа налево", "Right to left"),
        RevealShape::TopToBottom => lang.t("Сверху вниз", "Top to bottom"),
        RevealShape::BottomToTop => lang.t("Снизу вверх", "Bottom to top"),
        RevealShape::Diagonal => lang.t("По диагонали", "Diagonal"),
        RevealShape::Radial => lang.t("Из центра", "Radial"),
    }
}

// Narrow canonicalization and optimistic validation at the editable boundary.
fn weight_graph_edit(preset: &mut TransitionPreset, previous: &TransitionGraph) -> Result<bool> {
    if preset.graph == *previous
        || !(previous.has_weight_combine() || preset.graph.has_weight_combine())
    {
        return Ok(false);
    }
    let saved_version = preset.version;
    preset.sync_graph_envelope();
    if let Err(error) = preset.validate() {
        preset.graph = previous.clone();
        preset.version = saved_version;
        return Err(error);
    }
    Ok(true)
}

fn property_panel(
    ui: &mut egui::Ui,
    preset: &mut TransitionPreset,
    selected: &mut Pick,
    lang: Language,
    status: &mut Option<(String, bool)>,
) -> Option<Action> {
    ui.label(Rich::new(lang.t("Свойства", "Properties")).strong());
    ui.add(
        egui::TextEdit::singleline(&mut preset.name)
            .desired_width(ui.available_width())
            .char_limit(80)
            .hint_text(lang.t("Имя пресета", "Preset name")),
    );
    // At most 64 nodes. Preserve the last coherent draft if a combine edit
    // would violate reachability, the render budget or an envelope invariant.
    let before = preset.graph.clone();
    let before_pick = *selected;
    let animated = preset.animation.is_some();
    let published = &preset.published;
    let graph = &mut preset.graph;
    let current = match *selected {
        Pick::Output => lang.t("Выход", "Output").to_owned(),
        Pick::Node(id) => graph.nodes.iter().find(|node| node.id == id).map_or_else(
            || format!("#{}", id.0),
            |node| format!("#{} {}", id.0, node_type(node.kind, lang)),
        ),
    };
    egui::ComboBox::from_id_salt("transition17.current_node")
        .selected_text(current)
        .width(ui.available_width())
        .show_ui(ui, |ui| {
            ui.selectable_value(selected, Pick::Output, lang.t("Выход", "Output"));
            for node in &graph.nodes {
                ui.selectable_value(
                    selected,
                    Pick::Node(node.id),
                    format!("#{} {}", node.id.0, node_type(node.kind, lang)),
                );
            }
        });
    ui.separator();
    match *selected {
        Pick::Output => {
            let mut output = graph.output;
            port_editor(
                ui,
                graph,
                None,
                "output",
                lang.t("Выход", "Output"),
                &mut output,
                OutputPort::Rgba,
                lang,
            );
            graph.output = output;
        }
        Pick::Node(id) => {
            if let Some(index) = graph.nodes.iter().position(|node| node.id == id) {
                let mut kind = graph.nodes[index].kind;
                match &mut kind {
                    GraphNodeKind::SourceA => {
                        ui.label(
                            lang.t("Кадр уходящего клипа A.", "Frame from the outgoing clip A."),
                        );
                    }
                    GraphNodeKind::SourceB => {
                        ui.label(
                            lang.t("Кадр входящего клипа B.", "Frame from the incoming clip B."),
                        );
                    }
                    GraphNodeKind::Progress { ease } => {
                        ui.label(lang.t("Ход времени", "Easing"));
                        ui.horizontal_wrapped(|ui| {
                            ui.selectable_value(
                                ease,
                                GraphEase::Linear,
                                lang.t("Линейно", "Linear"),
                            );
                            ui.selectable_value(
                                ease,
                                GraphEase::Smooth,
                                lang.t("Плавно", "Smooth"),
                            );
                        });
                    }
                    GraphNodeKind::Constant { value } => {
                        ui.label(lang.t("Постоянный вес", "Constant weight"));
                        exact_numeric(ui, value, 1.0, 0.002);
                    }
                    GraphNodeKind::Reveal {
                        progress,
                        shape,
                        feather,
                    } => {
                        port_editor(
                            ui,
                            graph,
                            Some(id),
                            "progress",
                            lang.t("Прогресс", "Progress"),
                            progress,
                            OutputPort::Weight,
                            lang,
                        );
                        ui.label(lang.t("Форма раскрытия", "Reveal shape"));
                        egui::ComboBox::from_id_salt(("transition17.shape", id.0))
                            .selected_text(shape_label(*shape, lang))
                            .width(ui.available_width().min(244.0))
                            .show_ui(ui, |ui| {
                                for candidate in [
                                    RevealShape::LeftToRight,
                                    RevealShape::RightToLeft,
                                    RevealShape::TopToBottom,
                                    RevealShape::BottomToTop,
                                    RevealShape::Diagonal,
                                    RevealShape::Radial,
                                ] {
                                    ui.selectable_value(
                                        shape,
                                        candidate,
                                        shape_label(candidate, lang),
                                    );
                                }
                            });
                        ui.label(lang.t("Растушёвка", "Feather"));
                        let mut percent = *feather * 100.0;
                        ui.horizontal_wrapped(|ui| {
                            if exact_numeric(ui, &mut percent, 25.0, 0.15) {
                                *feather = percent / 100.0;
                            }
                            ui.weak("%");
                        });
                    }
                    GraphNodeKind::WeightCombine { a, b, op } => {
                        ui.horizontal_wrapped(|ui| {
                            ui.selectable_value(
                                op,
                                WeightCombineOp::Min,
                                lang.t("Пересечение (Min)", "Intersection (Min)"),
                            );
                            ui.selectable_value(
                                op,
                                WeightCombineOp::Max,
                                lang.t("Объединение (Max)", "Union (Max)"),
                            );
                        });
                        ui.weak(match op {
                            WeightCombineOp::Min => lang.t(
                                "Берёт меньший вес в каждой точке.",
                                "Takes the smaller weight at each pixel.",
                            ),
                            WeightCombineOp::Max => lang.t(
                                "Берёт больший вес в каждой точке.",
                                "Takes the larger weight at each pixel.",
                            ),
                        });
                        port_editor(
                            ui,
                            graph,
                            Some(id),
                            "mask1",
                            lang.t("Маска 1", "Mask 1"),
                            a,
                            OutputPort::Weight,
                            lang,
                        );
                        port_editor(
                            ui,
                            graph,
                            Some(id),
                            "mask2",
                            lang.t("Маска 2", "Mask 2"),
                            b,
                            OutputPort::Weight,
                            lang,
                        );
                    }
                    GraphNodeKind::Crossfade { a, b, weight } => {
                        port_editor(
                            ui,
                            graph,
                            Some(id),
                            "a",
                            lang.t("Вход A", "Input A"),
                            a,
                            OutputPort::Rgba,
                            lang,
                        );
                        port_editor(
                            ui,
                            graph,
                            Some(id),
                            "b",
                            lang.t("Вход B", "Input B"),
                            b,
                            OutputPort::Rgba,
                            lang,
                        );
                        port_editor(
                            ui,
                            graph,
                            Some(id),
                            "weight",
                            lang.t("Вес B", "B weight"),
                            weight,
                            OutputPort::Weight,
                            lang,
                        );
                    }
                }
                graph.nodes[index].kind = kind;
                if ui
                    .add_enabled(
                        removable(graph, id)
                            && !published.iter().any(|parameter| parameter.node == id),
                        egui::Button::new(lang.t("Удалить узел", "Remove node")),
                    )
                    .on_disabled_hover_text(lang.t(
                        "Сначала отключите связи и снимите публикацию. Источники A/B не удаляются.",
                        "Disconnect uses and unpublish first. Sources A/B cannot be removed.",
                    ))
                    .clicked()
                {
                    graph.nodes.remove(index);
                    *selected = Pick::Output;
                }
            }
        }
    }
    ui.separator();
    let weight_count = graph
        .nodes
        .iter()
        .filter(|n| n.kind.output_port() == OutputPort::Weight)
        .count();
    let has_weight = weight_count != 0;
    let can_add = graph.nodes.len() < MAX_GRAPH_NODES;
    ui.add_enabled_ui(can_add, |ui| {
        ui.menu_button(lang.t("Добавить узел", "Add node"), |ui| {
            for (choice, label, enabled) in [
                (NewKind::Progress, lang.t("Прогресс", "Progress"), true),
                (NewKind::Constant, lang.t("Константа", "Constant"), true),
                (NewKind::Reveal, lang.t("Раскрытие", "Reveal"), has_weight),
                (NewKind::Blend, lang.t("Смешивание", "Blend"), has_weight),
                (
                    NewKind::WeightCombine,
                    lang.t("Две маски", "Two masks"),
                    weight_count >= 2 && !animated,
                ),
            ] {
                let response = ui.add_enabled(enabled, egui::Button::new(label));
                let response = if matches!(choice, NewKind::WeightCombine) {
                    response.on_disabled_hover_text(if animated {
                        lang.t(
                            "Сначала уберите кривую в «Быстрых параметрах».",
                            "Clear the curve in Quick parameters first.",
                        )
                    } else {
                        lang.t(
                            "Сначала добавьте два узла с выходом «Вес».",
                            "Add two nodes with Weight outputs first.",
                        )
                    })
                } else {
                    response
                };
                if response.clicked() {
                    if let Some(id) = insert_node(graph, choice) {
                        *selected = Pick::Node(id);
                    }
                    ui.close_menu();
                }
            }
        });
    });
    ui.label(
        Rich::new(format!(
            "{}/{} {}",
            graph.nodes.len(),
            MAX_GRAPH_NODES,
            lang.t("узлов", "nodes")
        ))
        .small()
        .color(MUTE),
    );
    if *graph != before
        && published.iter().any(|parameter| {
            !depends_on(graph, graph.output.node, parameter.node)
                || graph_knob_value(
                    graph,
                    Knob {
                        node: parameter.node,
                        field: parameter.field,
                    },
                )
                .is_none()
        })
    {
        *graph = before;
        *selected = before_pick;
        *status = Some((lang.t(
            "Нельзя отключить опубликованный параметр. Снимите публикацию в «Быстрых параметрах».",
            "Unpublish the exposed parameter in Quick parameters before disconnecting it."
        ).into(), true));
    } else {
        match weight_graph_edit(preset, &before) {
            Ok(true) => *status = None,
            Ok(false) => {}
            Err(error) => {
                *selected = before_pick;
                *status = Some((
                    format!(
                        "{}: {error:#}",
                        lang.t(
                            "Правка двух масок отклонена; граф не изменён",
                            "Two-masks edit rejected; graph unchanged",
                        )
                    ),
                    true,
                ));
            }
        }
    }
    let graph = &preset.graph;
    let published = &preset.published;
    if let Pick::Node(id) = *selected {
        if let Some(field) = graph
            .nodes
            .iter()
            .find(|node| node.id == id)
            .and_then(|node| match node.kind {
                GraphNodeKind::Constant { .. } => Some(PublishedField::ConstantValue),
                GraphNodeKind::Reveal { .. } => Some(PublishedField::RevealFeather),
                _ => None,
            })
        {
            let exists = published
                .iter()
                .any(|parameter| parameter.node == id && parameter.field == field);
            let available = !exists
                && published.len() < MAX_PUBLISHED_PARAMETERS
                && depends_on(graph, graph.output.node, id);
            if exists {
                ui.weak(lang.t(
                    "Опубликован в «Быстрых параметрах».",
                    "Exposed in Quick parameters.",
                ));
            } else if ui
                .add_enabled(
                    available,
                    egui::Button::new(lang.t("Опубликовать параметр", "Publish parameter")),
                )
                .on_disabled_hover_text(lang.t(
                    "Узел должен быть связан с выходом; максимум восемь параметров.",
                    "The node must reach the output; up to eight parameters.",
                ))
                .clicked()
            {
                return Some(Action::Publish(Knob { node: id, field }));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_form_uses_exact_normalized_half_open_integer_coordinates() {
        let rect = HoldRect {
            x0: 0,
            y0: 25,
            x1: 10_000,
            y1: 10_000,
        };
        let text = hold_fields(Some(OutgoingHold::FirstOverlapA { rect }));
        assert_eq!(text, ["0", "25", "10000", "10000"]);
        assert_eq!(hold_rect(&text), Some(rect));
        for bad in ["", "-1", "1.5", "1e2", "10001", " 12", "000001"] {
            let mut fields = text.clone();
            fields[0] = bad.into();
            assert!(hold_rect(&fields).is_none(), "{bad}");
        }
        let mut collapsed = text;
        collapsed[2] = "0".into();
        assert!(hold_rect(&collapsed).is_none());
    }

    #[test]
    fn hold_draft_accepts_matching_loaded_v6_but_not_a_replacement_graph() -> Result<()> {
        let before = TransitionPreset::keyframed_mix();
        let rect = hold_rect(&hold_fields(None)).unwrap();
        let mut loaded = before.clone();
        loaded.set_outgoing_hold(Some(OutgoingHold::FirstOverlapA { rect }))?;
        assert_eq!(loaded.version, 6);
        assert!(same_hold_baseline(&loaded, &before));
        assert!(!same_hold_baseline(&loaded, &TransitionPreset::iris()));
        let draft = Draft {
            seam: 1,
            duration_ms: 500,
            preset: loaded.clone(),
            original_transition: None,
            original_preset: Some(before.clone()),
        };
        assert!(draft.has_hold());
        let mut ui = HoldUi::default();
        let old_generation = ui.generation;
        ui.load(loaded.outgoing_hold);
        assert_ne!(ui.generation, old_generation);
        assert_eq!(hold_rect(&ui.fields), Some(rect));
        let stamped = ui.generation;
        ui.invalidate();
        assert_ne!(ui.generation, stamped);
        loaded.set_outgoing_hold(None)?;
        assert_eq!(loaded, before);
        Ok(())
    }

    #[test]
    fn paired_ui_sources_do_not_authorize_a_replacement_after_review() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let a = dir.path().join("A.mov");
        let b = dir.path().join("B.mov");
        let replacement = dir.path().join("same bytes.mov");
        std::fs::write(&a, b"authored A")?;
        std::fs::write(&b, b"authored B")?;
        std::fs::write(&replacement, b"authored B")?;
        let review = PairedReviewSources::capture(&a, &b)?;
        review.revalidate()?;
        let stamp = SourceStamp::read(&b)?;
        std::fs::rename(&b, dir.path().join("retired B.mov"))?;
        std::fs::rename(&replacement, &b)?;
        assert_eq!(SourceStamp::read(&b)?, stamp);
        assert!(review.revalidate().is_err());
        Ok(())
    }

    #[test]
    fn catalog_feather_is_exact_and_only_the_editable_copy_changes() -> Result<()> {
        let entry = get_catalog("ember-rise").context("missing registry entry")?;
        let before = entry.preset()?;
        let feather = before
            .published_value(FEATHER_NODE, PublishedField::RevealFeather)
            .unwrap();
        let original = CatalogValues::new(entry.id, feather);
        let edited = CatalogValues::new(entry.id, 0.123456_f32);
        assert_ne!(original, edited);
        assert_eq!(edited.feather().to_bits(), 0.123456_f32.to_bits());
        assert_eq!(
            entry
                .edited(edited.feather())?
                .published_value(FEATHER_NODE, PublishedField::RevealFeather),
            Some(edited.feather())
        );
        assert_eq!(entry.preset()?, before);
        Ok(())
    }

    #[test]
    fn reviewed_original_must_still_be_the_same_disk_object() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let original = dir.path().join("same-content.mp4");
        let replacement = dir.path().join("replacement.mp4");
        std::fs::write(&original, b"unchanged fixture content")?;
        std::fs::write(&replacement, b"unchanged fixture content")?;
        let held = CatalogSource::read(&original)?;
        held.verify(&original, &AtomicBool::new(false))?;
        std::fs::rename(&original, dir.path().join("prior.mp4"))?;
        std::fs::rename(&replacement, &original)?;
        assert_eq!(held.content, SourceStamp::read(&original)?);
        assert!(held.quick(&original).is_err());
        Ok(())
    }

    #[test]
    fn published_preview_admits_exactly_one_installed_scalar() -> Result<()> {
        let bare = TransitionPreset::sweep();
        let node = bare
            .graph
            .nodes
            .iter()
            .find(|node| matches!(node.kind, GraphNodeKind::Reveal { .. }))
            .unwrap()
            .id;
        let knob = Knob {
            node,
            field: PublishedField::RevealFeather,
        };
        let mut exposed = bare.clone();
        exposed.publish_parameter(PublishedParameter {
            node,
            field: knob.field,
            label: "Edge".into(),
        })?;
        assert_eq!(bare.graph, exposed.graph);
        let installed = Transition {
            after_id: 7,
            kind: TransitionKind::Graph,
            duration_ms: 600,
        };
        let mut draft = Draft {
            seam: 7,
            duration_ms: 600,
            preset: exposed.clone(),
            original_transition: Some(installed),
            original_preset: Some(bare),
        };
        assert!(comparable_knob(&draft).is_none());
        draft.original_preset = Some(exposed.clone());
        draft
            .preset
            .set_published_value(node, knob.field, 0.1234567)?;
        assert!(comparable_knob(&draft) == Some(knob));
        draft
            .preset
            .set_published_label(node, knob.field, "A wider edge".into())?;
        assert!(comparable_knob(&draft).is_none());
        draft.preset.unpublish_parameter(node, knob.field)?;
        assert_eq!(graph_knob_value(&draft.preset.graph, knob), Some(0.1234567));
        Ok(())
    }

    #[test]
    fn passive_numeric_widgets_never_quantize_authored_scalar_or_percent() {
        let ctx = egui::Context::default();
        let mut weight = 0.12345671_f32;
        let mut feather = 0.11234567_f32;
        let before = (weight.to_bits(), feather.to_bits());
        let mut touched = false;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                touched |= exact_numeric(ui, &mut weight, 1.0, 0.002);
                let mut percent = feather * 100.0;
                if exact_numeric(ui, &mut percent, 25.0, 0.15) {
                    feather = percent / 100.0;
                    touched = true;
                }
            });
        });
        assert!(!touched);
        assert_eq!((weight.to_bits(), feather.to_bits()), before);
    }

    #[test]
    fn quick_curve_review_allows_only_one_existing_feather_curve_edit() -> Result<()> {
        let mut saved = TransitionPreset::sweep();
        let knob = Knob {
            node: saved
                .graph
                .nodes
                .iter()
                .find(|node| matches!(node.kind, GraphNodeKind::Reveal { .. }))
                .unwrap()
                .id,
            field: PublishedField::RevealFeather,
        };
        saved.publish_parameter(PublishedParameter {
            node: knob.node,
            field: knob.field,
            label: "Edge".into(),
        })?;
        let base = saved.published_value(knob.node, knob.field).unwrap();
        let mut draft = Draft {
            seam: 7,
            duration_ms: 600,
            preset: saved.clone(),
            original_transition: Some(Transition {
                after_id: 7,
                kind: TransitionKind::Graph,
                duration_ms: 600,
            }),
            original_preset: Some(saved.clone()),
        };
        assert!(comparable_curve(&draft).is_none());
        draft.preset.set_published_animation(
            knob.node,
            knob.field,
            Some(starter_curve(knob.field)),
        )?;
        assert!(quick_comparison(&draft, 250) == Some(QuickCompare::Curve(knob, 250)));
        assert_eq!(
            draft.preset.published_value(knob.node, knob.field),
            Some(base)
        );
        let scope = QuickScope {
            stamp: TwinStamp {
                rev: 1,
                seam: 7,
                file: None,
            },
            candidate: draft.preset.clone(),
            duration_ms: 600,
            comparison: QuickCompare::Curve(knob, 250),
        };
        assert!(scope.matches_draft(&draft) && scope.matches_inspection_time(250));
        assert!(!scope.matches_inspection_time(251));

        draft
            .preset
            .set_published_label(knob.node, knob.field, "new label".into())?;
        assert!(comparable_curve(&draft).is_none());
        assert!(!scope.matches_draft(&draft));
        draft.original_preset = Some(scope.candidate.clone());
        draft.preset = saved.clone();
        assert!(quick_comparison(&draft, 1000) == Some(QuickCompare::Curve(knob, 1000)));
        draft.duration_ms += 1;
        assert!(quick_comparison(&draft, 1000).is_none());
        Ok(())
    }

    #[test]
    fn curve_keys_preserve_endpoints_and_passive_input_is_exact() {
        let mut keys = starter_curve(PublishedField::RevealFeather);
        keys[1].value = 0.12345671;
        assert!(insert_curve_key(&mut keys));
        assert!(!insert_curve_key(&mut keys));
        assert_eq!(
            keys.iter().map(|key| key.at_permille).collect::<Vec<_>>(),
            [0, 250, 500, 1000]
        );
        assert!((keys[1].value * 2.0 - keys[2].value).abs() <= f32::EPSILON);
        let pivot = keys[2];
        let mut at = pivot.at_permille;
        let mut payload = pivot.value;
        let mut touched = false;
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                touched |= exact_permille(ui, &mut at, 251, 999);
                touched |= exact_numeric(ui, &mut payload, 0.25, 0.002);
            });
        });
        assert!(!touched);
        assert_eq!(at, pivot.at_permille);
        assert_eq!(payload.to_bits(), pivot.value.to_bits());
    }

    fn saved_mix_draft() -> (Draft, Knob) {
        let saved = TransitionPreset::keyframed_mix();
        let knob = Knob {
            node: NodeId(3),
            field: PublishedField::ConstantValue,
        };
        (
            Draft {
                seam: 7,
                duration_ms: 600,
                preset: saved.clone(),
                original_transition: Some(Transition {
                    after_id: 7,
                    kind: TransitionKind::Graph,
                    duration_ms: 600,
                }),
                original_preset: Some(saved),
            },
            knob,
        )
    }

    #[test]
    fn mix_curve_review_is_one_published_change_and_base_survives_clear() -> Result<()> {
        let (mut draft, knob) = saved_mix_draft();
        assert_eq!(draft.preset.version, 2);
        assert!(curve_issue(&draft.preset, knob, false, Language::Ru).is_none());
        assert!(curve_issue(&draft.preset, knob, true, Language::Ru).is_none());
        assert!(!requires_twin_mix_review(&draft, true));
        assert!(curve_issue(
            &TransitionPreset::sweep(),
            Knob {
                node: NodeId(3),
                field: PublishedField::RevealFeather
            },
            true,
            Language::En,
        )
        .is_some());
        assert!(curve_issue(
            &TransitionPreset::weight_combine(WeightCombineOp::Min),
            knob,
            false,
            Language::En,
        )
        .is_some());
        assert!(curve_issue(&TransitionPreset::sweep(), knob, false, Language::En,).is_some());
        let keys = starter_curve(knob.field);
        assert_eq!(
            keys.iter()
                .map(|k| (k.at_permille, k.value))
                .collect::<Vec<_>>(),
            [(0, 0.0), (500, 0.5), (1000, 1.0)]
        );
        assert!(quick_comparison(&draft, 333).is_none());
        draft
            .preset
            .set_published_animation(knob.node, knob.field, Some(keys))?;
        assert_eq!(draft.preset.version, 5);
        assert!(requires_twin_mix_review(&draft, true));
        assert!(!requires_twin_mix_review(&draft, false));
        assert!(quick_comparison(&draft, 333) == Some(QuickCompare::Curve(knob, 333)));
        assert_eq!(
            draft.preset.published_value(knob.node, knob.field),
            Some(0.5)
        );
        let animated = draft.preset.clone();
        let scope = QuickScope {
            stamp: TwinStamp {
                rev: 1,
                seam: 7,
                file: None,
            },
            candidate: animated.clone(),
            duration_ms: 600,
            comparison: QuickCompare::Curve(knob, 333),
        };
        assert!(scope.matches_draft(&draft) && scope.matches_inspection_time(333));
        assert!(!scope.matches_inspection_time(334));
        draft
            .preset
            .set_published_value(knob.node, knob.field, 0.75)?;
        assert!(quick_comparison(&draft, 333).is_none());
        assert!(!scope.matches_draft(&draft));
        draft.preset = animated.clone();
        draft.original_preset = Some(animated);
        draft
            .preset
            .set_published_animation(knob.node, knob.field, None)?;
        assert!(quick_comparison(&draft, 333) == Some(QuickCompare::Curve(knob, 333)));
        assert_eq!(draft.preset, TransitionPreset::keyframed_mix());
        Ok(())
    }

    #[test]
    fn egui_mix_creates_real_curve_with_noneditable_endpoints_and_edits_middle() {
        use egui::{Event, Key, Modifiers, PointerButton};
        let ctx = egui::Context::default();
        let (mut draft, knob) = saved_mix_draft();
        let mut quick = QuickUi::default();
        let draw = |draft: &mut Draft, quick: &mut QuickUi, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(540.0, 620.0),
                    )),
                    events,
                    ..egui::RawInput::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        animation_editor(ui, draft, quick, knob, false, Language::Ru);
                    });
                },
            )
        };
        fn pos(output: &egui::FullOutput, predicate: impl Fn(&str) -> bool) -> egui::Pos2 {
            fn find(shape: &egui::Shape, predicate: &impl Fn(&str) -> bool) -> Option<egui::Pos2> {
                match shape {
                    egui::Shape::Text(text) if predicate(text.galley.text()) => {
                        Some(text.visual_bounding_rect().center())
                    }
                    egui::Shape::Vec(children) => children.iter().find_map(|s| find(s, predicate)),
                    _ => None,
                }
            }
            output
                .shapes
                .iter()
                .find_map(|s| find(&s.shape, &predicate))
                .expect("visible curve control")
        }
        let click = |draft: &mut Draft, quick: &mut QuickUi, at| {
            let mouse = |pressed| Event::PointerButton {
                pos: at,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            draw(draft, quick, vec![Event::PointerMoved(at), mouse(true)]);
            draw(draft, quick, vec![mouse(false)]);
        };
        let type_value = |draft: &mut Draft, quick: &mut QuickUi, value: &str| {
            let key = |key, modifiers| Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            };
            draw(
                draft,
                quick,
                vec![
                    key(
                        Key::A,
                        Modifiers {
                            ctrl: true,
                            command: true,
                            ..Modifiers::NONE
                        },
                    ),
                    Event::Text(value.into()),
                    key(Key::Enter, Modifiers::NONE),
                ],
            );
            draw(draft, quick, vec![]);
        };

        let start = draw(&mut draft, &mut quick, vec![]);
        click(
            &mut draft,
            &mut quick,
            pos(&start, |s| s == "Создать кривую"),
        );
        assert_eq!(
            curve_keys(&draft.preset, knob),
            Some(starter_curve(knob.field).as_slice())
        );
        let panel = draw(&mut draft, &mut quick, vec![]);
        click(&mut draft, &mut quick, pos(&panel, |s| s == "0"));
        type_value(&mut draft, &mut quick, "0.61");
        assert_eq!(curve_keys(&draft.preset, knob).unwrap()[0].value, 0.0);

        let panel = draw(&mut draft, &mut quick, vec![]);
        click(
            &mut draft,
            &mut quick,
            pos(&panel, |s| s.parse::<f32>().ok() == Some(0.5)),
        );
        type_value(&mut draft, &mut quick, "0.72");
        assert_eq!(curve_keys(&draft.preset, knob).unwrap()[1].value, 0.72);
        let panel = draw(&mut draft, &mut quick, vec![]);
        click(&mut draft, &mut quick, pos(&panel, |s| s == "500"));
        type_value(&mut draft, &mut quick, "667");
        assert_eq!(
            curve_keys(&draft.preset, knob)
                .unwrap()
                .iter()
                .map(|k| (k.at_permille, k.value))
                .collect::<Vec<_>>(),
            [(0, 0.0), (667, 0.72), (1000, 1.0)],
        );
        let panel = draw(&mut draft, &mut quick, vec![]);
        click(
            &mut draft,
            &mut quick,
            pos(&panel, |s| s == "Убрать анимацию"),
        );
        assert_eq!(draft.preset, TransitionPreset::keyframed_mix());
    }

    #[test]
    fn twin_parameter_authoring_uses_bounded_canvas_percentages() {
        assert_eq!(twin_parameters(0.0, 0.0, 0.0), Some((0.0, 0.0, 0.0)));
        assert_eq!(twin_parameters(100.0, -5.0, 5.0), Some((1.0, -0.05, 0.05)));
        assert_eq!(twin_parameters(73.0, 2.5, -1.0), Some((0.73, 0.025, -0.01)));
        assert_eq!(twin_parameters(50.0, f32::NAN, 0.0), None);
        assert_eq!(twin_parameters(50.0, 5.01, 0.0), None);
    }

    #[test]
    fn graph_viewport_cannot_collapse_inside_a_horizontal_split() {
        let ctx = egui::Context::default();
        for (window, requested) in [
            (egui::vec2(1536.0, 864.0), 214.0),
            (egui::vec2(980.0, 650.0), 194.0),
        ] {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, window)),
                ..egui::RawInput::default()
            };
            let graph = TransitionPreset::sweep().graph;
            let mut selected = preferred_node(&graph);
            let mut actual = Rect::NOTHING;
            let _output = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.set_width(620.0);
                            actual =
                                graph_canvas(ui, &graph, &mut selected, Language::Ru, requested, None).0;
                        });
                    });
                });
            });
            assert!(actual.width() >= 600.0);
            assert!(actual.height() >= requested);
            assert!(actual.height() >= NODE_H + 2.0 * STEP_Y + 12.0);
        }
    }

    #[test]
    fn editor_port_choices_are_typed_and_prevent_cycles() {
        let mut graph = TransitionPreset::sweep().graph;
        let reveal = graph
            .nodes
            .iter()
            .find(|entry| matches!(entry.kind, GraphNodeKind::Reveal { .. }))
            .unwrap()
            .id;
        let another = insert_node(&mut graph, NewKind::Reveal).unwrap();
        let i = graph.nodes.iter().position(|n| n.id == another).unwrap();
        graph.nodes[i].kind = GraphNodeKind::Reveal {
            progress: PortRef::weight(reveal),
            shape: RevealShape::Radial,
            feather: 0.0,
        };
        let order = link_choices(&graph, OutputPort::Weight, Some(reveal));
        assert!(order.iter().all(|link| link.port == OutputPort::Weight));
        assert!(!order
            .iter()
            .any(|link| link.node == reveal || link.node == another));
        assert!(rank_before(&graph, reveal, another));
        assert!(!removable(&graph, reveal));
        assert!(removable(&graph, another));
        assert!(graph.validate().is_ok());
    }

    fn rank_before(graph: &TransitionGraph, a: NodeId, b: NodeId) -> bool {
        let ranks = ranks(graph);
        ranks[&a] < ranks[&b]
    }

    #[test]
    fn weight_edit_add_wire_remove_and_canonical_versions() -> Result<()> {
        let mut draft = TransitionPreset::sweep();
        let before = draft.graph.clone();
        let id = insert_node(&mut draft.graph, NewKind::WeightCombine).unwrap();
        assert!(weight_graph_edit(&mut draft, &before)?);
        assert_eq!((draft.graph.version, draft.version), (3, 4));
        // All node types remain editable; the new Weight is not attached automatically.
        assert_eq!(draft.graph.output, before.output);
        let node = draft.graph.nodes.iter().find(|n| n.id == id).unwrap();
        let [mask1, mask2] = inputs(node.kind).try_into().unwrap();
        assert_eq!(mask1.port, OutputPort::Weight);
        assert_eq!(mask2.port, OutputPort::Weight);
        assert_ne!(mask1, mask2);
        let before = draft.graph.clone();
        let root = draft
            .graph
            .nodes
            .iter_mut()
            .find(|n| n.id == before.output.node)
            .unwrap();
        let GraphNodeKind::Crossfade { weight, .. } = &mut root.kind else {
            unreachable!()
        };
        *weight = PortRef::weight(id);
        assert!(weight_graph_edit(&mut draft, &before)?);
        assert!(!removable(&draft.graph, id));
        assert!(rank_before(&draft.graph, mask1.node, id));
        assert!(rank_before(&draft.graph, id, before.output.node));
        let now = draft.graph.clone();
        draft
            .graph
            .nodes
            .iter_mut()
            .find(|n| n.id == before.output.node)
            .unwrap()
            .kind = before
            .nodes
            .iter()
            .find(|n| n.id == before.output.node)
            .unwrap()
            .kind;
        assert!(weight_graph_edit(&mut draft, &now)?);
        assert!(removable(&draft.graph, id));
        let now = draft.graph.clone();
        draft.graph.nodes.retain(|n| n.id != id);
        assert!(weight_graph_edit(&mut draft, &now)?);
        assert_eq!(draft, TransitionPreset::sweep());
        Ok(())
    }

    #[test]
    fn invalid_combine_wire_returns_last_valid_graph_without_shifting_legacy_bytes() -> Result<()> {
        let mut draft = TransitionPreset::weight_combine(WeightCombineOp::Min);
        let before = draft.clone();
        let opts = link_choices(&draft.graph, OutputPort::Weight, Some(NodeId(7)));
        assert!(opts.iter().any(|p| p.node == NodeId(5)));
        assert!(opts
            .iter()
            .all(|p| p.node != NodeId(7) && p.port == OutputPort::Weight));
        for invalid in [PortRef::rgba(NodeId(1)), PortRef::weight(NodeId(7))] {
            let node = draft
                .graph
                .nodes
                .iter_mut()
                .find(|n| n.id == NodeId(7))
                .unwrap();
            let GraphNodeKind::WeightCombine { a, .. } = &mut node.kind else {
                unreachable!()
            };
            *a = invalid;
            assert!(weight_graph_edit(&mut draft, &before.graph).is_err());
            assert_eq!(draft, before);
        }
        let mut old = TransitionPreset::sweep();
        let saved = serde_json::to_vec(&old)?;
        let prior = old.graph.clone();
        assert!(!weight_graph_edit(&mut old, &prior)?);
        assert_eq!(serde_json::to_vec(&old)?, saved);
        Ok(())
    }
    #[test]
    fn authored_remove_and_relink_preserve_both_live_inputs() {
        let mut preset = TransitionPreset::iris();
        let original = preset.graph.output;
        let another = insert_node(&mut preset.graph, NewKind::Blend).unwrap();
        preset.graph.output = PortRef::rgba(another);
        assert!(preset.validate().is_ok());
        assert!(!removable(&preset.graph, another));
        assert!(removable(&preset.graph, original.node));
        let source_a = preset
            .graph
            .nodes
            .iter()
            .find(|n| matches!(n.kind, GraphNodeKind::SourceA))
            .unwrap()
            .id;
        preset.graph.output = PortRef::rgba(source_a);
        assert!(preset.validate().is_err());
    }
}
