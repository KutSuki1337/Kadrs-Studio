//! Selective three-way branch review. The editor adopts only an acknowledged,
//! validated group selection returned by the local branch worker.
use super::*;
use kadrs::branches_compare::{MergeChoice, MergeKey, MergeRow, MergeStatus};
use kadrs::{
    branches::{
        BranchStore, Merged, PreparedEchoEndMerge, PreparedImpactXMerge, PreparedMerge, PreparedNativeSlipMerge,
        PreparedWeightModeMerge, Revision, RevisionId, RevisionRow, MAX_NAME_CHARS,
    },
    branches_echo_end::{echo_end_target, EchoEndChoice, EchoEndReview},
    branches_echo_end_source::{verify_echo_end_source, EchoEndSourceWitness},
    branches_impact_x::{impact_x_target, ImpactXChoice},
    branches_impact_x_source::{verify_impact_x_source, ImpactXSourceWitness},
    branches_native_slip::{NativeSlipChoice, NativeSlipReview},
    branches_native_slip_source::{verify_native_branch_slip_source, NativeSlipSourceWitness},
    branches_weight_mode::{WeightModeChoice, WeightModeReview},
    branches_weight_mode_source::{verify_weight_mode_sources, WeightModeSourceWitness},
    foundation::graph::WeightCombineOp,
    impact_preview::ImpactAbFrame,
    native_v1::NativeSpan,
};
use std::collections::{BTreeMap, BTreeSet};

#[path = "studio_branches_visual.rs"]
mod visual_ui;
#[path = "studio_branch_audio.rs"]
mod audio_ui;

const MODAL: &str = "kadrs.selective-merge.v18";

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

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum MergeMode {
    #[default]
    Legacy,
    Siblings,
    NativeSlip,
    WeightMode,
    EchoEnd,
    ImpactX,
    VisualFrame,
    Audio,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct DecisionSummary {
    take: usize,
    keep: usize,
    unresolved: usize,
}
impl DecisionSummary {
    fn ready(self) -> bool {
        self.take > 0 && self.unresolved == 0
    }
}

enum SelectionPlan {
    Legacy(Vec<MergeKey>),
    Siblings(Vec<(MergeKey, MergeChoice)>),
}
#[derive(Clone, Copy)]
enum PrepareMode {
    Legacy(Option<RevisionId>, RevisionId),
    Siblings(RevisionId, RevisionId),
}

#[derive(Default)]
pub(super) struct BranchMergeUi {
    open: bool,
    lang: Language,
    revisions: Vec<Revision>,
    incoming: Option<RevisionId>,
    base: Option<RevisionId>,
    mode: MergeMode,
    sibling_current: Option<RevisionId>,
    sibling_incoming: Option<RevisionId>,
    review: Option<Review>,
    native_current: Option<RevisionId>,
    native_incoming: Option<RevisionId>,
    native_review: Option<NativeReview>,
    native_choice: Option<NativeSlipChoice>,
    weight_current: Option<RevisionId>,
    weight_incoming: Option<RevisionId>,
    weight_review: Option<WeightReview>,
    weight_choice: Option<WeightModeChoice>,
    echo_current: Option<RevisionId>,
    echo_incoming: Option<RevisionId>,
    echo_review: Option<EchoReview>,
    echo_choice: Option<EchoEndChoice>,
    echo_parent: Option<RevisionId>,
    echo_name: String,
    x_current: Option<RevisionId>,
    x_incoming: Option<RevisionId>,
    x_review: Option<XReview>,
    x_choice: Option<ImpactXChoice>,
    x_parent: Option<RevisionId>,
    x_name: String,
    visual: visual_ui::VisualUi,
    audio: audio_ui::AudioUi,
    selected: BTreeSet<usize>,
    decisions: BTreeMap<usize, MergeChoice>,
    confirm: bool,
    /// Worker exists from launch until its response has been reconciled.
    job: Option<Pending>,
    notice: Option<(String, bool)>,
}
impl BranchMergeUi {
    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    fn clear_review(&mut self) {
        self.visual.retire();
        self.audio.retire();
        self.review = None;
        self.native_review = None;
        self.native_choice = None;
        self.weight_review = None;
        self.weight_choice = None;
        self.echo_review = None;
        self.echo_choice = None;
        self.x_review = None;
        self.x_choice = None;
        self.selected.clear();
        self.decisions.clear();
        self.confirm = false;
        self.notice = None;
    }

    fn after_mode_choice(&mut self, previous: MergeMode) {
        if self.mode == previous {
            return;
        }
        if previous == MergeMode::ImpactX {
            if let Some(flag) = self
                .job
                .as_ref()
                .filter(|job| matches!(job.stage, Stage::XRead))
                .and_then(|job| job.cancel.as_ref())
            {
                flag.store(true, Ordering::Release);
            }
        }
        self.clear_review();
    }

    fn message(&mut self, message: impl Into<String>, error: bool) {
        self.notice = Some((message.into(), error));
    }

    fn sibling_selection(&self) -> (DecisionSummary, Vec<(MergeKey, MergeChoice)>) {
        self.review
            .as_ref()
            .filter(|review| review.prepared.confirmed_current().is_some())
            .map_or_else(
                || (DecisionSummary::default(), Vec::new()),
                |review| sibling_choices(review.prepared.plan.rows(), &self.decisions),
            )
    }

    fn can_commit(&self) -> bool {
        match self.mode {
            MergeMode::VisualFrame | MergeMode::Audio => false,
            MergeMode::Legacy => !self.selection().is_empty(),
            MergeMode::Siblings => self.sibling_selection().0.ready(),
            MergeMode::NativeSlip => self.native_review.is_some() && self.native_choice.is_some(),
            MergeMode::WeightMode => self
                .weight_review
                .as_ref()
                .zip(self.weight_choice)
                .is_some_and(|(review, choice)| {
                    weight_choice_allowed(review.checked.prepared.review().can_take(), choice)
                }),
            MergeMode::ImpactX => self
                .x_review
                .as_ref()
                .zip(self.x_choice)
                .is_some_and(|(review, choice)| impact_x_choice_allowed(review.can_take(), choice)),
            MergeMode::EchoEnd => {
                self.echo_review
                    .as_ref()
                    .zip(self.echo_choice)
                    .is_some_and(|(review, choice)| {
                        echo_choice_allowed(review.checked.prepared.review().can_take(), choice)
                    })
            }
        }
    }

    fn selection(&self) -> Vec<MergeKey> {
        self.review.as_ref().map_or_else(Vec::new, |review| {
            self.selected
                .iter()
                .filter_map(|&index| review.prepared.plan.rows().get(index))
                .filter(|row| row_enabled(review.prepared.base.is_some(), row))
                .map(|r| r.key)
                .collect()
        })
    }
}

struct Stamp {
    path: PathBuf,
    rev: u64,
    cut: Arc<Timeline>,
}
impl Stamp {
    fn matches(&self, file: Option<&Path>, rev: u64, cut: &Timeline) -> bool {
        file == Some(self.path.as_path()) && rev == self.rev && self.cut.as_ref() == cut
    }
}
struct Review {
    stamp: Arc<Stamp>,
    prepared: Arc<PreparedMerge>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NativePair {
    clip: u64,
    current: RevisionId,
    incoming: RevisionId,
}

impl BranchMergeUi {
    fn weight_pair(&self, left: Option<u64>) -> Option<WeightPair> {
        let (left, current, incoming) = (left?, self.weight_current?, self.weight_incoming?);
        (current != incoming).then_some(WeightPair {
            left,
            current,
            incoming,
        })
    }

    fn echo_pair(&self, clip: Option<u64>) -> Option<EchoPair> {
        let (clip, current, incoming) = (clip?, self.echo_current?, self.echo_incoming?);
        (current != incoming).then_some(EchoPair {
            clip,
            current,
            incoming,
        })
    }

    fn x_pair(&self, clip: Option<u64>) -> Option<XPair> {
        let (clip, current, incoming) = (clip?, self.x_current?, self.x_incoming?);
        (current != incoming).then_some(XPair {
            clip,
            current,
            incoming,
        })
    }

    fn native_pair(&self, clip: Option<u64>) -> Option<NativePair> {
        let (clip, current, incoming) = (clip?, self.native_current?, self.native_incoming?);
        (current != incoming).then_some(NativePair {
            clip,
            current,
            incoming,
        })
    }
}

struct NativeChecked {
    prepared: PreparedNativeSlipMerge,
    witness: NativeSlipSourceWitness,
}

struct NativeReview {
    stamp: Arc<Stamp>,
    pair: NativePair,
    checked: Arc<NativeChecked>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WeightPair {
    left: u64,
    current: RevisionId,
    incoming: RevisionId,
}

struct WeightChecked {
    prepared: PreparedWeightModeMerge,
    witness: WeightModeSourceWitness,
}
struct WeightReview {
    stamp: Arc<Stamp>,
    pair: WeightPair,
    checked: Arc<WeightChecked>,
}
fn weight_choice_allowed(can_take: bool, choice: WeightModeChoice) -> bool {
    matches!(choice, WeightModeChoice::KeepCurrent) || can_take
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EchoPair {
    clip: u64,
    current: RevisionId,
    incoming: RevisionId,
}
struct EchoChecked {
    prepared: PreparedEchoEndMerge,
    witness: EchoEndSourceWitness,
}
struct EchoReview {
    stamp: Arc<Stamp>,
    pair: EchoPair,
    checked: Arc<EchoChecked>,
}
fn echo_choice_allowed(can_take: bool, choice: EchoEndChoice) -> bool {
    matches!(choice, EchoEndChoice::KeepCurrent) || can_take
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct XPair {
    clip: u64,
    current: RevisionId,
    incoming: RevisionId,
}
struct XChecked {
    prepared: PreparedImpactXMerge,
    witness: ImpactXSourceWitness,
}
struct XReview {
    stamp: Arc<Stamp>,
    pair: XPair,
    checked: Arc<XChecked>,
    pictures: Option<XPictures>,
}
impl XReview {
    fn can_take(&self) -> bool {
        self.checked.prepared.review().can_take()
            && self.checked.witness.frame().is_some()
            && self.pictures.is_some()
    }
}
fn impact_x_choice_allowed(can_take: bool, choice: ImpactXChoice) -> bool {
    matches!(choice, ImpactXChoice::KeepCurrent) || can_take
}

struct XPictures {
    ordinal: u64,
    fps: u32,
    current: egui::TextureHandle,
    incoming: egui::TextureHandle,
    same_pixels: bool,
}
impl XPictures {
    fn from_ab(ctx: &egui::Context, frame: &ImpactAbFrame, expected_fps: u32) -> Result<Self> {
        let (w, h) = (frame.width as usize, frame.height as usize);
        let bytes = w
            .checked_mul(h)
            .and_then(|n| n.checked_mul(4))
            .context("Impact X A/B raster overflow")?;
        anyhow::ensure!(
            w > 0
                && h > 0
                && frame.fps == expected_fps
                && frame.before.len() == bytes
                && frame.after.len() == bytes,
            "Incomplete Impact X A/B frame"
        );
        let upload = |name, rgba: &[u8]| {
            ctx.load_texture(
                name,
                egui::ColorImage::from_rgba_unmultiplied([w, h], rgba),
                egui::TextureOptions::LINEAR,
            )
        };
        Ok(Self {
            ordinal: frame.frame,
            fps: frame.fps,
            current: upload("Branch Impact X current", &frame.before),
            incoming: upload("Branch Impact X incoming", &frame.after),
            same_pixels: frame.before == frame.after,
        })
    }
}

#[derive(Clone, Copy)]
enum Stage {
    Read,
    Commit,
    NativeRead,
    NativeCommit,
    WeightRead,
    WeightCommit,
    EchoRead,
    EchoCommit,
    EchoSave,
    XRead,
    XCommit,
    XSave,
    VisualFrame,
    AudioPrepare,
    AudioPlay,
}
impl Stage {
    fn is_audio(self) -> bool {
        matches!(self, Self::AudioPrepare | Self::AudioPlay)
    }
}
struct Pending {
    stage: Stage,
    rx: mpsc::Receiver<Reply>,
    cancel: Option<Arc<AtomicBool>>,
}
type MergeAndList = (Merged, Result<Vec<RevisionRow>>);
enum Reply {
    AudioPrepared(audio_ui::AudioStamp, Result<kadrs::branches_audio::BranchAudioReview>),
    AudioPlayed(audio_ui::AudioStamp, kadrs::branches_audio::Side, Result<kadrs::player::BranchAudition>),
    VisualFrame(visual_ui::VisualStamp, Result<kadrs::branches_visual_frame::BranchVisualFrame>),
    Prepared(Arc<Stamp>, Result<PreparedMerge>),
    Committed(Arc<Stamp>, usize, Result<MergeAndList>),
    NativePrepared(Arc<Stamp>, NativePair, Result<NativeChecked>),
    NativeCommitted(
        Arc<Stamp>,
        NativePair,
        NativeSlipChoice,
        Result<Option<MergeAndList>>,
    ),
    XSaved(Arc<Stamp>, Result<(Revision, Result<Vec<RevisionRow>>)>),
    XPrepared(Arc<Stamp>, XPair, Result<XChecked>),
    XCommitted(
        Arc<Stamp>,
        XPair,
        ImpactXChoice,
        Result<Option<MergeAndList>>,
    ),
    EchoSaved(Arc<Stamp>, Result<(Revision, Result<Vec<RevisionRow>>)>),
    EchoPrepared(Arc<Stamp>, EchoPair, Result<EchoChecked>),
    EchoCommitted(
        Arc<Stamp>,
        EchoPair,
        EchoEndChoice,
        Result<Option<MergeAndList>>,
    ),
    WeightPrepared(Arc<Stamp>, WeightPair, Result<WeightChecked>),
    WeightCommitted(
        Arc<Stamp>,
        WeightPair,
        WeightModeChoice,
        Result<Option<MergeAndList>>,
    ),
}

#[derive(Clone, Copy)]
enum Action {
    Close,
    Prepare,
    Confirm,
    CancelConfirm,
    Reject,
    Commit,
    CancelProof,
    SaveEchoChild,
    SaveXChild,
    RenderVisualFrame,
    HideVisualFrame,
    PrepareAudio,
    PlayAudio(kadrs::branches_audio::Side),
    StopAudio,
}
fn row_enabled(based: bool, row: &MergeRow) -> bool {
    based
        && row.status == MergeStatus::Incoming
        && matches!(
            row.key,
            MergeKey::ClipLook(_)
                | MergeKey::ClipVolume(_)
                | MergeKey::AudioGain(_)
                | MergeKey::Transition(_)
        )
}

fn sibling_row_allowed(row: &MergeRow) -> bool {
    matches!(row.key, MergeKey::ClipLook(_) | MergeKey::ClipVolume(_))
        && matches!(row.status, MergeStatus::Conflict | MergeStatus::Incoming)
}

fn sibling_choices(
    rows: &[MergeRow],
    selected: &BTreeMap<usize, MergeChoice>,
) -> (DecisionSummary, Vec<(MergeKey, MergeChoice)>) {
    let mut summary = DecisionSummary::default();
    let mut choices = Vec::with_capacity(selected.len());
    for (index, row) in rows
        .iter()
        .enumerate()
        .filter(|(_, row)| sibling_row_allowed(row))
    {
        match (row.status, selected.get(&index).copied()) {
            (_, Some(MergeChoice::TakeIncoming)) => {
                summary.take += 1;
                choices.push((row.key, MergeChoice::TakeIncoming));
            }
            (MergeStatus::Conflict, Some(MergeChoice::KeepCurrent)) => {
                summary.keep += 1;
                choices.push((row.key, MergeChoice::KeepCurrent));
            }
            (MergeStatus::Conflict, None) => {
                summary.unresolved += 1;
            }
            _ => {}
        }
    }
    (summary, choices)
}

impl Studio {
    pub(super) fn branch_merge_busy(&self) -> bool {
        self.merge18.job.is_some()
    }

    pub(super) fn branch_merge_open(&mut self, ctx: &egui::Context, revisions: Vec<Revision>) {
        if self.branch_busy() || self.merge18.open || self.file.is_none() || revisions.is_empty() {
            return;
        }
        let lang = self.merge18.lang;
        let incoming = revisions.first().map(|revision| revision.id);
        self.stop();
        self.merge18 = BranchMergeUi {
            open: true,
            lang,
            revisions,
            incoming,
            ..BranchMergeUi::default()
        };
        ctx.request_repaint();
    }

    fn branch_special_pending(&self) -> Option<Stage> {
        self.merge18
            .job
            .as_ref()
            .map(|job| job.stage)
            .filter(|stage| {
                matches!(
                    stage,
                    Stage::NativeRead
                        | Stage::NativeCommit
                        | Stage::WeightRead
                        | Stage::WeightCommit
                        | Stage::EchoRead
                        | Stage::EchoCommit
                        | Stage::EchoSave
                        | Stage::XRead
                        | Stage::XCommit
                        | Stage::XSave
                        | Stage::VisualFrame
                        | Stage::AudioPrepare
                        | Stage::AudioPlay
                )
            })
    }

    pub(super) fn branch_native_tick(&mut self, ctx: &egui::Context) {
        self.tick_branch_visual(ctx);
        self.tick_branch_audio(ctx);
        let Some(stage) = self.branch_special_pending() else {
            return;
        };
        if matches!(
            stage,
            Stage::NativeRead | Stage::WeightRead | Stage::EchoRead | Stage::XRead | Stage::VisualFrame
                | Stage::AudioPrepare | Stage::AudioPlay
        ) && (self.closing
            || self.exiting
            || self.pending.is_some()
            || self.recovery_blocks_editor()
            || ctx.input(|input| input.viewport().close_requested()))
        {
            // A completed read must not surface under an intervening recovery
            // or close request. A separately confirmed commit, in contrast, may
            // already have crossed the store's atomic publication point and
            // must be reconciled under the ordinary stale checks.
            self.branch_cancel_proof(true);
        }
        self.branch_merge_poll(ctx);
        if self.branch_special_pending().is_some() {
            ctx.request_repaint_after(Duration::from_millis(40));
        }
    }

    pub(super) fn branch_merge_window(&mut self, ctx: &egui::Context) {
        if self.branch_special_pending().is_none() {
            self.branch_merge_poll(ctx);
        }
        if !self.merge18.open {
            return;
        }
        let native_target = self.selected_native_slip_clip();
        let weight_target = if self.merge18.mode == MergeMode::WeightMode {
            self.selected_weight_mode_left()
                .map_err(|error| format!("{error:#}"))
        } else {
            Err(String::new())
        };
        let echo_target = if self.merge18.mode == MergeMode::EchoEnd {
            self.selected_echo_end_clip()
                .map_err(|error| format!("{error:#}"))
        } else {
            Err(String::new())
        };
        let x_target = if self.merge18.mode == MergeMode::ImpactX {
            self.selected_impact_x_clip()
                .map_err(|error| format!("{error:#}"))
        } else {
            Err(String::new())
        };
        if let Some(review) = &self.merge18.x_review {
            if !self.impact_x_context_matches(&review.stamp, review.pair) {
                self.branch_merge_stale();
            }
        }
        if let Some(review) = &self.merge18.echo_review {
            if !self.echo_context_matches(&review.stamp, review.pair) {
                self.branch_merge_stale();
            }
        }
        if let Some(review) = &self.merge18.weight_review {
            if !self.weight_context_matches(&review.stamp, review.pair) {
                self.branch_merge_stale();
            }
        }
        if let Some(review) = &self.merge18.native_review {
            if !self.native_slip_context_matches(&review.stamp, review.pair) {
                self.branch_merge_stale();
            }
        }
        let width = (ctx.screen_rect().width() - 48.0).clamp(340.0, 980.0);
        let rows_h = review_rows_height(ctx.screen_rect().height());
        let frame = egui::Frame::popup(&ctx.style())
            .fill(design::PANEL)
            .stroke(Stroke::new(1.0_f32, design::LINE))
            .corner_radius(6_u8)
            .inner_margin(16);
        let was_read_only = matches!(self.merge18.mode, MergeMode::VisualFrame | MergeMode::Audio);
        let visual_available = self.branch_visual_available();
        let audio_available = self.branch_audio_available();
        let audio_playable = self.tools.as_ref().is_ok_and(|tools| tools.ffplay().is_some());
        let response = egui::Modal::new(egui::Id::new(MODAL))
            .backdrop_color(C::from_black_alpha(155))
            .frame(frame)
            .show(ctx, |ui| {
                ui.set_width(width);
                show_merge(
                    ui,
                    &mut self.merge18,
                    rows_h,
                    native_target,
                    &weight_target,
                    &echo_target,
                    &x_target,
                    visual_available,
                    audio_available,
                    audio_playable,
                )
            });
        let close = response.should_close();
        let cancelable = self
            .merge18
            .job
            .as_ref()
            .is_some_and(|job| job.cancel.is_some());
        if let Some(action) = visual_ui::modal_action(
            was_read_only,
            matches!(self.merge18.mode, MergeMode::VisualFrame | MergeMode::Audio),
            close,
            !self.branch_merge_busy() || cancelable,
            response.inner,
        ) {
            self.branch_merge_action(ctx, action);
            ctx.request_repaint();
        }
    }

    fn branch_merge_action(&mut self, ctx: &egui::Context, action: Action) {
        if self.branch_merge_busy() {
            if matches!(action, Action::StopAudio) && self.merge18.mode == MergeMode::Audio {
                self.branch_audio_stop();
                return;
            }
            if matches!(action, Action::CancelProof | Action::Close) {
                self.branch_cancel_proof(matches!(action, Action::Close));
            }
            return;
        }
        if self.merge18.mode == MergeMode::Audio {
            match action {
                Action::PrepareAudio => self.start_branch_audio(ctx),
                Action::PlayAudio(side) => self.start_branch_audition(ctx, side),
                Action::StopAudio => self.branch_audio_stop(),
                Action::Close => {
                    self.merge18.open = false;
                    self.merge18.clear_review();
                }
                _ => {} // Audio A/B never dispatches merge, restore, or save.
            }
            return;
        }
        if self.merge18.mode == MergeMode::VisualFrame {
            match action {
                Action::RenderVisualFrame => self.start_branch_visual(ctx),
                Action::HideVisualFrame => self.merge18.visual.retire(),
                Action::Close => {
                    self.merge18.open = false;
                    self.merge18.clear_review();
                }
                _ => {} // This pane cannot dispatch prepare, merge, or save.
            }
            return;
        }
        if self.merge18.mode == MergeMode::ImpactX {
            match action {
                Action::Prepare => return self.branch_x_prepare(ctx),
                Action::Commit => return self.branch_x_commit(ctx),
                Action::SaveXChild => return self.branch_x_save_child(ctx),
                _ => {}
            }
        }
        if self.merge18.mode == MergeMode::EchoEnd {
            match action {
                Action::Prepare => return self.branch_echo_prepare(ctx),
                Action::Commit => return self.branch_echo_commit(ctx),
                Action::SaveEchoChild => return self.branch_echo_save_child(ctx),
                _ => {}
            }
        }
        if self.merge18.mode == MergeMode::WeightMode {
            match action {
                Action::Prepare => {
                    self.branch_weight_prepare(ctx);
                    return;
                }
                Action::Commit => {
                    self.branch_weight_commit(ctx);
                    return;
                }
                _ => {}
            }
        }
        if self.merge18.mode == MergeMode::NativeSlip {
            match action {
                Action::Prepare => {
                    self.branch_native_slip_prepare(ctx);
                    return;
                }
                Action::Commit => {
                    self.branch_native_slip_commit(ctx);
                    return;
                }
                _ => {}
            }
        }
        let lang = self.merge18.lang;
        match action {
            Action::Close => {
                self.merge18.open = false;
                self.merge18.clear_review();
            }
            Action::Confirm => self.merge18.confirm = self.merge18.can_commit(),
            Action::CancelConfirm => self.merge18.confirm = false,
            Action::CancelProof
            | Action::SaveEchoChild
            | Action::SaveXChild
            | Action::RenderVisualFrame
            | Action::HideVisualFrame
            | Action::PrepareAudio
            | Action::PlayAudio(_)
            | Action::StopAudio => {}
            Action::Reject => {
                self.merge18.clear_review();
                self.merge18.message(
                    lang.t(
                        "Перенос отклонён. Монтаж и снимки не изменились.",
                        "Merge rejected. The edit and snapshots are unchanged.",
                    ),
                    false,
                );
            }
            Action::Prepare => {
                let Some(path) = self.file.clone() else {
                    return;
                };
                let mode = match self.merge18.mode {
                    MergeMode::Legacy => {
                        let Some(incoming) = self.merge18.incoming else {
                            return;
                        };
                        let base = self.merge18.base;
                        if base == Some(incoming) {
                            self.merge18.message(
                                lang.t(
                                    "База и источник должны отличаться.",
                                    "Base and source must differ.",
                                ),
                                true,
                            );
                            return;
                        }
                        PrepareMode::Legacy(base, incoming)
                    }
                    MergeMode::Siblings => {
                        let (Some(current), Some(incoming)) =
                            (self.merge18.sibling_current, self.merge18.sibling_incoming)
                        else {
                            return;
                        };
                        if current == incoming {
                            self.merge18.message(
                                lang.t(
                                    "Выберите разные дочерние снимки.",
                                    "Select two different child snapshots.",
                                ),
                                true,
                            );
                            return;
                        }
                        PrepareMode::Siblings(current, incoming)
                    }
                    MergeMode::NativeSlip
                    | MergeMode::WeightMode
                    | MergeMode::EchoEnd
                    | MergeMode::ImpactX
                    | MergeMode::VisualFrame
                    | MergeMode::Audio => return,
                };
                self.merge18.clear_review();
                let stamp = Arc::new(Stamp {
                    path,
                    rev: self.rev,
                    cut: Arc::new(self.cut.clone()),
                });
                self.branch_merge_launch(ctx, Stage::Read, None, move || {
                    let result =
                        BranchStore::for_project(&stamp.path).and_then(|store| match mode {
                            PrepareMode::Legacy(base, incoming) => {
                                store.prepare_selective_merge(base, incoming, &stamp.cut)
                            }
                            PrepareMode::Siblings(current, incoming) => {
                                store.prepare_sibling_merge(current, incoming, &stamp.cut)
                            }
                        });
                    Reply::Prepared(stamp, result)
                });
            }
            Action::Commit => {
                if !self.merge18.confirm {
                    return;
                }
                let Some(review) = &self.merge18.review else {
                    return;
                };
                if review.prepared.base.is_none() {
                    return;
                }
                let (selected, count) = match self.merge18.mode {
                    MergeMode::Legacy => {
                        if review.prepared.confirmed_current().is_some() {
                            return;
                        }
                        let keys = self.merge18.selection();
                        let count = keys.len();
                        if count == 0 {
                            return;
                        }
                        (SelectionPlan::Legacy(keys), count)
                    }
                    MergeMode::Siblings => {
                        let (summary, choices) = self.merge18.sibling_selection();
                        if !summary.ready() {
                            return;
                        }
                        (SelectionPlan::Siblings(choices), summary.take)
                    }
                    MergeMode::NativeSlip
                    | MergeMode::WeightMode
                    | MergeMode::EchoEnd
                    | MergeMode::ImpactX
                    | MergeMode::VisualFrame
                    | MergeMode::Audio => return,
                };
                if !review
                    .stamp
                    .matches(self.file.as_deref(), self.rev, &self.cut)
                {
                    self.branch_merge_stale();
                    return;
                }
                let stamp = review.stamp.clone();
                let prepared = review.prepared.clone();
                self.merge18.confirm = false;
                self.merge18.notice = None;
                self.branch_merge_launch(ctx, Stage::Commit, None, move || {
                    let result = BranchStore::for_project(&stamp.path).and_then(|store| {
                        match selected {
                            SelectionPlan::Legacy(keys) => {
                                store.commit_selective_merge(&prepared, &stamp.cut, &keys)
                            }
                            SelectionPlan::Siblings(choices) => {
                                store.commit_sibling_merge(&prepared, &stamp.cut, &choices)
                            }
                        }
                        .map(|merged| (merged, store.list()))
                    });
                    Reply::Committed(stamp, count, result)
                });
            }
        }
    }

    fn branch_merge_launch<F>(
        &mut self,
        ctx: &egui::Context,
        stage: Stage,
        cancel: Option<Arc<AtomicBool>>,
        job: F,
    ) where
        F: FnOnce() -> Reply + Send + 'static,
    {
        let lang = self.merge18.lang;
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        let audio = stage.is_audio();
        debug_assert!(!audio || cancel.is_some());
        let launched = thread::Builder::new()
            .name(if audio { "kadrs-branch-audio" } else { "kadrs-selective-merge" }.into())
            .spawn(move || {
                let _ = tx.send(job());
                // The audio slot is polled on the UI timer. Its tracked
                // worker never calls into egui while an exceptional reset
                // or final poll may be joining it on the UI thread.
                if !audio {
                    wake.request_repaint();
                }
            });
        match launched {
            Ok(join) => {
                if audio {
                    self.merge18.audio.attach_worker(join, cancel.as_ref().unwrap().clone());
                    ctx.request_repaint_after(Duration::from_millis(40));
                }
                self.merge18.job = Some(Pending { stage, rx, cancel });
            }
            Err(error) => self.merge18.message(
                format!(
                    "{}: {error}",
                    lang.t("Не удалось запустить операцию", "Could not start operation")
                ),
                true,
            ),
        }
    }

    pub(super) fn selected_weight_mode_left(&self) -> Result<u64> {
        let Some(Selection::Video(left)) = self.choice else {
            bail!("Выберите левый клип V1 нужного стыка.");
        };
        // A UI hint, not authority: topology, the byte seal, siblings and
        // originals are verified on the Branch worker after an explicit click.
        if self.cut.native_v1.is_some() || !matches!(self.cut.base.fps, 24 | 60 | 120) {
            bail!("Выберите обычную V1 при 24, 60 или 120 кадрах/с.");
        }
        if self
            .cut
            .track_locks
            .is_edit_locked(kadrs::track_locks::Lane::V1)
        {
            bail!("Снимите блокировку V1 перед переносом режима двух масок.");
        }
        let valid = self.cut.transition_graphs.get(&left).is_some_and(|preset| {
            preset.version == kadrs::foundation::graph::WEIGHT_COMBINE_PRESET_VERSION
                && preset.animation.is_none()
                && preset
                    .graph
                    .nodes
                    .iter()
                    .take(kadrs::foundation::graph::MAX_GRAPH_NODES)
                    .filter(|node| {
                        matches!(
                            node.kind,
                            kadrs::foundation::graph::GraphNodeKind::WeightCombine { .. }
                        )
                    })
                    .take(2)
                    .count()
                    == 1
        });
        if !valid {
            bail!("Выберите левый клип V1 стыка с одним узлом «Две маски».");
        }
        if self.cut.motion_transition(left).is_some() {
            bail!("Режим двух масок не переносится вместе с Twin Drift.");
        }
        Ok(left)
    }

    fn weight_context_matches(&self, stamp: &Stamp, pair: WeightPair) -> bool {
        self.merge18.open
            && self.merge18.mode == MergeMode::WeightMode
            && matches!(self.choice, Some(Selection::Video(left)) if left == pair.left)
            && self.merge18.weight_pair(Some(pair.left)) == Some(pair)
            && self.file.as_deref().map(Path::as_os_str) == Some(stamp.path.as_os_str())
            && self.rev == stamp.rev
    }

    fn branch_weight_prepare(&mut self, ctx: &egui::Context) {
        if self.closing || self.exiting || self.pending.is_some() || self.recovery_blocks_editor() {
            return;
        }
        let Some(path) = self.file.clone() else {
            return;
        };
        let target = self.selected_weight_mode_left();
        let Some(pair) = self.merge18.weight_pair(target.ok()) else {
            return;
        };
        let lang = self.merge18.lang;
        self.merge18.clear_review();
        if let Err(error) = super::studio11::bounded_branch_snapshot(&self.cut) {
            self.merge18.message(
                format!(
                    "{}: {error:#}",
                    lang.t(
                        "Не удалось подготовить сравнение",
                        "Could not prepare comparison"
                    )
                ),
                true,
            );
            return;
        }
        let stamp = Arc::new(Stamp {
            path,
            rev: self.rev,
            cut: Arc::new(self.cut.clone()),
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let work_cancel = cancel.clone();
        self.branch_merge_launch(ctx, Stage::WeightRead, Some(cancel), move || {
            let result = (|| {
                if work_cancel.load(Ordering::Relaxed) {
                    bail!("Проверка двух масок отменена");
                }
                let store = BranchStore::for_project(&stamp.path)?;
                let prepared = store.prepare_weight_mode_sibling(
                    pair.current,
                    pair.incoming,
                    &stamp.cut,
                    pair.left,
                )?;
                let witness = verify_weight_mode_sources(prepared.review(), &work_cancel)?;
                Ok(WeightChecked { prepared, witness })
            })();
            Reply::WeightPrepared(stamp, pair, result)
        });
    }

    fn branch_weight_reviewed(
        &mut self,
        stamp: Arc<Stamp>,
        pair: WeightPair,
        result: Result<WeightChecked>,
    ) {
        if !self.merge18.open {
            return;
        }
        if !self.weight_context_matches(&stamp, pair) {
            self.branch_merge_stale();
            return;
        }
        match result {
            Ok(checked) => {
                self.merge18.weight_review = Some(WeightReview {
                    stamp,
                    pair,
                    checked: Arc::new(checked),
                });
            }
            Err(error) => {
                let lang = self.merge18.lang;
                self.merge18.message(
                    format!(
                        "{}: {error:#}",
                        lang.t(
                            "Режим двух масок не проверен",
                            "Two-masks mode could not be verified"
                        )
                    ),
                    true,
                );
            }
        }
    }

    fn branch_weight_commit(&mut self, ctx: &egui::Context) {
        if !self.merge18.confirm
            || self.closing
            || self.exiting
            || self.pending.is_some()
            || self.recovery_blocks_editor()
        {
            return;
        }
        let Some((review, choice)) = self
            .merge18
            .weight_review
            .as_ref()
            .zip(self.merge18.weight_choice)
        else {
            return;
        };
        if !self.weight_context_matches(&review.stamp, review.pair)
            || !review
                .stamp
                .matches(self.file.as_deref(), self.rev, &self.cut)
            || self.selected_weight_mode_left().ok() != Some(review.pair.left)
        {
            self.branch_merge_stale();
            return;
        }
        if !weight_choice_allowed(review.checked.prepared.review().can_take(), choice) {
            self.merge18.confirm = false;
            return;
        }
        let stamp = review.stamp.clone();
        let pair = review.pair;
        let checked = review.checked.clone();
        self.merge18.confirm = false;
        self.merge18.notice = None;
        self.branch_merge_launch(ctx, Stage::WeightCommit, None, move || {
            let result = BranchStore::for_project(&stamp.path).and_then(|store| {
                store
                    .commit_weight_mode_sibling(
                        &checked.prepared,
                        &stamp.cut,
                        choice,
                        &checked.witness,
                    )
                    .map(|merged| merged.map(|merged| (merged, store.list())))
            });
            Reply::WeightCommitted(stamp, pair, choice, result)
        });
    }

    fn branch_weight_committed(
        &mut self,
        stamp: Arc<Stamp>,
        pair: WeightPair,
        choice: WeightModeChoice,
        result: Result<Option<MergeAndList>>,
    ) {
        if !self.weight_context_matches(&stamp, pair)
            || !stamp.matches(self.file.as_deref(), self.rev, &self.cut)
        {
            if let Ok(Some((_, rows))) = result {
                if self.file.as_deref().map(Path::as_os_str) == Some(stamp.path.as_os_str()) {
                    self.branch_refresh_after_merge(rows);
                }
                if self.merge18.open {
                    let lang = self.merge18.lang;
                    self.merge18.clear_review();
                    self.merge18.message(lang.t(
                        "Монтаж изменился. Перенос не принят; резервный снимок уже создан.",
                        "The edit changed. Merge not adopted; a safety revision was already created.",
                    ), true);
                }
            } else if self.merge18.open {
                self.branch_merge_stale();
            }
            return;
        }
        let lang = self.merge18.lang;
        let message = match result {
            Ok(Some((merged, rows))) => {
                let safety = merged.safety_revision.id.get();
                let before = std::mem::replace(&mut self.cut, merged.timeline);
                push(&mut self.history, before);
                self.redo.clear();
                self.invalidate();
                self.sync_edit();
                self.branch_refresh_after_merge(rows);
                self.merge18.revisions = self.branch_merge_revisions();
                match lang {
                    Language::Ru => format!("Перенесён только режим Min/Max стыка после V1 #{}. Резервная ревизия #{safety:02}. Файл проекта не сохранён.", pair.left),
                    Language::En => format!("Only the Min/Max mode of the seam after V1 #{} was merged. Safety revision #{safety:02}. Project file not saved.", pair.left),
                }
            }
            Ok(None) => match choice {
                WeightModeChoice::KeepCurrent => lang.t(
                    "Оставлен текущий режим. Монтаж, Undo и снимки не изменились.",
                    "Kept the current mode. The edit, Undo and snapshots are unchanged.",
                ),
                WeightModeChoice::TakeIncoming => lang.t(
                    "Нового режима нет. Монтаж, Undo и снимки не изменились.",
                    "No new mode. The edit, Undo and snapshots are unchanged.",
                ),
            }
            .to_owned(),
            Err(error) => {
                self.merge18.clear_review();
                self.merge18.message(
                    format!(
                        "{}: {error:#}",
                        lang.t(
                            "Режим не перенесён. Проверьте заново",
                            "Mode not merged. Verify again",
                        )
                    ),
                    true,
                );
                return;
            }
        };
        self.merge18.clear_review();
        self.merge18.message(message.clone(), false);
        self.note(message);
    }

    fn selected_echo_end_clip(&self) -> Result<u64> {
        let Some(Selection::Video(clip)) = self.choice else {
            bail!("Выберите клип V1 с линейным эхом.");
        };
        // A cheap view hint, not the authoritative bounded model check.
        // Never serialize or hash an entire timeline on the paint path.
        let [selected] = self.cut.base.clips.as_slice() else {
            bail!("Нужен единственный обычный клип V1.");
        };
        if selected.id != clip
            || self.cut.native_v1.is_some()
            || !matches!(self.cut.base.fps, 24 | 60 | 120)
            || !self.cut.temporal_enabled(clip)
        {
            bail!("Выберите единственный обычный клип V1 1× при 24, 60 или 120 кадрах/с.");
        }
        if self
            .cut
            .track_locks
            .is_edit_locked(kadrs::track_locks::Lane::V1)
        {
            bail!("Снимите блокировку V1 перед переносом конечного ключа эха.");
        }
        let [stroke] = self.cut.temporal_strokes_for(clip) else {
            bail!("Нужен один установленный мазок линейного эха.");
        };
        if stroke.strength <= 0.0
            || !matches!(
                stroke.mode,
                kadrs::temporal_brush::TemporalMode::FrameEcho {
                    fps,
                    mix_end_permille: Some(_),
                    ..
                } if fps == self.cut.base.fps
            )
        {
            bail!("Нужен активный мазок линейного эха на исходной кадровой сетке.");
        }
        Ok(clip)
    }

    fn branch_echo_save_child(&mut self, ctx: &egui::Context) {
        if self.closing || self.exiting || self.pending.is_some() || self.recovery_blocks_editor() {
            return;
        }
        let (Some(path), Some(parent), Ok(clip)) = (
            self.file.clone(),
            self.merge18.echo_parent,
            self.selected_echo_end_clip(),
        ) else {
            return;
        };
        let name = self.merge18.echo_name.trim().to_owned();
        if name.is_empty()
            || !self
                .merge18
                .revisions
                .iter()
                .any(|r| r.id == parent && r.parent.is_none())
        {
            return;
        }
        self.merge18.clear_review();
        if let Err(error) = super::studio11::bounded_branch_snapshot(&self.cut) {
            self.merge18.message(format!("{error:#}"), true);
            return;
        }
        let stamp = Arc::new(Stamp {
            path,
            rev: self.rev,
            cut: Arc::new(self.cut.clone()),
        });
        self.branch_merge_launch(ctx, Stage::EchoSave, None, move || {
            let result = echo_end_target(&stamp.cut, clip)
                .and_then(|_| BranchStore::for_project(&stamp.path))
                .and_then(|store| {
                    store
                        .snapshot_echo_end_child(&name, &stamp.cut, parent, clip)
                        .map(|child| (child, store.list()))
                });
            Reply::EchoSaved(stamp, result)
        });
    }

    fn echo_context_matches(&self, stamp: &Stamp, pair: EchoPair) -> bool {
        self.merge18.open
            && self.merge18.mode == MergeMode::EchoEnd
            && matches!(self.choice, Some(Selection::Video(clip)) if clip == pair.clip)
            && self.merge18.echo_pair(Some(pair.clip)) == Some(pair)
            && self.file.as_deref().map(Path::as_os_str) == Some(stamp.path.as_os_str())
            && self.rev == stamp.rev
    }

    fn branch_echo_prepare(&mut self, ctx: &egui::Context) {
        if self.closing || self.exiting || self.pending.is_some() || self.recovery_blocks_editor() {
            return;
        }
        let Some(path) = self.file.clone() else {
            return;
        };
        let tools = match self.tools() {
            Ok(tools) => tools,
            Err(error) => {
                self.merge18.message(format!("{error:#}"), true);
                return;
            }
        };
        let target = self.selected_echo_end_clip();
        let Some(pair) = self.merge18.echo_pair(target.ok()) else {
            return;
        };
        let lang = self.merge18.lang;
        self.merge18.clear_review();
        if let Err(error) = super::studio11::bounded_branch_snapshot(&self.cut) {
            self.merge18.message(
                format!(
                    "{}: {error:#}",
                    lang.t(
                        "Не удалось подготовить сравнение",
                        "Could not prepare comparison"
                    )
                ),
                true,
            );
            return;
        }
        let stamp = Arc::new(Stamp {
            path,
            rev: self.rev,
            cut: Arc::new(self.cut.clone()),
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let work_cancel = cancel.clone();
        self.branch_merge_launch(ctx, Stage::EchoRead, Some(cancel), move || {
            let result = (|| {
                if work_cancel.load(Ordering::Relaxed) {
                    bail!("Проверка конца эха отменена");
                }
                echo_end_target(&stamp.cut, pair.clip)?;
                let store = BranchStore::for_project(&stamp.path)?;
                let prepared = store.prepare_echo_end_sibling(
                    pair.current,
                    pair.incoming,
                    &stamp.cut,
                    pair.clip,
                )?;
                let witness =
                    verify_echo_end_source(&tools, prepared.review(), &stamp.cut, &work_cancel)?;
                Ok(EchoChecked { prepared, witness })
            })();
            Reply::EchoPrepared(stamp, pair, result)
        });
    }

    fn branch_echo_reviewed(
        &mut self,
        stamp: Arc<Stamp>,
        pair: EchoPair,
        result: Result<EchoChecked>,
    ) {
        if !self.merge18.open {
            return;
        }
        if !self.echo_context_matches(&stamp, pair) {
            self.branch_merge_stale();
            return;
        }
        match result {
            Ok(checked) => {
                self.merge18.echo_review = Some(EchoReview {
                    stamp,
                    pair,
                    checked: Arc::new(checked),
                });
            }
            Err(error) => {
                let lang = self.merge18.lang;
                self.merge18.message(
                    format!(
                        "{}: {error:#}",
                        lang.t(
                            "Конец эха не проверен",
                            "Echo endpoint could not be verified"
                        )
                    ),
                    true,
                );
            }
        }
    }

    fn branch_echo_commit(&mut self, ctx: &egui::Context) {
        if !self.merge18.confirm
            || self.closing
            || self.exiting
            || self.pending.is_some()
            || self.recovery_blocks_editor()
        {
            return;
        }
        let Some((review, choice)) = self
            .merge18
            .echo_review
            .as_ref()
            .zip(self.merge18.echo_choice)
        else {
            return;
        };
        if !self.echo_context_matches(&review.stamp, review.pair)
            || !review
                .stamp
                .matches(self.file.as_deref(), self.rev, &self.cut)
            || self.selected_echo_end_clip().ok() != Some(review.pair.clip)
        {
            self.branch_merge_stale();
            return;
        }
        if !echo_choice_allowed(review.checked.prepared.review().can_take(), choice) {
            self.merge18.confirm = false;
            return;
        }
        let stamp = review.stamp.clone();
        let pair = review.pair;
        let checked = review.checked.clone();
        self.merge18.confirm = false;
        self.merge18.notice = None;
        self.branch_merge_launch(ctx, Stage::EchoCommit, None, move || {
            let result = BranchStore::for_project(&stamp.path).and_then(|store| {
                store
                    .commit_echo_end_sibling(
                        &checked.prepared,
                        &stamp.cut,
                        choice,
                        &checked.witness,
                    )
                    .map(|merged| merged.map(|merged| (merged, store.list())))
            });
            Reply::EchoCommitted(stamp, pair, choice, result)
        });
    }

    fn branch_echo_committed(
        &mut self,
        stamp: Arc<Stamp>,
        pair: EchoPair,
        choice: EchoEndChoice,
        result: Result<Option<MergeAndList>>,
    ) {
        if !self.echo_context_matches(&stamp, pair)
            || !stamp.matches(self.file.as_deref(), self.rev, &self.cut)
        {
            if let Ok(Some((_, rows))) = result {
                if self.file.as_deref().map(Path::as_os_str) == Some(stamp.path.as_os_str()) {
                    self.branch_refresh_after_merge(rows);
                }
                if self.merge18.open {
                    let lang = self.merge18.lang;
                    self.merge18.clear_review();
                    self.merge18.message(lang.t(
                        "Монтаж изменился. Перенос не принят; резервный снимок уже создан.",
                        "The edit changed. Merge not adopted; a safety revision was already created.",
                    ), true);
                }
            } else if self.merge18.open {
                self.branch_merge_stale();
            }
            return;
        }
        let lang = self.merge18.lang;
        let message = match result {
            Ok(Some((merged, rows))) => {
                let safety = merged.safety_revision.id.get();
                let before = std::mem::replace(&mut self.cut, merged.timeline);
                push(&mut self.history, before);
                self.redo.clear();
                self.invalidate();
                self.sync_edit();
                self.branch_refresh_after_merge(rows);
                self.merge18.revisions = self.branch_merge_revisions();
                match lang {
                    Language::Ru => format!("Перенесён только конечный ключ эха V1 #{}. Резервная ревизия #{safety:02}. Файл проекта не сохранён.", pair.clip),
                    Language::En => format!("Only the Echo endpoint for V1 #{} was merged. Safety revision #{safety:02}. Project file not saved.", pair.clip),
                }
            }
            Ok(None) => match choice {
                EchoEndChoice::KeepCurrent => lang.t(
                    "Оставлен текущий конец эха. Монтаж, Undo и снимки не изменились.",
                    "Kept the current Echo endpoint. The edit, Undo and snapshots are unchanged.",
                ),
                EchoEndChoice::TakeIncoming => lang.t(
                    "Конец эха не изменился. Монтаж, Undo и снимки не изменились.",
                    "The Echo endpoint is unchanged. The edit, Undo and snapshots are unchanged.",
                ),
            }
            .to_owned(),
            Err(error) => {
                self.merge18.clear_review();
                self.merge18.message(
                    format!(
                        "{}: {error:#}",
                        lang.t(
                            "Конец эха не перенесён. Проверьте заново",
                            "Echo endpoint not merged. Verify again",
                        )
                    ),
                    true,
                );
                return;
            }
        };
        self.merge18.clear_review();
        self.merge18.message(message.clone(), false);
        self.note(message);
    }

    fn selected_impact_x_clip(&self) -> Result<u64> {
        let lang = self.merge18.lang;
        let Some(Selection::Video(id)) = self.choice else {
            bail!(
                "{}",
                lang.t(
                    "Выберите клип V1 с установленным смещением X.",
                    "Select a V1 clip with Impact X already assigned."
                )
            );
        };
        if self.cut.track_locks.v1_edit || !self.cut.track_locks.video_edit.is_empty() {
            bail!(
                "{}",
                lang.t(
                    "Снимите блокировку видеодорожек.",
                    "Unlock the video tracks first."
                )
            );
        }
        // Cheap paint-only hint. The worker checks the whole model, canonical
        // bytes, sealed siblings and actual source separately.
        if !matches!(self.cut.base.clips.as_slice(), [clip] if clip.id == id)
            || self.cut.native_v1.is_some()
            || self.cut.impact_x_displacement.is_none()
            || !matches!(self.cut.base.fps, 24 | 60 | 120)
        {
            bail!(
                "{}",
                lang.t(
                    "Нужен один обычный клип V1 с установленным Impact X.",
                    "One ordinary V1 clip with an existing Impact X binding is required."
                )
            );
        }
        Ok(id)
    }

    fn branch_x_save_child(&mut self, ctx: &egui::Context) {
        if self.closing
            || self.exiting
            || self.pending.is_some()
            || self.progress.is_some()
            || self.recovery_blocks_editor()
        {
            return;
        }
        let (Some(path), Some(parent), Ok(clip)) = (
            self.file.clone(),
            self.merge18.x_parent,
            self.selected_impact_x_clip(),
        ) else {
            return;
        };
        let name = self.merge18.x_name.trim().to_owned();
        if name.is_empty()
            || !self
                .merge18
                .revisions
                .iter()
                .any(|r| r.id == parent && r.parent.is_none())
        {
            return;
        }
        self.merge18.clear_review();
        if let Err(error) = super::studio11::bounded_branch_snapshot(&self.cut) {
            self.merge18.message(format!("{error:#}"), true);
            return;
        }
        let stamp = Arc::new(Stamp {
            path,
            rev: self.rev,
            cut: Arc::new(self.cut.clone()),
        });
        self.branch_merge_launch(ctx, Stage::XSave, None, move || {
            let result = impact_x_target(&stamp.cut, clip)
                .and_then(|_| BranchStore::for_project(&stamp.path))
                .and_then(|store| {
                    store
                        .snapshot_impact_x_child(&name, &stamp.cut, parent, clip)
                        .map(|child| (child, store.list()))
                });
            Reply::XSaved(stamp, result)
        });
    }

    fn impact_x_context_matches(&self, stamp: &Stamp, pair: XPair) -> bool {
        self.merge18.open
            && self.merge18.mode == MergeMode::ImpactX
            && matches!(self.choice, Some(Selection::Video(clip)) if clip == pair.clip)
            && self.merge18.x_pair(Some(pair.clip)) == Some(pair)
            && self.file.as_deref().map(Path::as_os_str) == Some(stamp.path.as_os_str())
            && self.rev == stamp.rev
    }

    fn branch_x_prepare(&mut self, ctx: &egui::Context) {
        if self.closing
            || self.exiting
            || self.pending.is_some()
            || self.progress.is_some()
            || self.recovery_blocks_editor()
        {
            return;
        }
        let Some(path) = self.file.clone() else {
            return;
        };
        let tools = match self.tools() {
            Ok(tools) => tools,
            Err(error) => {
                self.merge18.message(format!("{error:#}"), true);
                return;
            }
        };
        let target = self.selected_impact_x_clip();
        let Some(pair) = self.merge18.x_pair(target.ok()) else {
            return;
        };
        let lang = self.merge18.lang;
        self.merge18.clear_review();
        if let Err(error) = super::studio11::bounded_branch_snapshot(&self.cut) {
            self.merge18.message(
                format!(
                    "{}: {error:#}",
                    lang.t(
                        "Не удалось подготовить сравнение",
                        "Could not prepare comparison"
                    )
                ),
                true,
            );
            return;
        }
        let stamp = Arc::new(Stamp {
            path,
            rev: self.rev,
            cut: Arc::new(self.cut.clone()),
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let work_cancel = cancel.clone();
        if let Some(token) = &self.draft_cancel {
            token.store(true, Ordering::Release);
        }
        let gate = self.render_gate.clone();
        self.branch_merge_launch(ctx, Stage::XRead, Some(cancel), move || {
            let result = (|| {
                if work_cancel.load(Ordering::Relaxed) {
                    bail!("Проверка Impact X отменена");
                }
                impact_x_target(&stamp.cut, pair.clip)?;
                let store = BranchStore::for_project(&stamp.path)?;
                let prepared = store.prepare_impact_x_sibling(
                    pair.current,
                    pair.incoming,
                    &stamp.cut,
                    pair.clip,
                )?;
                let _gate = impact_x_render_gate(&gate, &work_cancel)?;
                let witness =
                    verify_impact_x_source(&tools, prepared.review(), &stamp.cut, &work_cancel)?;
                Ok(XChecked { prepared, witness })
            })();
            Reply::XPrepared(stamp, pair, result)
        });
    }

    fn branch_x_reviewed(
        &mut self,
        ctx: &egui::Context,
        stamp: Arc<Stamp>,
        pair: XPair,
        result: Result<XChecked>,
    ) {
        if !self.merge18.open {
            return;
        }
        if !self.impact_x_context_matches(&stamp, pair)
            || !stamp.matches(self.file.as_deref(), self.rev, &self.cut)
        {
            self.branch_merge_stale();
            return;
        }
        let result = result.and_then(|checked| {
            let pictures = checked
                .witness
                .frame()
                .map(|frame| XPictures::from_ab(ctx, frame, checked.prepared.review().fps()))
                .transpose()?;
            Ok(XReview {
                stamp,
                pair,
                checked: Arc::new(checked),
                pictures,
            })
        });
        match result {
            Ok(review) => {
                self.merge18.x_review = Some(review);
            }
            Err(error) => {
                let lang = self.merge18.lang;
                self.merge18.message(
                    format!(
                        "{}: {error:#}",
                        lang.t("Смещение X не проверено", "Impact X could not be verified")
                    ),
                    true,
                );
            }
        }
    }

    fn branch_x_commit(&mut self, ctx: &egui::Context) {
        if !self.merge18.confirm
            || self.closing
            || self.exiting
            || self.pending.is_some()
            || self.progress.is_some()
            || self.recovery_blocks_editor()
        {
            return;
        }
        let Some((review, choice)) = self.merge18.x_review.as_ref().zip(self.merge18.x_choice)
        else {
            return;
        };
        if !self.impact_x_context_matches(&review.stamp, review.pair)
            || !review
                .stamp
                .matches(self.file.as_deref(), self.rev, &self.cut)
            || self.selected_impact_x_clip().ok() != Some(review.pair.clip)
        {
            self.branch_merge_stale();
            return;
        }
        if !impact_x_choice_allowed(review.can_take(), choice) {
            self.merge18.confirm = false;
            return;
        }
        let stamp = review.stamp.clone();
        let pair = review.pair;
        let checked = review.checked.clone();
        self.merge18.confirm = false;
        self.merge18.notice = None;
        self.branch_merge_launch(ctx, Stage::XCommit, None, move || {
            let result = BranchStore::for_project(&stamp.path).and_then(|store| {
                store
                    .commit_impact_x_sibling(
                        &checked.prepared,
                        &stamp.cut,
                        choice,
                        &checked.witness,
                    )
                    .map(|merged| merged.map(|merged| (merged, store.list())))
            });
            Reply::XCommitted(stamp, pair, choice, result)
        });
    }

    fn branch_x_committed(
        &mut self,
        stamp: Arc<Stamp>,
        pair: XPair,
        choice: ImpactXChoice,
        result: Result<Option<MergeAndList>>,
    ) {
        if !self.impact_x_context_matches(&stamp, pair)
            || !stamp.matches(self.file.as_deref(), self.rev, &self.cut)
        {
            if let Ok(Some((_, rows))) = result {
                if self.file.as_deref().map(Path::as_os_str) == Some(stamp.path.as_os_str()) {
                    self.branch_refresh_after_merge(rows);
                }
                if self.merge18.open {
                    let lang = self.merge18.lang;
                    self.merge18.clear_review();
                    self.merge18.message(lang.t(
                        "Монтаж изменился. Перенос не принят; резервный снимок уже создан.",
                        "The edit changed. Merge not adopted; a safety revision was already created.",
                    ), true);
                }
            } else if self.merge18.open {
                self.branch_merge_stale();
            }
            return;
        }
        let lang = self.merge18.lang;
        let message = match result {
            Ok(Some((merged, rows))) => {
                let safety = merged.safety_revision.id.get();
                let before = std::mem::replace(&mut self.cut, merged.timeline);
                push(&mut self.history, before);
                self.redo.clear();
                self.invalidate();
                self.sync_edit();
                self.branch_refresh_after_merge(rows);
                self.merge18.revisions = self.branch_merge_revisions();
                match lang {
                    Language::Ru => format!("Перенесено только смещение X для V1 #{}. Резервная ревизия #{safety:02}. Файл проекта не сохранён.", pair.clip),
                    Language::En => format!("Only Impact X for V1 #{} was merged. Safety revision #{safety:02}. Project file not saved.", pair.clip),
                }
            }
            Ok(None) => match choice {
                ImpactXChoice::KeepCurrent => lang.t(
                    "Оставлено текущее смещение X. Монтаж, Undo и снимки не изменились.",
                    "Kept current Impact X. The edit, Undo and snapshots are unchanged.",
                ),
                ImpactXChoice::TakeIncoming => lang.t(
                    "Смещение X не изменилось. Монтаж, Undo и снимки не изменились.",
                    "Impact X is unchanged. The edit, Undo and snapshots are unchanged.",
                ),
            }
            .to_owned(),
            Err(error) => {
                self.merge18.clear_review();
                self.merge18.message(
                    format!(
                        "{}: {error:#}",
                        lang.t(
                            "Смещение X не перенесено. Проверьте заново",
                            "Impact X not merged. Verify again",
                        )
                    ),
                    true,
                );
                return;
            }
        };
        self.merge18.clear_review();
        self.merge18.message(message.clone(), false);
        self.note(message);
    }

    fn selected_native_slip_clip(&self) -> Option<u64> {
        let Some(Selection::Video(id)) = self.choice else {
            return None;
        };
        let clock = self
            .cut
            .native_v1
            .as_ref()
            .filter(|clock| matches!(clock.fps, 24 | 60 | 120))?;
        clock.clips.iter().any(|clip| clip.id == id).then_some(id)
    }

    fn native_slip_context_matches(&self, stamp: &Stamp, pair: NativePair) -> bool {
        self.merge18.open
            && self.merge18.mode == MergeMode::NativeSlip
            && self.merge18.native_pair(self.selected_native_slip_clip()) == Some(pair)
            && self.file.as_deref() == Some(stamp.path.as_path())
            && self.rev == stamp.rev
    }

    fn branch_cancel_proof(&mut self, close: bool) {
        let Some(flag) = self
            .merge18
            .job
            .as_ref()
            .and_then(|job| job.cancel.as_ref())
        else {
            // A confirmed Take can be publishing its journal. Do not pretend
            // that hiding the modal can roll back that non-cancellable transaction.
            return;
        };
        flag.store(true, Ordering::Release);
        self.merge18.clear_review();
        if close {
            self.merge18.open = false;
        } else {
            let lang = self.merge18.lang;
            self.merge18.message(
                lang.t(
                    "Проверка отменена. Монтаж и снимки не изменились.",
                    "Verification cancelled. The edit and snapshots are unchanged.",
                ),
                false,
            );
        }
    }

    fn branch_native_slip_prepare(&mut self, ctx: &egui::Context) {
        if self.closing || self.exiting || self.pending.is_some() || self.recovery_blocks_editor() {
            return;
        }
        let Some(path) = self.file.clone() else {
            return;
        };
        let Some(pair) = self.merge18.native_pair(self.selected_native_slip_clip()) else {
            return;
        };
        let lang = self.merge18.lang;
        self.merge18.clear_review();
        let tools = match self.tools() {
            Ok(tools) => tools,
            Err(error) => {
                self.merge18.message(
                    format!(
                        "{}: {error:#}",
                        lang.t(
                            "Средства проверки недоступны",
                            "Source verification tools unavailable"
                        )
                    ),
                    true,
                );
                return;
            }
        };
        if let Err(error) = NativeSlipReview::preflight_capture(&self.cut) {
            self.merge18.message(
                format!(
                    "{}: {error:#}",
                    lang.t(
                        "Не удалось подготовить сравнение",
                        "Could not prepare comparison"
                    )
                ),
                true,
            );
            return;
        }
        let stamp = Arc::new(Stamp {
            path,
            rev: self.rev,
            cut: Arc::new(self.cut.clone()),
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let work_cancel = cancel.clone();
        self.branch_merge_launch(ctx, Stage::NativeRead, Some(cancel), move || {
            let result = (|| {
                if work_cancel.load(Ordering::Relaxed) {
                    bail!("Проверка Native Slip отменена");
                }
                let store = BranchStore::for_project(&stamp.path)?;
                let prepared = store.prepare_native_slip_sibling(
                    pair.current,
                    pair.incoming,
                    &stamp.cut,
                    pair.clip,
                )?;
                let witness =
                    verify_native_branch_slip_source(&tools, prepared.review(), &work_cancel)?;
                Ok(NativeChecked { prepared, witness })
            })();
            Reply::NativePrepared(stamp, pair, result)
        });
    }

    fn branch_native_slip_reviewed(
        &mut self,
        stamp: Arc<Stamp>,
        pair: NativePair,
        result: Result<NativeChecked>,
    ) {
        if !self.merge18.open {
            return;
        }
        if !self.native_slip_context_matches(&stamp, pair) {
            self.branch_merge_stale();
            return;
        }
        match result {
            Ok(checked) => {
                self.merge18.native_review = Some(NativeReview {
                    stamp,
                    pair,
                    checked: Arc::new(checked),
                });
            }
            Err(error) => {
                let lang = self.merge18.lang;
                self.merge18.message(
                    format!(
                        "{}: {error:#}",
                        lang.t("Native Slip не проверен", "Native Slip verification failed")
                    ),
                    true,
                );
            }
        }
    }

    fn branch_native_slip_commit(&mut self, ctx: &egui::Context) {
        if !self.merge18.confirm
            || self.closing
            || self.exiting
            || self.pending.is_some()
            || self.recovery_blocks_editor()
        {
            return;
        }
        let (Some(review), Some(choice)) =
            (&self.merge18.native_review, self.merge18.native_choice)
        else {
            return;
        };
        if !self.native_slip_context_matches(&review.stamp, review.pair)
            || !review
                .stamp
                .matches(self.file.as_deref(), self.rev, &self.cut)
        {
            self.branch_merge_stale();
            return;
        }
        if review
            .checked
            .prepared
            .review()
            .revalidate_live(&self.cut)
            .is_err()
        {
            self.branch_merge_stale();
            return;
        }
        let stamp = review.stamp.clone();
        let pair = review.pair;
        let checked = review.checked.clone();
        self.merge18.confirm = false;
        self.merge18.notice = None;
        self.branch_merge_launch(ctx, Stage::NativeCommit, None, move || {
            let result = BranchStore::for_project(&stamp.path).and_then(|store| {
                store
                    .commit_native_slip_sibling(
                        &checked.prepared,
                        &stamp.cut,
                        Some(choice),
                        &checked.witness,
                    )
                    .map(|merged| merged.map(|merged| (merged, store.list())))
            });
            Reply::NativeCommitted(stamp, pair, choice, result)
        });
    }

    fn branch_native_slip_committed(
        &mut self,
        stamp: Arc<Stamp>,
        pair: NativePair,
        choice: NativeSlipChoice,
        result: Result<Option<MergeAndList>>,
    ) {
        if !self.native_slip_context_matches(&stamp, pair)
            || !stamp.matches(self.file.as_deref(), self.rev, &self.cut)
        {
            if let Ok(Some((_, rows))) = result {
                if self.file.as_deref() == Some(stamp.path.as_path()) {
                    self.branch_refresh_after_merge(rows);
                }
            }
            if self.merge18.open {
                self.branch_merge_stale();
            }
            return;
        }
        let lang = self.merge18.lang;
        let message = match result {
            Ok(Some((merged, rows))) => {
                let safety = merged.safety_revision.id.get();
                // The branch store already verified the exact candidate and its
                // original. Keep a single snapshot and don't run generic repair
                // over the specific ranges that the user reviewed.
                let before = std::mem::replace(&mut self.cut, merged.timeline);
                push(&mut self.history, before);
                self.redo.clear();
                self.invalidate();
                self.sync_edit();
                self.branch_refresh_after_merge(rows);
                self.merge18.revisions = self.branch_merge_revisions();
                match lang {
                    Language::Ru => format!("Перенесён только Slip клипа #{}. Резервная ревизия #{safety:02}. Файл проекта не сохранён.", pair.clip),
                    Language::En => format!("Only clip #{} Slip was merged. Safety revision #{safety:02}. The project file has not been saved.", pair.clip),
                }
            }
            Ok(None) => match choice {
                NativeSlipChoice::KeepCurrent => lang.t(
                    "Оставлен текущий Slip. Монтаж и снимки не изменились.",
                    "Kept the current Slip. The edit and snapshots are unchanged.",
                ),
                NativeSlipChoice::TakeIncoming => lang.t(
                    "Исходные участки совпадают. Монтаж и снимки не изменились.",
                    "The source ranges already match. The edit and snapshots are unchanged.",
                ),
            }
            .to_owned(),
            Err(error) => {
                self.merge18.clear_review();
                self.merge18.message(
                    format!(
                        "{}: {error:#}",
                        lang.t(
                            "Native Slip не перенесён; проверьте заново",
                            "Native Slip was not merged; verify again"
                        )
                    ),
                    true,
                );
                return;
            }
        };
        self.merge18.clear_review();
        self.merge18.message(message.clone(), false);
        self.note(message);
    }

    fn branch_merge_stale(&mut self) {
        let lang = self.merge18.lang;
        self.merge18.clear_review();
        self.merge18.message(
            lang.t(
                "Монтаж или файл проекта изменился. Ничего не перенесено; сравните заново.",
                "The edit or project file changed. Nothing was merged; compare again.",
            ),
            true,
        );
    }

    fn branch_merge_poll(&mut self, ctx: &egui::Context) {
        let Some(pending) = &self.merge18.job else {
            return;
        };
        let lang = self.merge18.lang;
        let stage = pending.stage;
        let reply = match pending.rx.try_recv() {
            Ok(reply) => reply,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                if matches!(stage, Stage::VisualFrame) {
                    self.merge18.visual.retire();
                }
                if stage.is_audio() {
                    self.merge18.audio.finish_worker();
                    self.merge18.audio.retire();
                }
                self.merge18.job = None;
                self.merge18.message(
                    lang.t(
                        "Операция завершилась без ответа. Монтаж не изменён.",
                        "Operation stopped without a response. The edit is unchanged.",
                    ),
                    true,
                );
                return;
            }
        };
        let canceled = pending
            .cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed));
        if stage.is_audio() {
            self.merge18.audio.finish_worker();
            ctx.request_repaint();
        }
        self.merge18.job = None;
        // A stopped audition may keep a valid ready pair. Its typed stop
        // response must be reconciled; canceled prepares never publish.
        if canceled && !matches!(stage, Stage::AudioPlay) {
            return;
        }
        match reply {
            Reply::AudioPrepared(stamp, result) => self.finish_branch_audio(stamp, result),
            Reply::AudioPlayed(stamp, side, result) => self.finish_branch_audition(stamp, side, result),
            Reply::VisualFrame(stamp, result) => self.finish_branch_visual(ctx, stamp, result),
            Reply::Prepared(stamp, result) => {
                if !stamp.matches(self.file.as_deref(), self.rev, &self.cut) {
                    self.branch_merge_stale();
                    return;
                }
                match result {
                    Ok(prepared) => {
                        self.merge18.review = Some(Review {
                            stamp,
                            prepared: Arc::new(prepared),
                        });
                    }
                    Err(error) => self.merge18.message(
                        format!(
                            "{}: {error:#}",
                            lang.t("Не удалось сравнить", "Comparison failed")
                        ),
                        true,
                    ),
                }
            }
            Reply::Committed(stamp, selected, Ok((merged, rows))) => {
                if !stamp.matches(self.file.as_deref(), self.rev, &self.cut) {
                    // The worker may already have written the safety revision, but
                    // must not replace a different live edit or a different project.
                    if self.file.as_deref() == Some(stamp.path.as_path()) {
                        self.branch_refresh_after_merge(rows);
                    }
                    self.branch_merge_stale();
                    return;
                }
                let safety_id = merged.safety_revision.id.get();
                // The worker has validated the exact result. Adopt it once,
                // using the same single Undo snapshot as legacy branch restore.
                let before = std::mem::replace(&mut self.cut, merged.timeline);
                push(&mut self.history, before);
                self.redo.clear();
                self.invalidate();
                self.sync_edit();
                self.branch_refresh_after_merge(rows);
                self.merge18.revisions = self.branch_merge_revisions();
                self.merge18.clear_review();
                let message = match lang {
                    Language::Ru => format!("Перенесено групп: {selected}. Резервная ревизия #{safety_id:02}. Файл проекта не сохранён."),
                    Language::En => format!("Merged groups: {selected}. Safety revision #{safety_id:02}. The project file has not been saved."),
                };
                self.merge18.message(message.clone(), false);
                self.note(message);
            }
            Reply::NativePrepared(stamp, pair, result) => {
                self.branch_native_slip_reviewed(stamp, pair, result);
            }
            Reply::NativeCommitted(stamp, pair, choice, result) => {
                self.branch_native_slip_committed(stamp, pair, choice, result);
            }
            Reply::XSaved(stamp, result) => {
                let same_path =
                    self.file.as_deref().map(Path::as_os_str) == Some(stamp.path.as_os_str());
                match result {
                    Ok((child, rows)) if same_path => {
                        self.branch_refresh_after_merge(rows);
                        self.merge18.revisions = self.branch_merge_revisions();
                        self.merge18.x_name.clear();
                        self.merge18.message(
                            match lang {
                                Language::Ru => format!(
                                    "Сохранена дочерняя ревизия Impact X #{}. Файл проекта не изменён.",
                                    child.id.get()
                                ),
                                Language::En => format!(
                                    "Impact X child #{} saved. The project file is unchanged.",
                                    child.id.get()
                                ),
                            },
                            false,
                        );
                    }
                    Ok(_) => {}
                    Err(error) if self.merge18.open && same_path => {
                        self.merge18.message(format!("{error:#}"), true)
                    }
                    Err(_) => {}
                }
            }
            Reply::XPrepared(stamp, pair, result) => {
                self.branch_x_reviewed(ctx, stamp, pair, result)
            }
            Reply::XCommitted(stamp, pair, choice, result) => {
                self.branch_x_committed(stamp, pair, choice, result)
            }
            Reply::EchoSaved(stamp, result) => {
                let same_path =
                    self.file.as_deref().map(Path::as_os_str) == Some(stamp.path.as_os_str());
                match result {
                    Ok((child, rows)) if same_path => {
                        self.branch_refresh_after_merge(rows);
                        self.merge18.revisions = self.branch_merge_revisions();
                        self.merge18.echo_name.clear();
                        self.merge18.message(
                            match lang {
                                Language::Ru => format!(
                                    "Сохранён дочерний конец эха #{}. Файл проекта не изменён.",
                                    child.id.get()
                                ),
                                Language::En => format!(
                                    "Echo endpoint child #{} saved. The project file is unchanged.",
                                    child.id.get()
                                ),
                            },
                            false,
                        );
                    }
                    Ok(_) => {}
                    Err(error) if self.merge18.open && same_path => {
                        self.merge18.message(format!("{error:#}"), true)
                    }
                    Err(_) => {}
                }
            }
            Reply::EchoPrepared(stamp, pair, result) => {
                self.branch_echo_reviewed(stamp, pair, result)
            }
            Reply::EchoCommitted(stamp, pair, choice, result) => {
                self.branch_echo_committed(stamp, pair, choice, result)
            }
            Reply::WeightPrepared(stamp, pair, result) => {
                self.branch_weight_reviewed(stamp, pair, result);
            }
            Reply::WeightCommitted(stamp, pair, choice, result) => {
                self.branch_weight_committed(stamp, pair, choice, result);
            }
            Reply::Committed(stamp, _, Err(error)) => {
                if !stamp.matches(self.file.as_deref(), self.rev, &self.cut) {
                    self.branch_merge_stale();
                    return;
                }
                self.merge18.message(
                    format!(
                        "{}: {error:#}",
                        lang.t("Не удалось перенести изменения", "Merge failed")
                    ),
                    true,
                );
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Look,
    ClipVolume,
    AudioGain,
    Transition,
    ReadOnly,
}
impl Group {
    fn of(key: MergeKey) -> Self {
        match key {
            MergeKey::ClipLook(_) => Self::Look,
            MergeKey::ClipVolume(_) => Self::ClipVolume,
            MergeKey::AudioGain(_) => Self::AudioGain,
            MergeKey::Transition(_) => Self::Transition,
            MergeKey::TimelineStructure | MergeKey::Other => Self::ReadOnly,
        }
    }

    fn heading(self, lang: Language) -> &'static str {
        match self {
            Self::Look => lang.t("Вид клипа V1", "V1 clip look"),
            Self::ClipVolume => lang.t("Громкость клипа V1", "V1 clip volume"),
            Self::AudioGain => lang.t("Уровень отдельного аудио", "Audio clip gain"),
            Self::Transition => lang.t("Переходы V1", "V1 transitions"),
            Self::ReadOnly => lang.t(
                "Другие различия, только просмотр",
                "Other differences, read-only",
            ),
        }
    }
}

fn review_rows_height(screen_height: f32) -> f32 {
    (screen_height - 440.0).clamp(194.0, 445.0)
}

fn review_scroll(height: f32) -> egui::ScrollArea {
    // The modal's initial available rect is content-sized. Reserve a real
    // review viewport but still shrink when the actual comparison is short.
    egui::ScrollArea::vertical()
        .id_salt("branch18.rows")
        .auto_shrink([false, true])
        .max_height(height)
        .min_scrolled_height(height)
}

fn show_merge(
    ui: &mut egui::Ui,
    state: &mut BranchMergeUi,
    rows_h: f32,
    native_target: Option<u64>,
    weight_target: &Result<u64, String>,
    echo_target: &Result<u64, String>,
    x_target: &Result<u64, String>,
    visual_available: bool,
    audio_available: bool,
    audio_playable: bool,
) -> Option<Action> {
    let mut action = None;
    let busy = state.job.is_some();
    let audio_busy = state.job.as_ref().is_some_and(|job| job.stage.is_audio());
    ui.horizontal_wrapped(|ui| {
        ui.label(
            Rich::new("Timeline Branches")
                .size(23.0)
                .strong()
                .color(design::TEXT),
        );
        ui.label(
            Rich::new(state.lang.t("СРАВНЕНИЕ", "COMPARE"))
                .small()
                .strong()
                .color(design::MINT),
        );
        ui.separator();
        ui.add_enabled_ui(!busy, |ui| {
            ui.selectable_value(&mut state.lang, Language::Ru, "RU");
            ui.selectable_value(&mut state.lang, Language::En, "EN");
        });
    });
    let lang = state.lang;
    let old_mode = state.mode;
    ui.add_enabled_ui((!busy || audio_busy) && !state.confirm, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(
                &mut state.mode,
                MergeMode::Legacy,
                lang.t("Ручное сравнение", "Manual comparison"),
            );
            ui.selectable_value(
                &mut state.mode,
                MergeMode::Siblings,
                lang.t("Родственные снимки", "Confirmed siblings"),
            );
            ui.selectable_value(&mut state.mode, MergeMode::NativeSlip, "Native Slip");
            ui.selectable_value(
                &mut state.mode,
                MergeMode::WeightMode,
                lang.t("Две маски (Min/Max)", "Two masks (Min/Max)"),
            );
            ui.selectable_value(
                &mut state.mode,
                MergeMode::EchoEnd,
                lang.t("Конец эха", "Echo endpoint"),
            );
            ui.selectable_value(
                &mut state.mode,
                MergeMode::ImpactX,
                lang.t("Смещение X", "Impact X"),
            );
            ui.selectable_value(
                &mut state.mode,
                MergeMode::VisualFrame,
                lang.t("Кадр двух ревизий", "Frame from two revisions"),
            );
            ui.selectable_value(&mut state.mode, MergeMode::Audio, lang.t("Звук A/B", "Audio A/B"));
        });
    });
    state.after_mode_choice(old_mode);
    if state.mode == MergeMode::Audio {
        return audio_ui::panel(ui, state, audio_available, audio_playable);
    }
    if audio_busy {
        ui.spinner();
        ui.weak(lang.t("Завершаем сравнение звука…", "Stopping audio comparison…"));
        return ui.button(lang.t("Закрыть", "Close")).clicked().then_some(Action::Close);
    }
    if state.mode == MergeMode::VisualFrame {
        return visual_ui::panel(ui, state, rows_h, visual_available);
    }
    if state.mode == MergeMode::NativeSlip {
        return show_native_slip(ui, state, native_target);
    }
    if state.mode == MergeMode::WeightMode {
        return show_weight_mode(ui, state, weight_target);
    }
    if state.mode == MergeMode::EchoEnd {
        return show_echo_end(ui, state, echo_target);
    }
    if state.mode == MergeMode::ImpactX {
        return show_impact_x_merge(ui, state, x_target);
    }
    let siblings = state.mode == MergeMode::Siblings;
    ui.label(
        Rich::new(if siblings {
            lang.t("Два сохранённых дочерних снимка одного родителя. Монтаж должен точно совпадать с выбранным текущим снимком.",
                "Two saved children of one parent. The live edit must exactly match the selected Current snapshot.")
        } else { lang.t(
            "Сравните ревизию с текущим монтажом. Проект не перезаписывается.",
            "Compare a revision with your current edit. This does not overwrite the project.",
        ) })
        .color(design::MUTED),
    );
    ui.add_space(6.0);
    let mut changed_revision = false;
    ui.add_enabled_ui(!busy && !state.confirm, |ui| {
        ui.horizontal_wrapped(|ui| {
            if siblings {
                ui.label(lang.t("Текущий сохранённый", "Saved Current"));
                changed_revision |= child_choice(
                    ui,
                    "current",
                    &state.revisions,
                    &mut state.sibling_current,
                    state.sibling_incoming,
                    lang,
                );
                ui.label(lang.t("Входящий", "Incoming"));
                changed_revision |= child_choice(
                    ui,
                    "incoming",
                    &state.revisions,
                    &mut state.sibling_incoming,
                    state.sibling_current,
                    lang,
                );
                let can_compare = state.sibling_current.is_some()
                    && state.sibling_incoming.is_some()
                    && state.sibling_current != state.sibling_incoming;
                if ui
                    .add_enabled(
                        can_compare,
                        egui::Button::new(lang.t("Сравнить", "Compare")),
                    )
                    .clicked()
                {
                    action = Some(Action::Prepare);
                }
                return;
            }
            ui.label(lang.t("Источник", "Source"));
            changed_revision |= revision_choice(
                ui,
                "incoming",
                &state.revisions,
                &mut state.incoming,
                None,
                lang,
                false,
            );
            if state.base.is_some() && state.incoming == state.base {
                state.base = None;
                changed_revision = true;
            }
            ui.label(lang.t("База", "Base"));
            changed_revision |= revision_choice(
                ui,
                "base",
                &state.revisions,
                &mut state.base,
                state.incoming,
                lang,
                true,
            );
            if ui
                .add_enabled(
                    state.incoming.is_some(),
                    egui::Button::new(lang.t("Сравнить", "Compare")),
                )
                .clicked()
            {
                action = Some(Action::Prepare);
            }
        });
    });
    if changed_revision {
        state.clear_review();
    }
    ui.label(Rich::new(if siblings {
        lang.t("База определяется после проверки общего родителя. Обычные снимки не выбираются вместо дочерних.",
            "The base is derived after checking the common parent. Standalone snapshots are not substituted for children.")
    } else { lang.t(
        "Выберите ревизию, с которой действительно начали обе версии. Без базы доступен только просмотр.",
        "Choose the revision both edits actually started from. Without a base, comparison is read-only.",
    ) }).small().color(design::MUTED));

    ui.add_space(4.0);
    ui.separator();
    if let Some(job) = &state.job {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(match job.stage {
                Stage::Read => lang.t("Читаем локальные ревизии…", "Reading local revisions…"),
                Stage::Commit => lang.t(
                    "Проверяем выбор и записываем резервную ревизию…",
                    "Checking the selection and writing a safety revision…",
                ),
                Stage::NativeRead
                | Stage::NativeCommit
                | Stage::WeightRead
                | Stage::WeightCommit
                | Stage::EchoRead
                | Stage::EchoCommit
                | Stage::EchoSave
                | Stage::XRead
                | Stage::XCommit
                | Stage::XSave
                | Stage::VisualFrame
                | Stage::AudioPrepare
                | Stage::AudioPlay => {
                    unreachable!("Specialized reviews have a separate view")
                }
            });
        });
    }

    if let Some(review) = &state.review {
        let based = review.prepared.base.is_some();
        let rows = review.prepared.plan.rows();
        ui.horizontal_wrapped(|ui| {
            if let Some(current) = review.prepared.confirmed_current() {
                ui.label(
                    Rich::new(format!(
                        "{}: {}",
                        lang.t("Текущий", "Current"),
                        revision_title(current)
                    ))
                    .strong(),
                );
            }
            ui.label(
                Rich::new(format!(
                    "{}: {}",
                    if siblings {
                        lang.t("Входящий", "Incoming")
                    } else {
                        lang.t("Источник", "Source")
                    },
                    revision_title(&review.prepared.incoming)
                ))
                .strong(),
            );
            if let Some(base) = &review.prepared.base {
                ui.label(
                    Rich::new(format!(
                        "{}: {}",
                        if siblings {
                            lang.t("Подтверждённый родитель", "Confirmed parent")
                        } else {
                            lang.t("База", "Base")
                        },
                        revision_title(base)
                    ))
                    .color(design::MUTED),
                );
            } else {
                ui.label(
                    Rich::new(lang.t("Без базы, только просмотр", "No base, view only"))
                        .small()
                        .color(design::TITLE),
                );
            }
        });
        if rows.is_empty() {
            ui.label(lang.t("Различий нет.", "No differences."));
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.label(Rich::new(format!("{}: {}", lang.t("Строки", "Rows"), rows.len()))
                    .small().monospace().color(design::MINT))
                    .on_hover_text(lang.t("Прокрутите для просмотра остальных строк.", "Scroll to see the rest of the comparison."));
                ui.label(Rich::new(if siblings {
                    lang.t("Решите каждый конфликт. Неконфликтные входящие группы можно взять по желанию.",
                        "Resolve every conflict. Non-conflicting incoming groups are optional.")
                } else { lang.t(
                    "Можно отметить только изменения источника без конфликта. Остальные строки не переносятся.",
                    "Only conflict-free incoming changes can be selected. Other rows are read-only.",
                ) }).small().color(design::MUTED));
            });
            let height = if siblings {
                (rows_h - 48.0).max(150.0)
            } else {
                rows_h
            };
            let max_h = if state.confirm {
                (height - 64.0).max(110.0)
            } else {
                height
            };
            review_scroll(max_h).show(ui, |ui| {
                let groups = [
                    Group::Look,
                    Group::ClipVolume,
                    Group::AudioGain,
                    Group::Transition,
                    Group::ReadOnly,
                ];
                for group in groups {
                    let group_rows = rows
                        .iter()
                        .enumerate()
                        .filter(|(_, row)| Group::of(row.key) == group);
                    if group_rows.clone().next().is_none() {
                        continue;
                    }
                    ui.add_space(4.0);
                    ui.label(
                        Rich::new(group.heading(lang))
                            .strong()
                            .small()
                            .color(design::MINT),
                    );
                    for (index, row) in group_rows {
                        merge_row(
                            ui,
                            row,
                            index,
                            based,
                            !busy && !state.confirm,
                            &mut state.selected,
                            siblings.then_some(&mut state.decisions),
                            lang,
                        );
                    }
                }
            });
        }
    } else if !busy && state.notice.is_none() {
        ui.label(
            Rich::new(if siblings {
                lang.t(
                    "Выберите оба дочерних снимка без автоматического назначения.",
                    "Select both child snapshots explicitly.",
                )
            } else {
                lang.t(
                    "Выберите источник и нажмите «Сравнить».",
                    "Pick a source and select Compare.",
                )
            })
            .color(design::MUTED),
        );
    }

    if let Some((message, error)) = &state.notice {
        ui.label(Rich::new(message).small().color(if *error {
            C::LIGHT_RED
        } else {
            design::MINT
        }));
    }
    ui.separator();
    let summary = state.sibling_selection().0;
    let count = if siblings {
        summary.take
    } else {
        state.selection().len()
    };
    let ready = state.can_commit();
    if siblings && state.review.is_some() {
        let message = match lang {
            Language::Ru => format!(
                "Взять: {} · оставить текущие: {} · без решения: {}",
                summary.take, summary.keep, summary.unresolved
            ),
            Language::En => format!(
                "Take incoming: {} · keep current: {} · unresolved: {}",
                summary.take, summary.keep, summary.unresolved
            ),
        };
        ui.label(Rich::new(message).small().color(if summary.unresolved > 0 {
            design::TITLE
        } else {
            design::MINT
        }));
    }
    if state.confirm {
        ui.label(Rich::new(lang.t(
            "Перед переносом будет создана локальная резервная ревизия. Файл проекта изменится только после «Сохранить».",
            "A local safety revision will be created before merging. The project file changes only after Save.",
        )).color(design::TITLE));
        ui.horizontal_wrapped(|ui| {
            let label = format!(
                "{} ({count})",
                if siblings {
                    lang.t("Подтвердить решения", "Confirm choices")
                } else {
                    lang.t("Подтвердить перенос", "Confirm merge")
                }
            );
            if ui.add_enabled(!busy && ready, mint_button(label)).clicked() {
                action = Some(Action::Commit);
            }
            if ui
                .add_enabled(!busy, egui::Button::new(lang.t("Назад", "Back")))
                .clicked()
            {
                action = Some(Action::CancelConfirm);
            }
            if siblings
                && ui
                    .add_enabled(!busy, egui::Button::new(lang.t("Отклонить", "Reject")))
                    .clicked()
            {
                action = Some(Action::Reject);
            }
        });
    } else {
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(!busy, egui::Button::new(lang.t("Закрыть", "Close")))
                .clicked()
            {
                action = Some(Action::Close);
            }
            let label = format!(
                "{} ({count})",
                if siblings {
                    lang.t("Применить решения", "Apply choices")
                } else {
                    lang.t("Перенести выбранное", "Merge selected")
                }
            );
            if ui.add_enabled(!busy && ready, mint_button(label)).clicked() {
                action = Some(Action::Confirm);
            }
            if siblings
                && state.review.is_some()
                && ui
                    .add_enabled(!busy, egui::Button::new(lang.t("Отклонить", "Reject")))
                    .clicked()
            {
                action = Some(Action::Reject);
            }
            ui.label(
                Rich::new(lang.t(
                    "Перенос отменяется одним Undo. Обычное восстановление осталось в «Ветках».",
                    "Merge is a single Undo step. Full restore remains in Branches.",
                ))
                .small()
                .color(design::MUTED),
            );
        });
    }
    action
}

fn show_native_slip(
    ui: &mut egui::Ui,
    state: &mut BranchMergeUi,
    target: Option<u64>,
) -> Option<Action> {
    let lang = state.lang;
    let busy = state.job.is_some();
    let mut action = None;
    ui.label(Rich::new(lang.t(
        "Перенос одного Slip между дочерними снимками. Меняется только участок исходника, место клипа в программе не сдвигается.",
        "Merge one Slip between siblings. Only the source range changes; the clip stays at its existing Program position.",
    )).color(design::MUTED));
    ui.horizontal_wrapped(|ui| {
        match target {
            Some(id) => {
                ui.label(
                    Rich::new(format!("{} #{id}", lang.t("Клип V1", "V1 clip")))
                        .strong()
                        .color(design::MINT),
                );
            }
            None => {
                ui.label(
                    Rich::new(lang.t(
                        "Закройте сравнение и выберите клип V1 с точными кадрами (24/60/120).",
                        "Close comparison and select a Native V1 clip (24/60/120).",
                    ))
                    .color(design::TITLE),
                );
            }
        }
        ui.weak(lang.t(
            "Один локальный CFR-исходник без звукового потока.",
            "One local CFR original without an audio stream.",
        ));
    });
    ui.add_space(4.0);
    let mut changed = false;
    ui.add_enabled_ui(!busy && !state.confirm, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(lang.t("Текущий сохранённый", "Saved Current"));
            changed |= child_choice(
                ui,
                "native-current",
                &state.revisions,
                &mut state.native_current,
                state.native_incoming,
                lang,
            );
            ui.label(lang.t("Входящий", "Incoming"));
            changed |= child_choice(
                ui,
                "native-incoming",
                &state.revisions,
                &mut state.native_incoming,
                state.native_current,
                lang,
            );
            if ui
                .add_enabled(
                    state.native_pair(target).is_some(),
                    egui::Button::new(lang.t("Проверить Native Slip", "Verify Native Slip")),
                )
                .clicked()
            {
                action = Some(Action::Prepare);
            }
        });
    });
    if changed {
        state.clear_review();
    }
    ui.separator();
    if let Some(job) = &state.job {
        ui.horizontal_wrapped(|ui| {
            ui.spinner();
            ui.label(match job.stage {
                Stage::NativeRead
                    if job
                        .cancel
                        .as_ref()
                        .is_some_and(|flag| flag.load(Ordering::Relaxed)) =>
                {
                    lang.t("Останавливаем проверку…", "Stopping verification…")
                }
                Stage::NativeRead => lang.t(
                    "Сверяем ревизии и физические кадры исходника…",
                    "Checking revisions and physical source frames…",
                ),
                Stage::NativeCommit => lang.t(
                    "Сверяем решение, снимки и исходник…",
                    "Rechecking the choice, snapshots, and original…",
                ),
                _ => unreachable!("Other review has a separate view"),
            });
        });
    }
    if let Some(review) = &state.native_review {
        let prep = &review.checked.prepared;
        let data = prep.review();
        ui.horizontal_wrapped(|ui| {
            ui.label(
                Rich::new(if data.conflict() {
                    lang.t("КОНФЛИКТ: ДВА РАЗНЫХ SLIP", "CONFLICT: TWO DIFFERENT SLIPS")
                } else {
                    lang.t("БЕЗ КОНФЛИКТА", "NO CONFLICT")
                })
                .strong()
                .small()
                .color(if data.conflict() {
                    design::TITLE
                } else {
                    design::MINT
                }),
            );
            ui.weak(match lang {
                Language::Ru => format!(
                    "CFR {} кадр/с · номера кадров с нуля, OUT не включён",
                    data.fps()
                ),
                Language::En => format!("CFR {} fps · zero-based frames, OUT excluded", data.fps()),
            });
        });
        for (title, rev, span) in [
            (
                lang.t("Родитель", "Parent"),
                prep.base(),
                data.parent_span(),
            ),
            (
                lang.t("Текущий", "Current"),
                prep.current(),
                data.current_span(),
            ),
            (
                lang.t("Входящий", "Incoming"),
                prep.incoming(),
                data.incoming_span(),
            ),
        ] {
            ui.horizontal_wrapped(|ui| {
                ui.label(Rich::new(format!("{title}: {}", revision_title(rev))).strong())
                    .on_hover_text(&rev.name);
                let (program, source) = native_span_labels(span);
                ui.label(Rich::new(program).monospace().color(design::MUTED));
                ui.label(Rich::new(source).monospace().color(design::MINT));
            });
        }
        ui.weak(lang.t(
            "Проверен текущий файл на диске. Это не подтверждает прежнее содержимое исходника.",
            "The current file was verified on disk; this does not prove its historical contents.",
        ));
        ui.add_space(4.0);
        ui.add_enabled_ui(!busy && !state.confirm, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(
                    &mut state.native_choice,
                    Some(NativeSlipChoice::KeepCurrent),
                    lang.t("Оставить текущий", "Keep current"),
                );
                ui.selectable_value(
                    &mut state.native_choice,
                    Some(NativeSlipChoice::TakeIncoming),
                    lang.t("Взять входящий", "Take incoming"),
                );
            });
        });
    } else if !busy && state.notice.is_none() {
        ui.weak(lang.t(
            "Выберите два снимка одного родителя. Монтаж должен точно совпадать с текущим снимком.",
            "Select two saved children of one parent. Your live edit must exactly match Saved Current.",
        ));
    }
    if let Some((notice, error)) = &state.notice {
        ui.label(
            Rich::new(notice)
                .small()
                .color(if *error { C::LIGHT_RED } else { design::MINT }),
        );
    }
    if state.confirm {
        ui.label(Rich::new(match state.native_choice {
            Some(NativeSlipChoice::KeepCurrent) => lang.t("Оставить текущий Slip: монтаж, Undo и снимки не изменятся.", "Keep the current Slip: the edit, Undo and snapshots will not change."),
            Some(NativeSlipChoice::TakeIncoming) => lang.t("Если участок изменится, будет создан один резервный снимок и один шаг Undo. Файл проекта не перезаписывается.", "If the range changes, this creates one safety snapshot and one Undo step. The project file is not overwritten."),
            None => lang.t("Выберите решение.", "Select a decision."),
        }).color(design::TITLE));
    }
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if state.confirm {
            if ui
                .add_enabled(
                    !busy && state.can_commit(),
                    mint_button(lang.t("Подтвердить решение", "Confirm decision").into()),
                )
                .clicked()
            {
                action = Some(Action::Commit);
            }
            if ui
                .add_enabled(!busy, egui::Button::new(lang.t("Назад", "Back")))
                .clicked()
            {
                action = Some(Action::CancelConfirm);
            }
        } else {
            if ui
                .add_enabled(
                    !busy && state.can_commit(),
                    mint_button(lang.t("Продолжить", "Continue").into()),
                )
                .clicked()
            {
                action = Some(Action::Confirm);
            }
        }
        if state.native_review.is_some()
            && ui
                .add_enabled(!busy, egui::Button::new(lang.t("Отклонить", "Reject")))
                .clicked()
        {
            action = Some(Action::Reject);
        }
        let cancel = state.job.as_ref().and_then(|job| job.cancel.as_ref());
        if cancel.is_some_and(|flag| !flag.load(Ordering::Relaxed))
            && ui
                .button(lang.t("Отменить проверку", "Cancel verification"))
                .clicked()
        {
            action = Some(Action::CancelProof);
        }
        if ui
            .add_enabled(
                !busy || cancel.is_some(),
                egui::Button::new(lang.t("Закрыть", "Close")),
            )
            .clicked()
        {
            action = Some(Action::Close);
        }
    });
    action
}

fn weight_mode_label(mode: WeightCombineOp, lang: Language) -> &'static str {
    match mode {
        WeightCombineOp::Min => lang.t("Пересечение (Min)", "Intersection (Min)"),
        WeightCombineOp::Max => lang.t("Объединение (Max)", "Union (Max)"),
    }
}

fn weight_review_summary(review: &WeightModeReview, lang: Language) -> &'static str {
    let [base, current, incoming] = review.modes();
    if current == incoming {
        lang.t(
            "Режимы совпадают. Перенос не нужен.",
            "The modes match. No merge needed.",
        )
    } else if base == incoming {
        lang.t(
            "Входящий не меняет режим родителя. Текущий режим не откатывается.",
            "Incoming has no change from the parent. The current mode will not be reverted.",
        )
    } else if review.can_take() {
        lang.t(
            "Входящий меняет только Min/Max. Текущий режим совпадает с родителем.",
            "Incoming changes only Min/Max. Current matches the parent.",
        )
    } else {
        lang.t("Перенос недоступен.", "Taking incoming is unavailable.")
    }
}

fn show_weight_mode(
    ui: &mut egui::Ui,
    state: &mut BranchMergeUi,
    target: &Result<u64, String>,
) -> Option<Action> {
    let lang = state.lang;
    let busy = state.job.is_some();
    let mut action = None;
    ui.label(Rich::new(lang.t(
        "Сравнение двух дочерних снимков одного родителя. Меняется только режим Min/Max одного стыка; перекрытие и звук сохраняются.",
        "Compare two children of one parent. Only Min/Max of one seam may change; overlap and audio are unchanged.",
    )).color(design::MUTED));
    match target {
        Ok(left) => {
            ui.label(
                Rich::new(format!(
                    "{} #{left}",
                    lang.t("Стык после левого V1", "Seam after left V1")
                ))
                .strong()
                .color(design::MINT),
            );
        }
        Err(reason) => {
            ui.label(
                Rich::new(lang.t(
                    "Закройте сравнение и выберите левый V1 стыка «Две маски».",
                    "Close comparison and select the left V1 clip of a Two masks seam.",
                ))
                .small()
                .color(design::TITLE),
            )
            .on_hover_text(reason);
        }
    }
    ui.add_space(4.0);
    let mut changed = false;
    ui.add_enabled_ui(!busy && !state.confirm, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(lang.t("Текущий сохранённый", "Saved Current"));
            changed |= child_choice(
                ui,
                "weight-current",
                &state.revisions,
                &mut state.weight_current,
                state.weight_incoming,
                lang,
            );
            ui.label(lang.t("Входящий", "Incoming"));
            changed |= child_choice(
                ui,
                "weight-incoming",
                &state.revisions,
                &mut state.weight_incoming,
                state.weight_current,
                lang,
            );
            if ui
                .add_enabled(
                    state.weight_pair(target.as_ref().ok().copied()).is_some(),
                    egui::Button::new(lang.t("Проверить две маски", "Verify two masks")),
                )
                .on_disabled_hover_text(lang.t(
                    "Нужен левый V1 и два разных дочерних снимка.",
                    "Select an eligible left V1 clip and two distinct saved children.",
                ))
                .clicked()
            {
                action = Some(Action::Prepare);
            }
        });
    });
    if changed {
        state.clear_review();
    }
    ui.separator();
    if let Some(job) = &state.job {
        ui.horizontal_wrapped(|ui| {
            ui.spinner();
            ui.label(match job.stage {
                Stage::WeightRead
                    if job
                        .cancel
                        .as_ref()
                        .is_some_and(|flag| flag.load(Ordering::Relaxed)) =>
                {
                    lang.t("Останавливаем проверку…", "Stopping verification…")
                }
                Stage::WeightRead => lang.t(
                    "Сверяем родителя, снимки и SHA-256 текущих исходников…",
                    "Checking parent, snapshots and SHA-256 of the current originals…",
                ),
                Stage::WeightCommit => lang.t(
                    "Повторно сверяем решение, ревизии и исходники…",
                    "Rechecking the choice, revisions, and originals…",
                ),
                _ => unreachable!("Other review has a separate view"),
            });
        });
    }
    if let Some(review) = &state.weight_review {
        let prep = &review.checked.prepared;
        let data = prep.review();
        ui.horizontal_wrapped(|ui| {
            let left = data.left_id();
            let right = data.right_id();
            let node = data.node_id().0;
            let overlap = data.duration_ms();
            let fps = data.fps();
            ui.label(
                Rich::new(format!(
                    "V1 #{left} / #{right} · {} #{node}",
                    lang.t("узел", "node"),
                ))
                .strong()
                .color(design::MINT),
            );
            ui.monospace(match lang {
                Language::Ru => format!("Перекрытие: {overlap} мс · {fps} кадр/с"),
                Language::En => format!("Overlap: {overlap} ms · {fps} fps"),
            });
        });
        let [base, current, incoming] = data.modes();
        for (title, rev, mode) in [
            (lang.t("Родитель", "Parent"), prep.base(), base),
            (lang.t("Текущий", "Current"), prep.current(), current),
            (lang.t("Входящий", "Incoming"), prep.incoming(), incoming),
        ] {
            ui.horizontal_wrapped(|ui| {
                ui.label(Rich::new(format!("{title}: {}", revision_title(rev))).strong())
                    .on_hover_text(&rev.name);
                ui.label(weight_mode_label(mode, lang));
            });
        }
        ui.label(Rich::new(weight_review_summary(data, lang)).color(design::MINT));
        let paths = data.source_paths();
        let note = lang.t(
            "SHA-256 проверен у текущих исходников стыка, не у исторических копий. Здесь сравнение параметра; кадр смотрите в Program после применения.",
            "SHA-256 was verified for the current seam originals, not for historical copies. This compares the parameter; check the frame in Program after applying.",
        );
        ui.weak(note).on_hover_text(format!(
            "A: {}\nB: {}",
            paths[0].display(),
            paths[1].display()
        ));
        ui.add_space(4.0);
        ui.add_enabled_ui(!busy && !state.confirm, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(
                    &mut state.weight_choice,
                    Some(WeightModeChoice::KeepCurrent),
                    lang.t("Оставить текущий", "Keep current"),
                );
                ui.add_enabled_ui(data.can_take(), |ui| {
                    ui.selectable_value(
                        &mut state.weight_choice,
                        Some(WeightModeChoice::TakeIncoming),
                        lang.t("Взять входящий", "Take incoming"),
                    )
                    .on_disabled_hover_text(lang.t(
                        "Нет нового входящего изменения.",
                        "There is no new incoming change.",
                    ));
                });
            });
        });
    } else if !busy && state.notice.is_none() {
        ui.weak(lang.t(
            "Монтаж должен точно совпадать с текущим снимком. Общий родитель определяется по сохранённым снимкам.",
            "The live edit must exactly match Saved Current. The saved children establish the common parent.",
        ));
    }
    if let Some((notice, error)) = &state.notice {
        ui.label(
            Rich::new(notice)
                .small()
                .color(if *error { C::LIGHT_RED } else { design::MINT }),
        );
    }
    if state.confirm {
        ui.label(Rich::new(match state.weight_choice {
            Some(WeightModeChoice::KeepCurrent) => lang.t(
                "Оставить текущий режим: без записи, без шага Undo.",
                "Keep the current mode: no write and no Undo step.",
            ),
            Some(WeightModeChoice::TakeIncoming) => lang.t(
                "Будет создан один резервный снимок и один шаг Undo. Файл проекта не перезаписывается.",
                "This creates one safety snapshot and one Undo step. The project file is not overwritten.",
            ),
            None => lang.t("Выберите решение.", "Select a decision."),
        }).color(design::TITLE));
    }
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if state.confirm {
            if ui
                .add_enabled(
                    !busy && state.can_commit(),
                    mint_button(lang.t("Подтвердить решение", "Confirm decision").into()),
                )
                .clicked()
            {
                action = Some(Action::Commit);
            }
            if ui
                .add_enabled(!busy, egui::Button::new(lang.t("Назад", "Back")))
                .clicked()
            {
                action = Some(Action::CancelConfirm);
            }
        } else if ui
            .add_enabled(
                !busy && state.can_commit(),
                mint_button(lang.t("Продолжить", "Continue").into()),
            )
            .clicked()
        {
            action = Some(Action::Confirm);
        }
        if state.weight_review.is_some()
            && ui
                .add_enabled(!busy, egui::Button::new(lang.t("Отклонить", "Reject")))
                .clicked()
        {
            action = Some(Action::Reject);
        }
        let cancel = state.job.as_ref().and_then(|job| job.cancel.as_ref());
        if cancel.is_some_and(|flag| !flag.load(Ordering::Relaxed))
            && ui
                .button(lang.t("Отменить проверку", "Cancel verification"))
                .clicked()
        {
            action = Some(Action::CancelProof);
        }
        if ui
            .add_enabled(
                !busy || cancel.is_some(),
                egui::Button::new(lang.t("Закрыть", "Close")),
            )
            .clicked()
        {
            action = Some(Action::Close);
        }
    });
    action
}

fn echo_review_summary(review: &EchoEndReview, lang: Language) -> &'static str {
    let [base, current, incoming] = review.values();
    if current == incoming {
        lang.t(
            "Конечные ключи совпадают. Перенос не нужен.",
            "The end keys match. No merge is needed.",
        )
    } else if incoming == base {
        lang.t(
            "Входящий ключ не изменился. Текущий ключ не откатывается.",
            "Incoming did not change the key. Current will not be reverted.",
        )
    } else if review.can_take() {
        lang.t(
            "Входящий меняет только конечную примесь. Текущий совпадает с родителем.",
            "Incoming changes only the final mix. Current matches the parent.",
        )
    } else {
        lang.t(
            "КОНФЛИКТ: оба конца эха изменены. Взять входящий нельзя.",
            "CONFLICT: both Echo endpoints changed. Take incoming is disabled.",
        )
    }
}

fn show_echo_end(
    ui: &mut egui::Ui,
    state: &mut BranchMergeUi,
    target: &Result<u64, String>,
) -> Option<Action> {
    let lang = state.lang;
    let busy = state.job.is_some();
    let mut action = None;
    ui.weak(lang.t(
        "Два сохранённых снимка одного родителя. Можно перенести только конечную примесь существующего линейного эха. Звук и остальные параметры не меняются.",
        "Two saved children of one parent. Merge only the final mix of an existing linear Echo; audio and other parameters are unchanged.",
    ));
    match target {
        Ok(id) => {
            ui.label(Rich::new(format!("V1 #{id}")).strong().color(design::MINT));
        }
        Err(reason) => {
            ui.label(lang.t(
                "Закройте сравнение и выберите обычный клип V1 с линейным эхом.",
                "Close comparison and select an ordinary V1 clip with linear Echo.",
            ))
            .on_hover_text(reason);
        }
    }
    let mut pair_changed = false;
    ui.add_enabled_ui(!busy && !state.confirm, |ui| {
        egui::CollapsingHeader::new(lang.t(
            "Сохранить дочернюю ревизию эха",
            "Save an Echo child revision",
        ))
        .id_salt("branch18.echo-child")
        .show(ui, |ui| {
            ui.weak(lang.t(
                "Сначала создайте обычную родительскую ревизию в Ветках.",
                "Create an ordinary parent revision in Branches first.",
            ));
            ui.horizontal_wrapped(|ui| {
                ui.label(lang.t("Родитель", "Parent"));
                let parents: Vec<_> = state
                    .revisions
                    .iter()
                    .filter(|r| r.parent.is_none())
                    .cloned()
                    .collect();
                revision_choice(
                    ui,
                    "echo-parent",
                    &parents,
                    &mut state.echo_parent,
                    None,
                    lang,
                    false,
                );
                ui.add(
                    egui::TextEdit::singleline(&mut state.echo_name)
                        .hint_text(lang.t("Название снимка", "Revision name"))
                        .desired_width(160.0)
                        .char_limit(MAX_NAME_CHARS),
                );
                if ui
                    .add_enabled(
                        target.is_ok()
                            && !state.echo_name.trim().is_empty()
                            && parents.iter().any(|r| Some(r.id) == state.echo_parent),
                        egui::Button::new(
                            lang.t("Сохранить дочерний конец эха", "Save Echo endpoint child"),
                        ),
                    )
                    .clicked()
                {
                    action = Some(Action::SaveEchoChild);
                }
            });
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(lang.t("Текущий сохранённый", "Saved Current"));
            pair_changed |= child_choice(
                ui,
                "echo-current",
                &state.revisions,
                &mut state.echo_current,
                state.echo_incoming,
                lang,
            );
            ui.label(lang.t("Входящий", "Incoming"));
            pair_changed |= child_choice(
                ui,
                "echo-incoming",
                &state.revisions,
                &mut state.echo_incoming,
                state.echo_current,
                lang,
            );
            if ui
                .add_enabled(
                    state.echo_pair(target.as_ref().ok().copied()).is_some(),
                    egui::Button::new(lang.t("Проверить конец эха", "Verify Echo endpoint")),
                )
                .clicked()
            {
                action = Some(Action::Prepare);
            }
        });
    });
    if pair_changed {
        state.clear_review();
    }
    ui.separator();
    if let Some(job) = &state.job {
        ui.horizontal_wrapped(|ui| {
            ui.spinner();
            ui.label(match job.stage {
                Stage::EchoRead
                    if job
                        .cancel
                        .as_ref()
                        .is_some_and(|flag| flag.load(Ordering::Relaxed)) =>
                {
                    lang.t("Останавливаем проверку…", "Stopping verification…")
                }
                Stage::EchoRead => lang.t(
                    "Проверяем родителя, оба снимка и оригинал…",
                    "Verifying the parent, both snapshots and the original…",
                ),
                Stage::EchoCommit => lang.t(
                    "Повторно сверяем решение, снимки и оригинал…",
                    "Rechecking the decision, snapshots and original…",
                ),
                Stage::EchoSave => {
                    lang.t("Сохраняем дочерний снимок…", "Saving the child snapshot…")
                }
                _ => unreachable!("Other review has a separate view"),
            });
        });
    }
    if let Some(review) = &state.echo_review {
        let prep = &review.checked.prepared;
        let data = prep.review();
        ui.label(
            Rich::new(format!(
                "V1 #{} · {} #{} · {} fps",
                data.clip_id(),
                lang.t("мазок", "stroke"),
                data.stroke_id(),
                data.fps()
            ))
            .strong()
            .color(design::MINT),
        );
        let [base, current, incoming] = data.values();
        for (title, rev, value) in [
            (lang.t("Родитель", "Parent"), prep.base(), base),
            (lang.t("Текущий", "Current"), prep.current(), current),
            (lang.t("Входящий", "Incoming"), prep.incoming(), incoming),
        ] {
            ui.horizontal_wrapped(|ui| {
                ui.label(Rich::new(format!("{title}: {}", revision_title(rev))).strong())
                    .on_hover_text(&rev.name);
                ui.monospace(format!("{} {value}‰", lang.t("конец", "end")));
            });
        }
        ui.label(Rich::new(echo_review_summary(data, lang)).color(design::MINT));
        ui.weak(lang.t("Проверен текущий оригинал, не историческая копия. Результат виден в Program после переноса.", "The current original was verified, not a historical copy. See the result in Program after merging."))
            .on_hover_text(data.source_path().display().to_string());
        ui.add_enabled_ui(!busy && !state.confirm, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(
                    &mut state.echo_choice,
                    Some(EchoEndChoice::KeepCurrent),
                    lang.t("Оставить текущий", "Keep current"),
                );
                ui.add_enabled_ui(data.can_take(), |ui| {
                    ui.selectable_value(
                        &mut state.echo_choice,
                        Some(EchoEndChoice::TakeIncoming),
                        lang.t("Взять входящий", "Take incoming"),
                    );
                });
            });
        });
    } else if !busy && state.notice.is_none() {
        ui.weak(lang.t(
            "Монтаж должен точно совпадать с текущим снимком.",
            "The live edit must exactly match Saved Current.",
        ));
    }
    if let Some((notice, error)) = &state.notice {
        ui.label(
            Rich::new(notice)
                .small()
                .color(if *error { C::LIGHT_RED } else { design::MINT }),
        );
    }
    if state.confirm {
        ui.label(match state.echo_choice {
            Some(EchoEndChoice::KeepCurrent) => lang.t(
                "Оставить текущий ключ: без записи и шага Undo.",
                "Keep current: no write and no Undo step.",
            ),
            Some(EchoEndChoice::TakeIncoming) => lang.t(
                "Один резервный снимок и один шаг Undo. Файл проекта не перезаписывается.",
                "One safety snapshot and one Undo step. The project file is not overwritten.",
            ),
            None => lang.t("Выберите решение.", "Select a decision."),
        });
    }
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if state.confirm {
            if ui
                .add_enabled(
                    !busy && state.can_commit(),
                    mint_button(lang.t("Подтвердить решение", "Confirm decision").into()),
                )
                .clicked()
            {
                action = Some(Action::Commit);
            }
            if ui
                .add_enabled(!busy, egui::Button::new(lang.t("Назад", "Back")))
                .clicked()
            {
                action = Some(Action::CancelConfirm);
            }
        } else if ui
            .add_enabled(
                !busy && state.can_commit(),
                mint_button(lang.t("Продолжить", "Continue").into()),
            )
            .clicked()
        {
            action = Some(Action::Confirm);
        }
        if state.echo_review.is_some()
            && ui
                .add_enabled(!busy, egui::Button::new(lang.t("Отклонить", "Reject")))
                .clicked()
        {
            action = Some(Action::Reject);
        }
        let cancel = state.job.as_ref().and_then(|job| job.cancel.as_ref());
        if cancel.is_some_and(|flag| !flag.load(Ordering::Relaxed))
            && ui
                .button(lang.t("Отменить проверку", "Cancel verification"))
                .clicked()
        {
            action = Some(Action::CancelProof);
        }
        if ui
            .add_enabled(
                !busy || cancel.is_some(),
                egui::Button::new(lang.t("Закрыть", "Close")),
            )
            .clicked()
        {
            action = Some(Action::Close);
        }
    });
    action
}

fn impact_x_summary(
    [base, current, incoming]: [i16; 3],
    can_take: bool,
    same_schedule: bool,
    lang: Language,
) -> &'static str {
    if current == incoming {
        lang.t(
            "Смещения X совпадают. Перенос не нужен.",
            "Impact X values match. No merge is needed.",
        )
    } else if incoming == base {
        lang.t(
            "Входящее смещение не изменилось. Текущее значение не откатывается.",
            "Incoming did not change X. Current will not be reverted.",
        )
    } else if current != base {
        lang.t(
            "КОНФЛИКТ: оба значения изменены. Взять входящий нельзя.",
            "CONFLICT: both values changed. Take incoming is disabled.",
        )
    } else if same_schedule {
        lang.t("На этом холсте оба значения дают один и тот же чётный сдвиг на всех кадрах. Взять входящий нельзя.", "Both values give the same even-pixel shift on every frame of this canvas. Take incoming is disabled.")
    } else if can_take {
        lang.t(
            "Входящий меняет только смещение X. Текущий совпадает с родителем.",
            "Incoming changes only Impact X. Current matches the parent.",
        )
    } else {
        lang.t(
            "Нет подтверждённого физического кадра A/B. Взять входящий нельзя.",
            "No verified physical A/B frame. Take incoming is disabled.",
        )
    }
}

fn show_branches_x_ab(ui: &mut egui::Ui, pictures: &XPictures, lang: Language) {
    ui.label(
        Rich::new(format!(
            "{} #{} · {} fps · {}",
            lang.t("Program A/B, один кадр", "Program A/B, same frame"),
            pictures.ordinal,
            pictures.fps,
            lang.t("от нуля", "zero-based")
        ))
        .monospace()
        .strong(),
    );
    let tile_w = ((ui.available_width() - ui.spacing().item_spacing.x) * 0.5).max(64.0);
    let tile_h = (ui.ctx().screen_rect().height() * 0.20).clamp(60.0, 172.0);
    ui.horizontal_top(|ui| {
        for (label, texture) in [
            (lang.t("Текущий", "Current"), &pictures.current),
            (lang.t("Входящий", "Incoming"), &pictures.incoming),
        ] {
            ui.vertical(|ui| {
                ui.label(label);
                let size = texture.size_vec2();
                let scale = (tile_w / size.x).min(tile_h / size.y).min(1.0);
                ui.add(egui::Image::new((texture.id(), size * scale)));
            });
        }
    });
    if pictures.same_pixels {
        ui.weak(lang.t(
            "На этом материале пиксели двух кадров совпали.",
            "The two pictures have identical pixels on this material.",
        ));
    }
    ui.weak(lang.t(
        "Сравнение одного кадра без звука.",
        "Single-frame comparison, no audio.",
    ));
}

fn impact_x_render_gate<'a>(
    gate: &'a Mutex<()>,
    cancel: &AtomicBool,
) -> Result<std::sync::MutexGuard<'a, ()>> {
    loop {
        anyhow::ensure!(!cancel.load(Ordering::Acquire), "Impact X A/B cancelled");
        match gate.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(12)),
            Err(std::sync::TryLockError::Poisoned(_)) => bail!("Impact X renderer unavailable"),
        }
    }
}

fn show_impact_x_merge(
    ui: &mut egui::Ui,
    state: &mut BranchMergeUi,
    target: &Result<u64, String>,
) -> Option<Action> {
    let lang = state.lang;
    let busy = state.job.is_some();
    let mut action = None;
    ui.weak(lang.t(
        "Два сохранённых дочерних снимка одного родителя. Переносится только знаковое смещение Impact X того же маркера. Снятие X и смена маркера здесь недоступны.",
        "Two saved children of one parent. Merge only the signed Impact X value of the same marker. Clearing X and rebinding are not supported here.",
    ));
    match target {
        Ok(id) => {
            ui.label(Rich::new(format!("V1 #{id}")).strong().color(design::MINT));
        }
        Err(reason) => {
            ui.label(lang.t(
                "Закройте сравнение и выберите обычный клип V1 с установленным Impact X.",
                "Close comparison and select an ordinary V1 clip with Impact X already assigned.",
            ))
            .on_hover_text(reason);
        }
    }
    let mut pair_changed = false;
    ui.add_enabled_ui(!busy && !state.confirm, |ui| {
        egui::CollapsingHeader::new(lang.t(
            "Сохранить дочернюю ревизию Impact X",
            "Save an Impact X child revision",
        ))
        .id_salt("branch18.impact-x-child")
        .show(ui, |ui| {
            ui.weak(lang.t(
                "Сначала создайте обычную родительскую ревизию в Ветках.",
                "Create an ordinary parent revision in Branches first.",
            ));
            ui.horizontal_wrapped(|ui| {
                ui.label(lang.t("Родитель", "Parent"));
                let parents: Vec<_> = state
                    .revisions
                    .iter()
                    .filter(|r| r.parent.is_none())
                    .cloned()
                    .collect();
                revision_choice(
                    ui,
                    "impact-x-parent",
                    &parents,
                    &mut state.x_parent,
                    None,
                    lang,
                    false,
                );
                ui.add(
                    egui::TextEdit::singleline(&mut state.x_name)
                        .hint_text(lang.t("Название снимка", "Revision name"))
                        .desired_width(160.0)
                        .char_limit(MAX_NAME_CHARS),
                );
                if ui
                    .add_enabled(
                        target.is_ok()
                            && !state.x_name.trim().is_empty()
                            && parents.iter().any(|r| Some(r.id) == state.x_parent),
                        egui::Button::new(
                            lang.t("Сохранить дочерний Impact X", "Save Impact X child"),
                        ),
                    )
                    .clicked()
                {
                    action = Some(Action::SaveXChild);
                }
            });
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(lang.t("Текущий сохранённый", "Saved Current"));
            pair_changed |= child_choice(
                ui,
                "impact-x-current",
                &state.revisions,
                &mut state.x_current,
                state.x_incoming,
                lang,
            );
            ui.label(lang.t("Входящий", "Incoming"));
            pair_changed |= child_choice(
                ui,
                "impact-x-incoming",
                &state.revisions,
                &mut state.x_incoming,
                state.x_current,
                lang,
            );
            if ui
                .add_enabled(
                    state.x_pair(target.as_ref().ok().copied()).is_some(),
                    egui::Button::new(lang.t("Проверить Impact X", "Verify Impact X")),
                )
                .clicked()
            {
                action = Some(Action::Prepare);
            }
        });
    });
    if pair_changed {
        state.clear_review();
    }
    ui.separator();
    if let Some(job) = &state.job {
        ui.horizontal_wrapped(|ui| {
            ui.spinner();
            ui.label(match job.stage {
                Stage::XRead
                    if job
                        .cancel
                        .as_ref()
                        .is_some_and(|flag| flag.load(Ordering::Relaxed)) =>
                {
                    lang.t("Останавливаем проверку…", "Stopping verification…")
                }
                Stage::XRead => lang.t(
                    "Проверяем родителя, оба снимка, текущие оригиналы и кадр A/B…",
                    "Verifying the parent, both snapshots, the current originals and the A/B frame…",
                ),
                Stage::XCommit => lang.t(
                    "Повторно сверяем решение, снимки и оригиналы…",
                    "Rechecking the decision, snapshots and originals…",
                ),
                Stage::XSave => {
                    lang.t("Сохраняем дочерний снимок…", "Saving the child snapshot…")
                }
                _ => unreachable!("Other review has a separate view"),
            });
        });
    }
    if let Some(review) = &state.x_review {
        let prep = &review.checked.prepared;
        let data = prep.review();
        ui.label(
            Rich::new(format!(
                "V1 #{} · {} #{} · {} fps",
                data.clip_id(),
                lang.t("маркер", "marker"),
                data.pulse_id(),
                data.fps()
            ))
            .strong()
            .color(design::MINT),
        );
        let [base, current, incoming] = data.values();
        for (title, rev, value) in [
            (lang.t("Родитель", "Parent"), prep.base(), base),
            (lang.t("Текущий", "Current"), prep.current(), current),
            (lang.t("Входящий", "Incoming"), prep.incoming(), incoming),
        ] {
            ui.horizontal_wrapped(|ui| {
                ui.label(Rich::new(format!("{title}: {}", revision_title(rev))).strong())
                    .on_hover_text(&rev.name);
                ui.monospace(format!("{value:+} {}", lang.t("‰ ширины", "‰ of width")));
            });
        }
        ui.label(
            Rich::new(impact_x_summary(
                data.values(),
                review.can_take(),
                review.checked.witness.same_quantized_schedule(),
                lang,
            ))
            .color(design::MINT),
        );
        if let Some(pictures) = &review.pictures {
            show_branches_x_ab(ui, pictures, lang);
        }
        ui.weak(lang.t("Проверены текущие оригиналы, не исторические копии. Звук и остальные параметры не переносятся.", "The current originals were verified, not historical copies. Audio and other parameters are not merged."))
            .on_hover_text(data.source_path().display().to_string());
        ui.add_enabled_ui(!busy && !state.confirm, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(
                    &mut state.x_choice,
                    Some(ImpactXChoice::KeepCurrent),
                    lang.t("Оставить текущий", "Keep current"),
                );
                ui.add_enabled_ui(review.can_take(), |ui| {
                    ui.selectable_value(
                        &mut state.x_choice,
                        Some(ImpactXChoice::TakeIncoming),
                        lang.t("Взять входящий", "Take incoming"),
                    );
                });
            });
        });
    } else if !busy && state.notice.is_none() {
        ui.weak(lang.t(
            "Монтаж должен точно совпадать с текущим снимком.",
            "The live edit must exactly match Saved Current.",
        ));
    }
    if let Some((notice, error)) = &state.notice {
        ui.label(
            Rich::new(notice)
                .small()
                .color(if *error { C::LIGHT_RED } else { design::MINT }),
        );
    }
    if state.confirm {
        ui.label(match state.x_choice {
            Some(ImpactXChoice::KeepCurrent) => lang.t(
                "Оставить текущее смещение: без записи и шага Undo.",
                "Keep current: no write and no Undo step.",
            ),
            Some(ImpactXChoice::TakeIncoming) => lang.t(
                "Один резервный снимок и один шаг Undo. Файл проекта не перезаписывается.",
                "One safety snapshot and one Undo step. The project file is not overwritten.",
            ),
            None => lang.t("Выберите решение.", "Select a decision."),
        });
    }
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if state.confirm {
            if ui
                .add_enabled(
                    !busy && state.can_commit(),
                    mint_button(lang.t("Подтвердить решение", "Confirm decision").into()),
                )
                .clicked()
            {
                action = Some(Action::Commit);
            }
            if ui
                .add_enabled(!busy, egui::Button::new(lang.t("Назад", "Back")))
                .clicked()
            {
                action = Some(Action::CancelConfirm);
            }
        } else if ui
            .add_enabled(
                !busy && state.can_commit(),
                mint_button(lang.t("Продолжить", "Continue").into()),
            )
            .clicked()
        {
            action = Some(Action::Confirm);
        }
        if state.x_review.is_some()
            && ui
                .add_enabled(!busy, egui::Button::new(lang.t("Отклонить", "Reject")))
                .clicked()
        {
            action = Some(Action::Reject);
        }
        let cancel = state.job.as_ref().and_then(|job| job.cancel.as_ref());
        if cancel.is_some_and(|flag| !flag.load(Ordering::Relaxed))
            && ui
                .button(lang.t("Отменить проверку", "Cancel verification"))
                .clicked()
        {
            action = Some(Action::CancelProof);
        }
        if ui
            .add_enabled(
                !busy || cancel.is_some(),
                egui::Button::new(lang.t("Закрыть", "Close")),
            )
            .clicked()
        {
            action = Some(Action::Close);
        }
    });
    action
}

fn native_span_labels(span: NativeSpan) -> (String, String) {
    (
        format!("Program [{}, {})", span.start, span.end),
        format!("Source [{}, {})", span.source_in, span.source_out),
    )
}

fn mint_button(text: String) -> egui::Button<'static> {
    egui::Button::new(Rich::new(text).strong().color(design::MINT))
        .fill(design::MINT_DARK)
        .stroke(Stroke::new(1.0_f32, design::MINT.gamma_multiply(0.65)))
}

fn revision_title(revision: &Revision) -> String {
    let mut name = revision.name.chars().take(38).collect::<String>();
    if revision.name.chars().count() > 38 {
        name.push_str("...");
    }
    format!("#{:02} {}", revision.id.get(), name)
}

fn revision_choice(
    ui: &mut egui::Ui,
    key: &str,
    revisions: &[Revision],
    value: &mut Option<RevisionId>,
    excluding: Option<RevisionId>,
    lang: Language,
    optional: bool,
) -> bool {
    let before = *value;
    let selected = revisions.iter().find(|r| Some(r.id) == *value).map_or_else(
        || {
            if optional {
                lang.t("Только сравнение", "Compare only")
            } else {
                lang.t("Выберите ревизию", "Choose revision")
            }
            .to_owned()
        },
        revision_title,
    );
    egui::ComboBox::from_id_salt(("branch18.revision", key))
        .width(220.0)
        .selected_text(selected)
        .show_ui(ui, |ui| {
            if optional {
                ui.selectable_value(value, None, lang.t("Только сравнение", "Compare only"));
            }
            for revision in revisions.iter().filter(|r| Some(r.id) != excluding) {
                ui.selectable_value(value, Some(revision.id), revision_title(revision))
                    .on_hover_text(&revision.name);
            }
        });
    before != *value
}

fn child_choice(
    ui: &mut egui::Ui,
    key: &str,
    revisions: &[Revision],
    value: &mut Option<RevisionId>,
    excluding: Option<RevisionId>,
    lang: Language,
) -> bool {
    let before = *value;
    let child_title = |revision: &Revision, parent: RevisionId| {
        format!(
            "{} · {} #{:02}",
            revision_title(revision),
            lang.t("род.", "parent"),
            parent.get()
        )
    };
    let selected = revisions
        .iter()
        .find_map(|revision| {
            if Some(revision.id) == *value {
                revision.parent.map(|parent| child_title(revision, parent))
            } else {
                None
            }
        })
        .unwrap_or_else(|| lang.t("Выберите снимок", "Choose snapshot").to_owned());
    egui::ComboBox::from_id_salt(("branch40.child", key))
        .width(208.0)
        .selected_text(selected)
        .show_ui(ui, |ui| {
            let mut count = 0;
            for revision in revisions
                .iter()
                .filter(|revision| Some(revision.id) != excluding)
            {
                if let Some(parent) = revision.parent {
                    count += 1;
                    ui.selectable_value(value, Some(revision.id), child_title(revision, parent))
                        .on_hover_text(&revision.name);
                }
            }
            if count == 0 {
                ui.weak(lang.t(
                    "Нет подходящих дочерних снимков",
                    "No eligible child snapshots",
                ));
            }
        });
    before != *value
}

fn status_label(status: MergeStatus, lang: Language) -> (&'static str, C) {
    match status {
        MergeStatus::Incoming => (lang.t("ИЗ ИСТОЧНИКА", "INCOMING"), design::MINT),
        MergeStatus::Current => (lang.t("В ТЕКУЩЕМ", "CURRENT"), design::VIDEO),
        MergeStatus::Conflict => (lang.t("КОНФЛИКТ", "CONFLICT"), design::TITLE),
        MergeStatus::Unbased => (lang.t("БЕЗ БАЗЫ", "NO BASE"), design::MUTED),
        MergeStatus::Unsupported => (lang.t("ТОЛЬКО ПРОСМОТР", "READ ONLY"), design::MUTED),
    }
}

fn merge_row(
    ui: &mut egui::Ui,
    row: &MergeRow,
    index: usize,
    based: bool,
    enabled: bool,
    selected: &mut BTreeSet<usize>,
    mut decisions: Option<&mut BTreeMap<usize, MergeChoice>>,
    lang: Language,
) {
    let sibling = decisions.is_some();
    let eligible = !sibling && row_enabled(based, row);
    let mut checked = selected.contains(&index);
    let (label, color) = status_label(row.status, lang);
    let status_note = match row.status {
        MergeStatus::Current => lang.t(
            "Текущее изменение остаётся на месте.",
            "The current change stays in place.",
        ),
        MergeStatus::Conflict => lang.t(
            "В обеих версиях группа изменена по-разному. Автоматический выбор запрещён.",
            "Both edits changed the group differently. No automatic choice is made.",
        ),
        MergeStatus::Unbased => lang.t(
            "Укажите фактическую базу, чтобы определить переносимые изменения.",
            "Select the actual base to determine which changes are mergeable.",
        ),
        MergeStatus::Unsupported => lang.t(
            "Этот тип различия пока не переносится.",
            "This type of change cannot be merged.",
        ),
        MergeStatus::Incoming => lang.t(
            "Группа отличается от базы только в источнике.",
            "Only the source has changed this group.",
        ),
    };
    egui::Frame::new()
        .fill(design::SURFACE)
        .corner_radius(4_u8)
        .inner_margin(egui::Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                if eligible {
                    if ui
                        .add_enabled(enabled, egui::Checkbox::new(&mut checked, &row.label))
                        .changed()
                    {
                        if checked {
                            selected.insert(index);
                        } else {
                            selected.remove(&index);
                        }
                    }
                } else {
                    ui.label(Rich::new(&row.label).strong());
                }
                ui.label(Rich::new(label).small().monospace().color(color))
                    .on_hover_text(status_note);
            });
            if let Some(decisions) = decisions
                .as_deref_mut()
                .filter(|_| based && sibling_row_allowed(row))
            {
                let old = decisions.get(&index).copied();
                ui.add_enabled_ui(enabled, |ui| {
                    ui.horizontal_wrapped(|ui| match row.status {
                        MergeStatus::Conflict => {
                            let mut choice = old;
                            ui.selectable_value(
                                &mut choice,
                                Some(MergeChoice::KeepCurrent),
                                lang.t("Оставить текущий", "Keep current"),
                            );
                            ui.selectable_value(
                                &mut choice,
                                Some(MergeChoice::TakeIncoming),
                                lang.t("Взять входящий", "Take incoming"),
                            );
                            if let Some(choice) = choice {
                                decisions.insert(index, choice);
                            } else {
                                ui.weak(lang.t("Выберите решение", "Choose a resolution"));
                            }
                        }
                        MergeStatus::Incoming => {
                            let mut take = old == Some(MergeChoice::TakeIncoming);
                            if ui
                                .checkbox(&mut take, lang.t("Взять входящий", "Take incoming"))
                                .changed()
                            {
                                if take {
                                    decisions.insert(index, MergeChoice::TakeIncoming);
                                } else {
                                    decisions.remove(&index);
                                }
                            }
                        }
                        _ => {}
                    });
                });
            }
            let fields = [
                (lang.t("Текущий", "Current"), row.current.as_str()),
                (lang.t("Источник", "Source"), row.incoming.as_str()),
                (
                    lang.t("База", "Base"),
                    row.base
                        .as_deref()
                        .unwrap_or(lang.t("Не указана", "Not selected")),
                ),
            ];
            let w = ((ui.available_width() - ui.spacing().item_spacing.x * 2.0) / 3.0).max(80.0);
            ui.horizontal(|ui| {
                for (field, value) in fields {
                    ui.vertical(|ui| {
                        ui.set_width(w);
                        ui.label(Rich::new(field).small().color(design::MUTED));
                        let text = egui::Label::new(value);
                        if sibling {
                            ui.add(text.wrap()).on_hover_text(value);
                        } else {
                            ui.add(text.truncate()).on_hover_text(value);
                        }
                    });
                }
            });
            if let Some(note) = &row.note {
                ui.add(egui::Label::new(Rich::new(note).small().color(design::MUTED)).truncate())
                    .on_hover_text(note);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(key: MergeKey, status: MergeStatus) -> MergeRow {
        MergeRow {
            key,
            status,
            label: "Group".into(),
            current: ".3".into(),
            incoming: ".8".into(),
            base: Some(".3".into()),
            note: None,
        }
    }

    #[test]
    fn review_viewport_uses_screen_space_without_padding_short_lists() {
        for (window, expected) in [
            (egui::vec2(1536.0, 864.0), 424.0),
            (egui::vec2(980.0, 650.0), 210.0),
        ] {
            let ctx = egui::Context::default();
            let input = |content_height| {
                let mut actual = 0.0;
                let _output = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, window)),
                        ..egui::RawInput::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    let before = ui.next_widget_position().y;
                                    review_scroll(review_rows_height(window.y)).show(ui, |ui| {
                                        ui.allocate_space(egui::vec2(600.0, content_height));
                                    });
                                    // ScrollAreaOutput.inner_rect is the initial
                                    // reservation; cursor advance shows actual shrink.
                                    actual = ui.next_widget_position().y - before;
                                });
                            });
                        });
                    },
                );
                actual
            };
            let long = input(500.0);
            let short = input(58.0);
            assert!(
                (expected..=expected + 10.0).contains(&long),
                "long list {long}"
            );
            assert!((58.0..70.0).contains(&short), "short list {short}");
        }
    }

    #[test]
    fn only_known_incoming_groups_can_be_checked_with_real_base() {
        let incoming = row(MergeKey::ClipVolume(4), MergeStatus::Incoming);
        assert!(row_enabled(true, &incoming));
        assert!(!row_enabled(false, &incoming));
        for status in [
            MergeStatus::Conflict,
            MergeStatus::Current,
            MergeStatus::Unbased,
            MergeStatus::Unsupported,
        ] {
            assert!(!row_enabled(true, &row(MergeKey::AudioGain(6), status)));
        }
        assert!(!row_enabled(
            true,
            &row(MergeKey::TimelineStructure, MergeStatus::Incoming)
        ));
        assert!(!row_enabled(
            true,
            &row(MergeKey::Other, MergeStatus::Incoming)
        ));
    }

    #[test]
    fn sibling_choices_are_blank_by_default_and_require_real_transfer() {
        let rows = [
            row(MergeKey::ClipLook(1), MergeStatus::Conflict),
            row(MergeKey::ClipVolume(2), MergeStatus::Conflict),
            row(MergeKey::ClipLook(3), MergeStatus::Incoming),
            row(MergeKey::AudioGain(4), MergeStatus::Incoming),
            row(MergeKey::ClipVolume(1), MergeStatus::Current),
        ];
        let mut choices = BTreeMap::new();
        let (start, result) = sibling_choices(&rows, &choices);
        assert_eq!(start.unresolved, 2);
        assert!(!start.ready());
        assert!(result.is_empty());
        choices.insert(0, MergeChoice::KeepCurrent);
        choices.insert(1, MergeChoice::KeepCurrent);
        let (kept, _) = sibling_choices(&rows, &choices);
        assert_eq!(kept.keep, 2);
        assert_eq!(kept.unresolved, 0);
        assert!(!kept.ready());
        choices.insert(1, MergeChoice::TakeIncoming);
        choices.insert(2, MergeChoice::TakeIncoming);
        choices.insert(3, MergeChoice::TakeIncoming);
        choices.insert(4, MergeChoice::TakeIncoming);
        let (resolved, latest) = sibling_choices(&rows, &choices);
        assert_eq!(
            resolved,
            DecisionSummary {
                take: 2,
                keep: 1,
                unresolved: 0
            }
        );
        assert!(resolved.ready());
        assert_eq!(
            latest,
            [
                (MergeKey::ClipLook(1), MergeChoice::KeepCurrent),
                (MergeKey::ClipVolume(2), MergeChoice::TakeIncoming),
                (MergeKey::ClipLook(3), MergeChoice::TakeIncoming),
            ]
        );
    }

    #[test]
    fn native_slip_picks_no_default_clip_sibling_or_conflict_resolution() {
        let mut ui = BranchMergeUi {
            mode: MergeMode::NativeSlip,
            ..Default::default()
        };
        let a = RevisionId::new(1).unwrap();
        let b = RevisionId::new(2).unwrap();
        assert!(ui.native_pair(Some(17)).is_none());
        assert!(ui.native_choice.is_none());
        assert!(!ui.can_commit());
        ui.native_current = Some(a);
        ui.native_incoming = Some(a);
        assert!(ui.native_pair(Some(17)).is_none());
        ui.native_incoming = Some(b);
        assert!(ui.native_pair(None).is_none());
        assert_eq!(
            ui.native_pair(Some(17)),
            Some(NativePair {
                clip: 17,
                current: a,
                incoming: b
            })
        );
        assert!(!ui.can_commit(), "input choices don't imply consent");
    }

    #[test]
    fn weight_siblings_require_an_explicit_distinct_pair_and_take_delta() {
        let mut ui = BranchMergeUi {
            mode: MergeMode::WeightMode,
            ..Default::default()
        };
        let a = RevisionId::new(1).unwrap();
        let b = RevisionId::new(2).unwrap();
        assert!(ui.weight_pair(Some(77)).is_none());
        assert!(ui.weight_choice.is_none());
        ui.weight_current = Some(a);
        ui.weight_incoming = Some(a);
        assert!(ui.weight_pair(Some(77)).is_none());
        ui.weight_incoming = Some(b);
        assert!(ui.weight_pair(None).is_none());
        assert_eq!(
            ui.weight_pair(Some(77)),
            Some(WeightPair {
                left: 77,
                current: a,
                incoming: b
            })
        );
        assert!(!ui.can_commit(), "selectors are not a review or consent");
        assert!(weight_choice_allowed(false, WeightModeChoice::KeepCurrent));
        assert!(!weight_choice_allowed(
            false,
            WeightModeChoice::TakeIncoming
        ));
        assert!(weight_choice_allowed(true, WeightModeChoice::TakeIncoming));
        ui.weight_choice = Some(WeightModeChoice::TakeIncoming);
        ui.clear_review();
        assert!(ui.weight_choice.is_none());
    }

    #[test]
    fn branches_impact_x_requires_explicit_distinct_children_and_a_physical_frame() {
        let a = RevisionId::new(2).unwrap();
        let b = RevisionId::new(3).unwrap();
        let mut ui = BranchMergeUi {
            mode: MergeMode::ImpactX,
            x_current: Some(a),
            x_incoming: Some(a),
            ..BranchMergeUi::default()
        };
        assert_eq!(ui.x_pair(Some(1)), None);
        ui.x_incoming = Some(b);
        assert_eq!(
            ui.x_pair(Some(1)),
            Some(XPair {
                clip: 1,
                current: a,
                incoming: b
            })
        );
        assert_eq!(ui.x_pair(None), None);
        assert!(!ui.can_commit());
        assert!(impact_x_choice_allowed(false, ImpactXChoice::KeepCurrent));
        assert!(!impact_x_choice_allowed(false, ImpactXChoice::TakeIncoming));
        assert!(impact_x_choice_allowed(true, ImpactXChoice::TakeIncoming));
        assert!(
            impact_x_summary([100, 100, -100], true, false, Language::Ru)
                .contains("совпадает с родителем")
        );
        assert!(
            impact_x_summary([100, 100, -100], false, false, Language::En).contains("No verified")
        );
        assert!(impact_x_summary([100, 100, 99], false, true, Language::En)
            .contains("same even-pixel shift"));
        assert!(
            impact_x_summary([100, 50, -100], false, false, Language::En).starts_with("CONFLICT:")
        );
        assert!(impact_x_summary([100, 50, 100], false, false, Language::En)
            .contains("not be reverted"));
        assert!(
            impact_x_summary([100, 50, 50], false, false, Language::En).contains("values match")
        );
    }

    #[test]
    fn branches_impact_x_switching_modes_retires_pending_review_and_decision() {
        let (_, rx) = mpsc::channel();
        let token = Arc::new(AtomicBool::new(false));
        let mut ui = BranchMergeUi {
            mode: MergeMode::EchoEnd,
            x_choice: Some(ImpactXChoice::TakeIncoming),
            confirm: true,
            job: Some(Pending {
                stage: Stage::XRead,
                rx,
                cancel: Some(token.clone()),
            }),
            ..BranchMergeUi::default()
        };
        ui.after_mode_choice(MergeMode::ImpactX);
        assert!(token.load(Ordering::Acquire));
        assert!(!ui.confirm && ui.x_choice.is_none());
        assert!(
            ui.job.is_some(),
            "busy protection remains until worker reconciles"
        );
        let cut = Arc::new(Timeline::default());
        let stamp = Stamp {
            path: PathBuf::from("project.kadrs"),
            rev: 8,
            cut: cut.clone(),
        };
        assert!(stamp.matches(Some(&stamp.path), 8, &cut));
        assert!(!stamp.matches(Some(&stamp.path), 9, &cut));
        assert!(!stamp.matches(Some(Path::new("other.kadrs")), 8, &cut));
    }

    #[test]
    fn echo_siblings_require_explicit_pair_and_refuse_conflict_take() {
        let current = RevisionId::new(1).unwrap();
        let incoming = RevisionId::new(2).unwrap();
        let mut ui = BranchMergeUi {
            mode: MergeMode::EchoEnd,
            echo_current: Some(current),
            echo_incoming: Some(current),
            ..BranchMergeUi::default()
        };
        assert!(ui.echo_pair(Some(11)).is_none());
        ui.echo_incoming = Some(incoming);
        assert_eq!(
            ui.echo_pair(Some(11)),
            Some(EchoPair {
                clip: 11,
                current,
                incoming
            })
        );
        assert!(ui.echo_pair(None).is_none());
        assert!(!ui.can_commit());
        assert!(echo_choice_allowed(false, EchoEndChoice::KeepCurrent));
        assert!(!echo_choice_allowed(false, EchoEndChoice::TakeIncoming));
        assert!(echo_choice_allowed(true, EchoEndChoice::TakeIncoming));
        ui.echo_choice = Some(EchoEndChoice::TakeIncoming);
        ui.clear_review();
        assert!(ui.echo_choice.is_none());
    }

    #[test]
    fn native_slip_preview_labels_use_half_open_whole_frames() {
        let span = NativeSpan {
            id: 17,
            start: 77,
            end: 78,
            source_in: 121,
            source_out: 122,
        };
        assert_eq!(
            native_span_labels(span),
            ("Program [77, 78)".into(), "Source [121, 122)".into())
        );
    }

    #[test]
    fn stale_guard_requires_same_project_revision_and_timeline() {
        let cut = Timeline::default();
        let stamp = Stamp {
            path: PathBuf::from("a.kadrs"),
            rev: 18,
            cut: Arc::new(cut.clone()),
        };
        assert!(stamp.matches(Some(Path::new("a.kadrs")), 18, &cut));
        assert!(!stamp.matches(Some(Path::new("b.kadrs")), 18, &cut));
        assert!(!stamp.matches(Some(Path::new("a.kadrs")), 19, &cut));
        let mut modified = cut;
        modified.base.width += 2;
        assert!(!stamp.matches(Some(Path::new("a.kadrs")), 18, &modified));
    }
}
