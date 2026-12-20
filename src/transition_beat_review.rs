//! Explicit one-shot review of an installed Rhythm marker and a saved Mix A/B
//! seam. The ordinary typed Graph setter and stock compositor remain the only
//! write/render paths. Session/project identity is additionally fenced by UI.

use crate::{
    impact_catalog_draft::catalog_snapshot_digest,
    impact_preview::ImpactAbFrame,
    media::MediaTools,
    rhythm::{validate_beat_markers, BeatMarker},
    timeline::Timeline,
    track_locks::authorize_edit,
    transition_beat_phase::{plan_beat_phase, BeatPhasePlan},
    transition_graph_review::{
        beat_phase_physical_scope, prove_beat_phase_frames, BeatPhaseFrameProof,
        BeatPhasePhysicalScope,
    },
};
use anyhow::{ensure, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};

struct Seal {
    seam: u64,
    duration_ms: u64,
    scope: BeatPhasePhysicalScope,
    snapshot: String,
    plan: BeatPhasePlan,
}

/// Private stills and the authority to apply just their one explicitly
/// chosen phase. Holding a receipt never edits or saves the project.
pub struct BeatPhaseReview {
    seal: Seal,
    physical: BeatPhaseFrameProof,
}

impl BeatPhaseReview {
    pub fn plan(&self) -> &BeatPhasePlan {
        &self.seal.plan
    }

    pub fn frame(&self) -> &ImpactAbFrame {
        &self.physical.frame
    }

    /// Check the exact installed graph, marker and entire edited snapshot
    /// again, then current held sources. No media decode or render here.
    pub fn revalidate_for(
        &self,
        timeline: &Timeline,
        seam: u64,
        duration_ms: u64,
        marker: BeatMarker,
    ) -> Result<()> {
        self.seal
            .revalidate_for(timeline, seam, duration_ms, marker)?;
        self.revalidate_sources()
    }

    /// A cheap file-identity check for ready UI. The UI also owns the
    /// editor/file/generation stamp, including visually equivalent projects.
    pub fn revalidate_sources(&self) -> Result<()> {
        self.physical.revalidate_sources()
    }

    /// Apply to a detached candidate first. An exception cannot change even
    /// one field of the live timeline. A normal Studio edit owns Undo/Redo.
    pub fn apply_to(
        &self,
        timeline: &mut Timeline,
        seam: u64,
        duration_ms: u64,
        marker: BeatMarker,
    ) -> Result<()> {
        self.revalidate_for(timeline, seam, duration_ms, marker)?;
        let staged = self.seal.stage(timeline)?;
        self.revalidate_sources()?;
        *timeline = staged;
        Ok(())
    }
}

/// Pure preflight for an actual installed marker in the current edit. A raw
/// analysis suggestion or a sample guessed from displayed ms is not accepted.
pub fn plan_beat_phase_for_marker(
    timeline: &Timeline,
    seam: u64,
    duration_ms: u64,
    marker: BeatMarker,
) -> Result<BeatPhasePlan> {
    let scope = beat_phase_physical_scope(timeline, seam, duration_ms)?;
    current_plan(timeline, seam, scope, marker)
}

pub fn prepare_beat_phase_review(
    tools: &MediaTools,
    timeline: &Timeline,
    seam: u64,
    duration_ms: u64,
    marker: BeatMarker,
    cancel: &AtomicBool,
) -> Result<BeatPhaseReview> {
    check_cancel(cancel)?;
    let seal = Seal::from_current(timeline, seam, duration_ms, marker)?;
    let after = seal.stage(timeline)?;
    check_cancel(cancel)?;
    let physical = prove_beat_phase_frames(
        tools,
        timeline,
        &after,
        seam,
        duration_ms,
        seal.plan.anchor.frame,
        cancel,
    )
    .context("Не удалось построить кадры Mix A/B на выбранной метке ритма")?;
    let frame = &physical.frame;
    let dimensions = (timeline.base.width, timeline.base.height);
    let expected_bytes = (u64::from(dimensions.0) * u64::from(dimensions.1) * 4) as usize;
    ensure!(
        (frame.width, frame.height) == dimensions
            && frame.fps == timeline.base.fps
            && frame.frame == seal.plan.anchor.frame
            && frame.before.len() == expected_bytes
            && frame.after.len() == expected_bytes,
        "Кадры Mix A/B не совпадают с проверенным растром или кадром Program"
    );
    let review = BeatPhaseReview { seal, physical };
    review.revalidate_for(timeline, seam, duration_ms, marker)?;
    check_cancel(cancel)?;
    Ok(review)
}

impl Seal {
    fn from_current(
        timeline: &Timeline,
        seam: u64,
        duration_ms: u64,
        marker: BeatMarker,
    ) -> Result<Self> {
        let scope = beat_phase_physical_scope(timeline, seam, duration_ms)?;
        let plan = current_plan(timeline, seam, scope, marker)?;
        timeline.validate()?;
        Ok(Self {
            seam,
            duration_ms,
            scope,
            snapshot: snapshot(timeline)?,
            plan,
        })
    }

    fn revalidate_for(
        &self,
        timeline: &Timeline,
        seam: u64,
        duration_ms: u64,
        marker: BeatMarker,
    ) -> Result<()> {
        ensure!(
            seam == self.seam && duration_ms == self.duration_ms && marker == self.plan.marker,
            "Стык или выбранная метка изменились после сравнения Mix A/B"
        );
        let scope = beat_phase_physical_scope(timeline, seam, duration_ms)?;
        ensure!(
            scope == self.scope && snapshot(timeline)? == self.snapshot,
            "Монтаж или установленные метки изменились после сравнения Mix A/B; проверьте снова"
        );
        let fresh = current_plan(timeline, seam, scope, marker)?;
        ensure!(
            fresh.marker == self.plan.marker
                && fresh.anchor == self.plan.anchor
                && serde_json::to_vec(&fresh.preset)? == serde_json::to_vec(&self.plan.preset)?,
            "Черновик Mix A/B больше не соответствует проверенной метке"
        );
        Ok(())
    }

    fn stage(&self, before: &Timeline) -> Result<Timeline> {
        let original = before
            .transition_graph(self.seam)
            .context("Нет исходного применённого Mix A/B")?;
        let mut after = before.clone();
        after.set_transition_graph(self.seam, self.duration_ms, self.plan.preset.clone())?;
        after.validate()?;
        authorize_edit(before, &after)?;
        ensure!(
            beat_phase_physical_scope(&after, self.seam, self.duration_ms)? == self.scope,
            "Черновик Mix A/B изменил стык или физический такт Program"
        );
        let mut recovered = after.clone();
        recovered
            .transition_graphs
            .insert(self.seam, original.clone());
        ensure!(
            &recovered == before && snapshot(&recovered)? == self.snapshot,
            "Совмещение с меткой может менять только кривую выбранного стыка"
        );
        Ok(after)
    }
}

fn current_plan(
    timeline: &Timeline,
    seam: u64,
    scope: BeatPhasePhysicalScope,
    marker: BeatMarker,
) -> Result<BeatPhasePlan> {
    validate_beat_markers(&timeline.beat_markers)?;
    ensure!(
        timeline.beat_markers.contains(&marker),
        "Выберите установленную метку ритма текущего монтажа; она удалена, перемещена или из другого проекта"
    );
    let original = timeline
        .transition_graph(seam)
        .context("Сначала примените прямой граф Mix A/B к этому стыку")?;
    plan_beat_phase(
        original,
        marker,
        timeline.base.fps,
        scope.start,
        scope.overlap,
    )
}

fn snapshot(timeline: &Timeline) -> Result<String> {
    catalog_snapshot_digest(timeline).context("Не удалось зафиксировать монтаж для Mix A/B")
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Acquire),
        "Сравнение Mix A/B на метке отменено"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{foundation::graph::TransitionPreset, model::Media};

    fn ordinary() -> Result<(Timeline, u64)> {
        let mut cut = Timeline::default();
        (cut.base.width, cut.base.height, cut.base.fps) = (160, 96, 24);
        let a = cut.append_video(Media {
            path: std::env::temp_dir().join("phase-test-a.mov"),
            duration_ms: 1000,
            has_audio: true,
        })?;
        cut.append_video(Media {
            path: std::env::temp_dir().join("phase-test-b.mov"),
            duration_ms: 1000,
            has_audio: true,
        })?;
        cut.set_transition_graph(a, 500, TransitionPreset::keyframed_mix())?;
        cut.set_beat_markers(vec![
            BeatMarker {
                id: 1,
                sample: 30_035,
            },
            BeatMarker {
                id: 2,
                sample: 34_120,
            },
        ])?;
        Ok((cut, a))
    }

    #[test]
    fn exact_current_marker_and_only_one_graph_change_in_a_detached_stage() -> Result<()> {
        let (cut, a) = ordinary()?;
        let marker = cut.beat_markers[0];
        let sealed = Seal::from_current(&cut, a, 500, marker)?;
        assert_eq!(sealed.plan.anchor.frame, 15);
        assert_eq!(sealed.plan.anchor.frame_sample, 30_000);
        assert_eq!(sealed.plan.anchor.delta_samples, -35);
        let after = sealed.stage(&cut)?;
        assert!(cut.transition_graph(a).unwrap().animation.is_none());
        assert!(after.transition_graph(a).unwrap().animation.is_some());
        assert_eq!(cut.duration_ms(), after.duration_ms());
        assert_eq!(cut.beat_markers, after.beat_markers);
        assert_eq!(cut.base, after.base);
        assert_eq!(cut.transitions, after.transitions);
        assert_eq!(
            plan_beat_phase_for_marker(&cut, a, 500, marker)?.anchor,
            sealed.plan.anchor
        );
        assert!(plan_beat_phase_for_marker(&after, a, 500, marker).is_err());
        Ok(())
    }

    #[test]
    fn stale_bitwise_snapshot_wrong_choice_and_same_id_elsewhere_have_no_authority() -> Result<()> {
        let (cut, a) = ordinary()?;
        let marker = cut.beat_markers[0];
        let sealed = Seal::from_current(&cut, a, 500, marker)?;
        sealed.revalidate_for(&cut, a, 500, marker)?;
        assert!(sealed
            .revalidate_for(&cut, a, 500, cut.beat_markers[1])
            .is_err());
        assert!(plan_beat_phase_for_marker(
            &cut,
            a,
            500,
            BeatMarker {
                id: marker.id,
                sample: marker.sample + 1
            }
        )
        .is_err());
        let mut changed = cut.clone();
        changed.base.clips[0].volume = 0.9;
        let frozen = snapshot(&changed)?;
        assert!(sealed.revalidate_for(&changed, a, 500, marker).is_err());
        assert_eq!(snapshot(&changed)?, frozen);
        let mut moved = cut.clone();
        moved.set_beat_markers(vec![BeatMarker {
            sample: marker.sample + 1,
            ..marker
        }])?;
        assert!(sealed.revalidate_for(&moved, a, 500, marker).is_err());
        let mut missing = cut.clone();
        missing.set_beat_markers(vec![cut.beat_markers[1]])?;
        assert!(sealed.revalidate_for(&missing, a, 500, marker).is_err());
        Ok(())
    }
}
