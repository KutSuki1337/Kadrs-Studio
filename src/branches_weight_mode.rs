//! Pure review for one dedicated sibling transfer of Min/Max. BranchStore
//! owns ancestry, immutable local snapshots and safety publication; a
//! separate worker owns original media proof. This module performs no I/O.

use crate::{
    catalog_assets::Sha256,
    foundation::graph::{
        GraphNodeKind, NodeId, TransitionGraph, WeightCombineOp, MAX_GRAPH_NODES,
        WEIGHT_COMBINE_GRAPH_VERSION, WEIGHT_COMBINE_PRESET_VERSION,
    },
    timeline::{Timeline, TransitionKind},
    track_locks::{authorize_edit, Lane},
};
use anyhow::{ensure, Context, Result};
use std::{
    fmt,
    io::{self, Write},
    path::Path,
    sync::Arc,
};

const MAX_TIMELINE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WeightModeChoice {
    KeepCurrent,
    TakeIncoming,
}

/// Detached read-only description of exactly one selected seam. A clone
/// shares the two path strings and does not retain any project snapshots.
#[derive(Clone, PartialEq, Eq)]
pub struct WeightModeReview {
    left_id: u64,
    right_id: u64,
    duration_ms: u64,
    node_id: NodeId,
    fps: u32,
    modes: [WeightCombineOp; 3],
    sources: [Arc<Path>; 2],
    seals: [Seal; 3],
}

impl fmt::Debug for WeightModeReview {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output
            .debug_struct("WeightModeReview")
            .field("left_id", &self.left_id)
            .field("right_id", &self.right_id)
            .field("duration_ms", &self.duration_ms)
            .field("node_id", &self.node_id)
            .field("fps", &self.fps)
            .field("modes", &self.modes)
            .finish_non_exhaustive()
    }
}

impl WeightModeReview {
    /// A deliberate same-mode child is permitted, but has no transfer
    /// delta. This is a model comparison, not a parentage proof.
    pub fn validate_child(base: &Timeline, child: &Timeline, left_id: u64) -> Result<()> {
        let base_seal = snapshot_seal(base)?;
        let child_seal = snapshot_seal(child)?;
        let prior =
            eligible(base, left_id).context("Общий предок режима двух масок не подходит")?;
        let next =
            eligible(child, left_id).context("Дочерняя ветка режима двух масок не подходит")?;
        same_except_mode(base, &base_seal, prior, child, &child_seal, next, left_id)
    }

    pub fn new(
        base: &Timeline,
        current: &Timeline,
        incoming: &Timeline,
        left_id: u64,
    ) -> Result<Self> {
        // All whole-projects are bounded before any normalization clone.
        let seals = [
            snapshot_seal(base)?,
            snapshot_seal(current)?,
            snapshot_seal(incoming)?,
        ];
        let parent =
            eligible(base, left_id).context("Общий предок режима двух масок не подходит")?;
        let here =
            eligible(current, left_id).context("Текущая ветка режима двух масок не подходит")?;
        let next =
            eligible(incoming, left_id).context("Входящая ветка режима двух масок не подходит")?;
        same_except_mode(base, &seals[0], parent, current, &seals[1], here, left_id)
            .context("Текущая ветка отличается не только режимом выбранного стыка")?;
        same_except_mode(base, &seals[0], parent, incoming, &seals[2], next, left_id)
            .context("Входящая ветка отличается не только режимом выбранного стыка")?;
        Ok(Self {
            left_id,
            right_id: parent.right_id,
            duration_ms: parent.duration_ms,
            node_id: parent.node_id,
            fps: parent.fps,
            modes: [parent.mode, here.mode, next.mode],
            sources: parent.sources.map(Arc::from),
            seals,
        })
    }

    pub fn left_id(&self) -> u64 {
        self.left_id
    }

    pub fn right_id(&self) -> u64 {
        self.right_id
    }

    pub fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    pub fn node_id(&self) -> NodeId {
        self.node_id
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    /// Common parent, explicitly captured current child, incoming child.
    pub fn modes(&self) -> [WeightCombineOp; 3] {
        self.modes
    }

    pub fn source_paths(&self) -> [&Path; 2] {
        self.sources.each_ref().map(AsRef::as_ref)
    }

    pub fn can_take(&self) -> bool {
        let [base, current, incoming] = self.modes;
        current == base && incoming != base
    }

    /// Verify the exact live authored value even for a no-op. This cannot
    /// create a history entry, publish a snapshot or mutate the caller.
    pub fn stage(&self, current: &Timeline, choice: WeightModeChoice) -> Result<Option<Timeline>> {
        ensure!(
            snapshot_seal(current)? == self.seals[1],
            "Текущий таймлайн изменился после просмотра режима двух масок; повторите проверку"
        );
        let here = eligible(current, self.left_id)?;
        ensure!(
            here.right_id == self.right_id
                && here.duration_ms == self.duration_ms
                && here.node_id == self.node_id
                && here.fps == self.fps
                && here.mode == self.modes[1]
                && same_sources(here.sources, self.source_paths()),
            "Текущий стык режима двух масок больше не совпадает с просмотренным"
        );
        let [base, here, incoming] = self.modes;
        if choice == WeightModeChoice::KeepCurrent || here == incoming {
            return Ok(None);
        }
        ensure!(
            incoming != base,
            "Во входящей ветке нет изменения Min/Max относительно общего предка; текущий режим сохранён"
        );
        ensure!(
            self.can_take(),
            "Этот режим нельзя перенести поверх изменённой текущей ветки"
        );
        let mut candidate = current.clone();
        write_mode(&mut candidate, self.left_id, self.node_id, incoming)?;
        candidate.validate()?;
        authorize_edit(current, &candidate)?;
        ensure!(
            snapshot_seal(&candidate)? == self.seals[2],
            "Перенос режима не восстановил точное состояние проверенной входящей ветки"
        );
        Ok(Some(candidate))
    }
}

/// Check the selected seam from in-memory authored state only, before
/// asking a source worker to open the two named originals.
pub fn weight_mode_target(timeline: &Timeline, left_id: u64) -> Result<()> {
    snapshot_seal(timeline)?;
    eligible(timeline, left_id).map(|_| ())
}

#[derive(Clone, Copy)]
struct Eligible<'a> {
    right_id: u64,
    duration_ms: u64,
    node_id: NodeId,
    fps: u32,
    mode: WeightCombineOp,
    sources: [&'a Path; 2],
}

fn eligible(t: &Timeline, left_id: u64) -> Result<Eligible<'_>> {
    let fps = t.base.fps;
    ensure!(
        t.native_v1.is_none() && matches!(fps, 24 | 60 | 120),
        "Режим двух масок можно переносить только на обычной V1 при 24, 60 или 120 кадрах/с"
    );
    ensure!(
        !t.track_locks.is_edit_locked(Lane::V1),
        "Снимите блокировку V1 перед переносом режима двух масок"
    );
    let i = t
        .base
        .clips
        .iter()
        .position(|clip| clip.id == left_id)
        .context("Выберите левый клип V1 существующего стыка двух масок")?;
    let left = &t.base.clips[i];
    let right = t
        .base
        .clips
        .get(i + 1)
        .context("После выбранного V1 нет соседнего правого клипа")?;
    ensure!(
        left.id != 0 && right.id != 0 && left.id != right.id && t.gap_before(right.id) == 0,
        "Режим двух масок требует соседних клипов V1 без зазора"
    );
    ensure!(
        t.linked_audio_for_video(left.id).is_none() && t.linked_audio_for_video(right.id).is_none(),
        "Режим двух масок не переносится на стыке со связанным звуком V1"
    );
    ensure!(
        t.motion_transition(left_id).is_none(),
        "Режим двух масок не переносится на стыке с Twin Drift"
    );
    let seam = t
        .transitions
        .iter()
        .find(|it| it.after_id == left_id && it.kind == TransitionKind::Graph)
        .context("На выбранном стыке нет перехода Transition Lab")?;
    let graph = t
        .transition_graph(left_id)
        .context("На выбранном стыке нет графа двух масок")?;
    ensure!(
        graph.version == WEIGHT_COMBINE_PRESET_VERSION
            && graph.graph.version == WEIGHT_COMBINE_GRAPH_VERSION
            && graph.animation.is_none(),
        "Нужен статический граф двух масок Graph v3 / .ktransition v4"
    );
    let sources = [left.media.path.as_path(), right.media.path.as_path()];
    ensure!(
        sources.into_iter().all(syntactically_local),
        "Для стыка нужны два локальных исходника с абсолютными путями"
    );
    t.validate()
        .context("Исходный таймлайн режима двух масок недопустим")?;
    let spans = t.video_spans();
    ensure!(
        seam.duration_ms != 0
            && spans[i].end_ms.checked_sub(spans[i + 1].start_ms) == Some(seam.duration_ms),
        "Заявленное перекрытие двух масок не совпадает с живым стыком V1"
    );

    let mut combines = graph.graph.nodes.iter().filter_map(|it| match it.kind {
        GraphNodeKind::WeightCombine { op, .. } => Some((it.id, op)),
        _ => None,
    });
    let (node_id, mode) = combines.next().context("В графе нет узла Weight Combine")?;
    ensure!(
        combines.next().is_none() && reachable(&graph.graph, node_id),
        "На выбранном стыке нужен ровно один подключённый узел Weight Combine"
    );
    Ok(Eligible {
        right_id: right.id,
        duration_ms: seam.duration_ms,
        node_id,
        fps,
        mode,
        sources,
    })
}

fn syntactically_local(path: &Path) -> bool {
    let Some(raw) = path.to_str() else {
        return false;
    };
    if !path.is_absolute() || raw.contains("://") || raw.contains('\0') {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        matches!(path.components().next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    }
    #[cfg(not(windows))]
    !raw.starts_with("//")
}

fn same_sources(a: [&Path; 2], b: [&Path; 2]) -> bool {
    a.into_iter()
        .zip(b)
        .all(|(a, b)| a.as_os_str() == b.as_os_str())
}

fn reachable(graph: &TransitionGraph, target: NodeId) -> bool {
    // Eligibility validates the bounded DAG first. Mark-before-visit
    // means a repeated edge visits its producing node only once.
    fn visit(
        graph: &TransitionGraph,
        id: NodeId,
        target: NodeId,
        seen: &mut [bool; MAX_GRAPH_NODES],
    ) -> bool {
        if id == target {
            return true;
        }
        let Some((index, node)) = graph
            .nodes
            .iter()
            .enumerate()
            .find(|(_, node)| node.id == id)
        else {
            return false;
        };
        if seen[index] {
            return false;
        }
        seen[index] = true;
        match node.kind {
            GraphNodeKind::Crossfade { a, b, weight } => [Some(a), Some(b), Some(weight)],
            GraphNodeKind::Reveal { progress, .. } => [Some(progress), None, None],
            GraphNodeKind::WeightCombine { a, b, .. } => [Some(a), Some(b), None],
            _ => [None; 3],
        }
        .into_iter()
        .flatten()
        .any(|port| visit(graph, port.node, target, seen))
    }
    visit(
        graph,
        graph.output.node,
        target,
        &mut [false; MAX_GRAPH_NODES],
    )
}

fn same_except_mode(
    base: &Timeline,
    base_seal: &Seal,
    prior: Eligible<'_>,
    child: &Timeline,
    child_seal: &Seal,
    next: Eligible<'_>,
    left_id: u64,
) -> Result<()> {
    ensure!(
        prior.right_id == next.right_id
            && prior.duration_ms == next.duration_ms
            && prior.node_id == next.node_id
            && prior.fps == next.fps
            && same_sources(prior.sources, next.sources),
        "Ветка изменила стык, ID узла, FPS или исходники режима двух масок"
    );
    let identical = if prior.mode == next.mode {
        base == child && base_seal == child_seal
    } else {
        let mut normalized = child.clone();
        write_mode(&mut normalized, left_id, next.node_id, prior.mode)?;
        &normalized == base && &snapshot_seal(&normalized)? == base_seal
    };
    ensure!(
        identical,
        "Допустимо изменение только Min/Max; узлы, входы и все остальные данные проекта должны совпадать"
    );
    Ok(())
}

fn write_mode(
    t: &mut Timeline,
    left_id: u64,
    node_id: NodeId,
    mode: WeightCombineOp,
) -> Result<()> {
    let node = t
        .transition_graphs
        .get_mut(&left_id)
        .and_then(|preset| preset.graph.nodes.iter_mut().find(|it| it.id == node_id))
        .context("Не найден проверенный узел режима двух масок")?;
    let GraphNodeKind::WeightCombine { op, .. } = &mut node.kind else {
        anyhow::bail!("Проверенный узел больше не является Weight Combine");
    };
    *op = mode;
    Ok(())
}

#[derive(Clone, PartialEq, Eq)]
struct Seal {
    bytes: usize,
    sha256: String,
}

/// Canonical structural bytes under a strict output cap: no Value tree,
/// no duplicate full buffers, and signed zeros and raw locator strings
/// remain significant. A seal is not a historical hash of media files.
fn snapshot_seal(t: &Timeline) -> Result<Seal> {
    struct BoundedDigest {
        bytes: usize,
        hash: Sha256,
    }
    impl Write for BoundedDigest {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.bytes = self
                .bytes
                .checked_add(data.len())
                .filter(|&n| n <= MAX_TIMELINE_BYTES)
                .ok_or_else(|| {
                    io::Error::other("Снимок режима двух масок превышает лимит 16 МиБ")
                })?;
            self.hash.update(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut out = BoundedDigest {
        bytes: 0,
        hash: Sha256::new(),
    };
    out.hash.update(b"kadrs.branches.weight-mode.snapshot.v1\0");
    serde_json::to_writer(&mut out, t)
        .context("Не удалось проверить ограниченный снимок режима двух масок")?;
    Ok(Seal {
        bytes: out.bytes,
        sha256: out.hash.finish_hex(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        foundation::graph::{GraphNode, PortRef, TransitionPreset},
        model::Media,
        timeline::AudioClip,
    };
    use std::path::PathBuf;

    fn fixture(fps: u32) -> Result<(Timeline, [u64; 3])> {
        fn asset(name: &str) -> Media {
            Media {
                path: PathBuf::from(format!("/model-fixture-never-opened/{name}.mov")),
                duration_ms: 5000,
                has_audio: true,
            }
        }
        let mut t = Timeline::default();
        t.base.fps = fps;
        let left = t.append_video(asset("A"))?;
        let right = t.append_video(asset("Б"))?;
        let extra = t.append_video(asset("C"))?;
        t.trim_video(0, 250, 2_750)?;
        t.trim_video(1, 166, 3_542)?;
        t.set_gap_before(left, 125)?;
        t.set_transition_graph(
            left,
            542,
            TransitionPreset::weight_combine(WeightCombineOp::Min),
        )?;
        t.set_transition_graph(right, 375, TransitionPreset::iris())?;
        let audio_id = t.fresh_id()?;
        t.audio.push(AudioClip {
            id: audio_id,
            path: "/model-fixture-never-opened/untouched A1.wav".into(),
            source_duration_ms: 3_000,
            in_ms: 250,
            out_ms: 1_250,
            start_ms: 522,
            gain: 0.75,
            track: 0,
        });
        t.validate()?;
        Ok((t, [left, right, extra]))
    }

    fn with_mode(t: &Timeline, left: u64, op: WeightCombineOp) -> Timeline {
        let mut c = t.clone();
        write_mode(&mut c, left, NodeId(7), op).unwrap();
        c
    }

    #[test]
    fn all_binary_siblings_preserve_the_checked_ordinary_seam_and_other_tracks() -> Result<()> {
        use WeightCombineOp::{Max, Min};
        for fps in [24, 60, 120] {
            let (seed, [left, right, _]) = fixture(fps)?;
            for base_mode in [Min, Max] {
                for current_mode in [Min, Max] {
                    for incoming_mode in [Min, Max] {
                        let base = with_mode(&seed, left, base_mode);
                        let current = with_mode(&seed, left, current_mode);
                        let incoming = with_mode(&seed, left, incoming_mode);
                        WeightModeReview::validate_child(&base, &current, left)?;
                        WeightModeReview::validate_child(&base, &incoming, left)?;
                        let review = WeightModeReview::new(&base, &current, &incoming, left)?;
                        assert_eq!(review, review.clone());
                        assert_eq!(review.left_id(), left);
                        assert_eq!(review.right_id(), right);
                        assert_eq!(review.duration_ms(), 542);
                        assert_eq!(review.node_id(), NodeId(7));
                        assert_eq!(review.fps(), fps);
                        assert_eq!(review.modes(), [base_mode, current_mode, incoming_mode]);
                        assert_eq!(
                            review.source_paths(),
                            [
                                Path::new("/model-fixture-never-opened/A.mov"),
                                Path::new("/model-fixture-never-opened/Б.mov")
                            ]
                        );
                        let before = serde_json::to_vec(&current)?;
                        assert!(review
                            .stage(&current, WeightModeChoice::KeepCurrent)?
                            .is_none());
                        assert_eq!(
                            review.can_take(),
                            current_mode == base_mode && current_mode != incoming_mode
                        );
                        let decision = review.stage(&current, WeightModeChoice::TakeIncoming);
                        if current_mode == incoming_mode {
                            assert!(decision?.is_none());
                        } else if current_mode == base_mode {
                            let result = decision?.unwrap();
                            assert_eq!(
                                serde_json::to_vec(&result)?,
                                serde_json::to_vec(&incoming)?
                            );
                            assert_eq!(result.video_spans(), current.video_spans());
                            assert_eq!(result.duration_ms(), current.duration_ms());
                            assert_eq!(result.audio, current.audio);
                            assert_eq!(
                                result.transition_graph(right),
                                current.transition_graph(right)
                            );
                        } else {
                            assert!(decision.unwrap_err().to_string().contains("нет изменения"));
                        }
                        assert_eq!(serde_json::to_vec(&current)?, before);
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn rejects_non_mode_edits_signed_zeros_and_raw_locator_spelling_even_with_same_typed_value(
    ) -> Result<()> {
        let (mut base, [left, right, _]) = fixture(60)?;
        base.base.clips[2].volume = 0.0;
        let pure = with_mode(&base, left, WeightCombineOp::Max);
        let review = WeightModeReview::new(&base, &base, &pure, left)?;
        let mut negative_zero = pure.clone();
        negative_zero.base.clips[2].volume = -0.0;
        assert_eq!(pure, negative_zero);
        assert!(WeightModeReview::validate_child(&base, &negative_zero, left).is_err());
        let mut lexical_alias = base.clone();
        lexical_alias.base.clips[0].media.path = "/model-fixture-never-opened/./A.mov".into();
        assert_eq!(lexical_alias, base);
        assert!(review
            .stage(&lexical_alias, WeightModeChoice::KeepCurrent)
            .is_err());
        assert!(review
            .stage(&lexical_alias, WeightModeChoice::TakeIncoming)
            .is_err());

        let mut edited = pure.clone();
        edited.transition_graphs.get_mut(&left).unwrap().name = "Same clock, edited label".into();
        assert!(WeightModeReview::new(&base, &base, &edited, left).is_err());
        edited = pure.clone();
        let node = &mut edited.transition_graphs.get_mut(&left).unwrap().graph.nodes[6];
        let GraphNodeKind::WeightCombine { a, b, .. } = &mut node.kind else {
            unreachable!()
        };
        std::mem::swap(a, b);
        assert!(WeightModeReview::validate_child(&base, &edited, left).is_err());
        edited = pure.clone();
        edited
            .transition_graphs
            .get_mut(&left)
            .unwrap()
            .graph
            .nodes
            .reverse();
        assert!(WeightModeReview::validate_child(&base, &edited, left).is_err());
        edited = pure.clone();
        edited.set_transition_graph(right, 375, TransitionPreset::sweep())?;
        assert!(WeightModeReview::new(&base, &base, &edited, left).is_err());
        edited = pure.clone();
        edited.audio[0].gain = 0.90;
        assert!(WeightModeReview::validate_child(&base, &edited, left).is_err());
        edited = base.clone();
        edited.base.clips[2].volume = -0.0;
        assert_eq!(edited, base);
        assert!(review
            .stage(&edited, WeightModeChoice::KeepCurrent)
            .is_err());
        assert!(review
            .stage(&edited, WeightModeChoice::TakeIncoming)
            .is_err());
        Ok(())
    }

    #[test]
    fn unsupported_clock_lock_disconnection_multiplicity_and_removed_seam_refuse() -> Result<()> {
        let (base, [left, right, _]) = fixture(24)?;
        weight_mode_target(&base, left)?;
        assert!(weight_mode_target(&base, right).is_err());
        let mut t = base.clone();
        t.set_edit_lock(Lane::V1, true)?;
        assert!(weight_mode_target(&t, left).is_err());
        t = base.clone();
        t.base.fps = 30;
        assert!(weight_mode_target(&t, left).is_err());
        t = base.clone();
        t.transitions.retain(|seam| seam.after_id != left);
        assert!(weight_mode_target(&t, left).is_err());
        t = base.clone();
        t.v1_gaps.insert(right, 17);
        assert!(weight_mode_target(&t, left).is_err());

        t = base.clone();
        let root = &mut t.transition_graphs.get_mut(&left).unwrap().graph.nodes[3];
        let GraphNodeKind::Crossfade { weight, .. } = &mut root.kind else {
            unreachable!()
        };
        *weight = PortRef::weight(NodeId(5));
        t.validate()?;
        assert!(weight_mode_target(&t, left).is_err());
        t = base.clone();
        t.transition_graphs
            .get_mut(&left)
            .unwrap()
            .graph
            .nodes
            .push(GraphNode {
                id: NodeId(8),
                kind: GraphNodeKind::WeightCombine {
                    a: PortRef::weight(NodeId(3)),
                    b: PortRef::weight(NodeId(7)),
                    op: WeightCombineOp::Max,
                },
            });
        t.validate()?;
        assert!(weight_mode_target(&t, left).is_err());
        Ok(())
    }

    #[test]
    fn bounded_full_snapshot_and_immutable_review_rollup() -> Result<()> {
        let (base, [left, _, _]) = fixture(120)?;
        let incoming = with_mode(&base, left, WeightCombineOp::Max);
        let original = WeightModeReview::new(&base, &base, &incoming, left)?;
        let swapped = WeightModeReview::new(&incoming, &incoming, &base, left)?;
        assert_ne!(original, swapped);
        let mut too_large = base;
        too_large.transition_graphs.get_mut(&left).unwrap().name = "x".repeat(MAX_TIMELINE_BYTES);
        let error = weight_mode_target(&too_large, left).unwrap_err();
        assert!(format!("{error:#}").contains("16 МиБ"));
        Ok(())
    }
}
