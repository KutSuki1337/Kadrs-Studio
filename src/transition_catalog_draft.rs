//! Detached, bounded authoring for one existing V1 overlap. No file access
//! or media proof occurs here; Review owns source identities and rendering.

use crate::{
    catalog_assets::Sha256,
    compose::{canonical_program_frames, catalog_transition_overlap_frames},
    foundation::graph::TransitionPreset,
    timeline::{Timeline, TransitionKind},
    track_locks::{authorize_edit, Lane},
    transition_catalog,
};
use anyhow::{ensure, Context, Result};
use std::io::{self, Write};

const MAX_DURATION_MS: u64 = 30_000;
const MAX_ITEMS: usize = 40;
const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct TransitionCatalogDraft {
    base_digest: String,
    seam: u64,
    duration_ms: u64,
    overlap: (u64, u64),
    program_frames: u64,
    preset: TransitionPreset,
}

impl TransitionCatalogDraft {
    /// Reject oversized capture before an actual UI snapshot or worker job.
    /// Nothing is cloned, hashed, opened, or retained here.
    pub fn preflight_capture(t: &Timeline) -> Result<()> {
        check_scope(t)?;
        stream_snapshot(t, &mut Snapshot::new(None))
    }

    pub fn new(t: &Timeline, seam: u64, recipe_id: &str, feather: f32) -> Result<Self> {
        check_scope(t)?;
        let preset = transition_catalog::get(recipe_id)
            .context("Неизвестный рецепт каталога Transition Lab")?
            .edited(feather)?;
        let base_digest = snapshot_digest(t)?;
        let index = check_seam(t, seam)?;
        t.validate().context("Некорректное состояние таймлайна")?;
        let program_frames = checked_program_frames(t)?;
        let overlap = checked_overlap(t, seam)?;
        let draft = Self {
            base_digest,
            seam,
            duration_ms: t.transitions[index].duration_ms,
            overlap,
            program_frames,
            preset,
        };
        ensure!(
            t.transition_graph(seam) != Some(&draft.preset),
            "Выбранный рецепт с этими параметрами уже установлен"
        );
        // Check that the typed write itself is feasible, including global
        // graph and lock limits, before handing a new draft to Review.
        draft.stage(t, index)?;
        Ok(draft)
    }

    pub fn preset(&self) -> &TransitionPreset {
        &self.preset
    }

    pub fn seam(&self) -> u64 {
        self.seam
    }

    pub fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    pub fn candidate(&self, t: &Timeline) -> Result<Timeline> {
        check_scope(t)?;
        ensure!(
            snapshot_digest(t)? == self.base_digest,
            "Проект изменился после проверки рецепта; создайте новый черновик"
        );
        let index = check_seam(t, self.seam)?;
        t.validate().context("Некорректное состояние таймлайна")?;
        ensure!(
            t.transitions[index].duration_ms == self.duration_ms
                && checked_overlap(t, self.seam)? == self.overlap
                && checked_program_frames(t)? == self.program_frames,
            "Перекрытие изменилось после проверки рецепта"
        );
        self.stage(t, index)
    }

    pub fn apply(&self, t: &mut Timeline) -> Result<()> {
        // No authored state changes before the entire candidate is checked.
        let next = self.candidate(t)?;
        *t = next;
        Ok(())
    }

    fn stage(&self, t: &Timeline, index: usize) -> Result<Timeline> {
        let mut next = t.clone();
        next.set_transition_graph(self.seam, self.duration_ms, self.preset.clone())?;
        next.validate()
            .context("Граф не подходит для этого стыка")?;
        authorize_edit(t, &next)?;
        ensure!(
            next.transitions.get(index).is_some_and(|edge| {
                edge.after_id == self.seam
                    && edge.kind == TransitionKind::Graph
                    && edge.duration_ms == self.duration_ms
            }) && next.transition_graph(self.seam) == Some(&self.preset)
                && checked_overlap(&next, self.seam)? == self.overlap
                && checked_program_frames(&next)? == self.program_frames,
            "Рецепт изменил положение или точную длительность перекрытия"
        );

        // Scrub only the two authorized fields on this local search
        // candidate, check the exact rest, then reinsert the validated ones.
        // No second whole timeline clone is needed for this check.
        let installed =
            std::mem::replace(&mut next.transitions[index], t.transitions[index].clone());
        let graph = next
            .transition_graphs
            .remove(&self.seam)
            .context("Нет сохранённого графа рецепта")?;
        if let Some(before) = t.transition_graphs.get(&self.seam) {
            next.transition_graphs.insert(self.seam, before.clone());
        }
        ensure!(
            snapshot_digest(&next)? == self.base_digest,
            "Рецепт попытался изменить другие данные проекта"
        );
        next.transitions[index] = installed;
        next.transition_graphs.insert(self.seam, graph);
        // Scope cap applies to the output snapshot too, after the new
        // graph's payload has replaced the old one.
        stream_snapshot(&next, &mut Snapshot::new(None))?;
        Ok(next)
    }
}

fn check_scope(t: &Timeline) -> Result<()> {
    ensure!(
        matches!(t.base.fps, 24 | 60 | 120),
        "Каталог Transition Lab поддерживает 24, 60 или 120 кадров/с"
    );
    let count = [
        t.base.clips.len(),
        t.audio.len(),
        t.overlays.len(),
        t.titles.len(),
        t.captions.len(),
        t.scene_clips.len(),
    ]
    .into_iter()
    .fold(0usize, usize::saturating_add);
    ensure!(
        t.base.clips.len() >= 2 && count <= MAX_ITEMS,
        "Каталог Transition Lab требует два клипа V1 и не более {MAX_ITEMS} элементов проекта"
    );
    ensure!(
        t.transitions.len() < t.base.clips.len(),
        "Стыки проекта не соответствуют списку клипов V1"
    );
    ensure!(
        (1..=MAX_DURATION_MS).contains(&t.duration_ms()),
        "Каталог Transition Lab поддерживает проекты до 30 секунд"
    );
    Ok(())
}

/// Targeted, read-only checks. Call the actual compositor window helper
/// only after validating the complete timeline.
fn check_seam(t: &Timeline, seam: u64) -> Result<usize> {
    ensure!(
        t.native_v1.is_none(),
        "Каталог Transition Lab требует обычный V1, не Native V1"
    );
    ensure!(
        !t.track_locks.is_edit_locked(Lane::V1),
        "Снимите блокировку V1 перед применением рецепта"
    );
    let index = t
        .transitions
        .iter()
        .position(|edge| edge.after_id == seam)
        .context("Каталогу нужен существующий стык V1 с перекрытием")?;
    let edge = &t.transitions[index];
    match edge.kind {
        TransitionKind::Dissolve => {}
        TransitionKind::Graph => {
            let installed = t
                .transition_graph(seam)
                .context("У стыка нет существующего графа")?;
            ensure!(
                installed.animation.is_none(),
                "Каталог не заменяет анимированные графы Transition Lab"
            );
            ensure!(
                installed.outgoing_hold.is_none(),
                "Каталог не заменяет сохранённый стоп-кадр A: сначала снимите маску"
            );
        }
        _ => anyhow::bail!("Рецепт заменяет только Dissolve или статический граф Transition Lab"),
    }
    ensure!(
        !t.motion_transitions.contains_key(&seam),
        "Сначала снимите Twin Drift с этого стыка"
    );
    let left = t
        .base
        .clips
        .iter()
        .position(|clip| clip.id == seam)
        .context("Исходящий клип V1 отсутствует")?;
    let right = t
        .base
        .clips
        .get(left + 1)
        .context("Нет соседнего входящего клипа V1")?;
    ensure!(
        t.gap_before(right.id) == 0,
        "Стык каталога должен перекрывать два соседних клипа без зазора"
    );
    for id in [seam, right.id] {
        ensure!(
            t.primary_retime(id).is_identity() && t.speed_curve(id).is_none(),
            "Для каталога оба клипа стыка должны воспроизводиться вперёд на скорости 1×"
        );
        ensure!(
            t.linked_audio_for_video(id).is_none(),
            "Каталог не меняет стыки клипов с отделённым исходным звуком"
        );
    }
    Ok(index)
}

fn checked_overlap(t: &Timeline, seam: u64) -> Result<(u64, u64)> {
    let overlap = catalog_transition_overlap_frames(t, seam)
        .context("Точный интервал перекрытия стыка недоступен")?;
    ensure!(
        overlap.1 >= 2,
        "Перекрытие должно содержать не менее двух кадров"
    );
    Ok(overlap)
}

fn checked_program_frames(t: &Timeline) -> Result<u64> {
    let frames = canonical_program_frames(t)?;
    ensure!(
        frames <= MAX_DURATION_MS * u64::from(t.base.fps) / 1000,
        "Каталог Transition Lab поддерживает до 30 секунд фактически выводимых кадров"
    );
    Ok(frames)
}

fn stream_snapshot(t: &Timeline, sink: &mut Snapshot) -> Result<()> {
    serde_json::to_writer(sink, t)
        .context("Не удалось закрепить ограниченный снимок Transition Lab")
}

fn snapshot_digest(t: &Timeline) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(b"kadrs.transition.catalog-draft.v1\0");
    let mut sink = Snapshot::new(Some(hash));
    stream_snapshot(t, &mut sink)?;
    Ok(sink
        .hash
        .context("В снимке Transition Lab нет SHA")?
        .finish_hex())
}

struct Snapshot {
    remaining: usize,
    hash: Option<Sha256>,
}

impl Snapshot {
    fn new(hash: Option<Sha256>) -> Self {
        Self {
            remaining: MAX_SNAPSHOT_BYTES,
            hash,
        }
    }
}

impl Write for Snapshot {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| io::Error::other("Снимок проекта Transition Lab превышает 16 МиБ"))?;
        if let Some(hash) = &mut self.hash {
            hash.update(bytes);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        branches::BranchStore,
        catalog_portable::{verify_portable_copy, write_portable_copy},
        foundation::graph::{PublishedCurveKey, PublishedField},
        model::Media,
        motion_dna::MotionSourceClock,
        motion_transition::{MotionTransition, MotionTransitionSide, SourceStamp},
        native_v1::NativeV1,
        retime::Retime,
        timeline::{AudioClip, Title},
        transition_catalog::{CATALOG, FEATHER_NODE},
    };
    use serde_json::Value;
    use std::{fs, path::Path, sync::atomic::AtomicBool};

    fn media(root: &Path, name: &str, duration_ms: u64) -> Result<Media> {
        let path = root.join(name);
        fs::write(&path, format!("model and storage fixture for {name}"))?;
        Ok(Media {
            path,
            duration_ms,
            has_audio: true,
        })
    }

    fn cut(root: &Path, fps: u32) -> Result<(Timeline, u64)> {
        let mut t = Timeline::default();
        t.base.fps = fps;
        let seam = t.append_video(media(root, "left.mp4", 2000)?)?;
        t.append_video(media(root, "right.mp4", 2000)?)?;
        t.set_transition(seam, Some((TransitionKind::Dissolve, 250)))?;
        Ok((t, seam))
    }

    #[test]
    fn every_recipe_edits_one_existing_overlap_at_all_rates_with_no_audio_timing_change(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        for fps in [24, 60, 120] {
            let (mut t, seam) = cut(dir.path(), fps)?;
            let side = media(dir.path(), "independent.wav", 1200)?;
            t.audio.push(AudioClip {
                id: t.fresh_id()?,
                path: side.path,
                source_duration_ms: side.duration_ms,
                in_ms: 100,
                out_ms: 1000,
                start_ms: 1400,
                gain: 0.65,
                track: 0,
            });
            let tail = t.append_video(media(dir.path(), "tail.mp4", 2000)?)?;
            let right = t.base.clips[1].id;
            t.set_transition_graph(right, 250, TransitionPreset::sweep())?;
            let before = t.clone();
            let overlap = (u64::from(fps) * 7 / 4, u64::from(fps) / 4);
            assert_eq!(
                catalog_transition_overlap_frames(&before, seam),
                Some(overlap)
            );
            for (i, entry) in CATALOG.iter().enumerate() {
                let feather = 0.025 + i as f32 * 0.04;
                let draft = TransitionCatalogDraft::new(&before, seam, entry.id, feather)?;
                assert_eq!(draft.seam(), seam);
                assert_eq!(draft.duration_ms(), 250);
                assert_eq!(
                    draft
                        .preset()
                        .published_value(FEATHER_NODE, PublishedField::RevealFeather),
                    Some(feather)
                );
                let candidate = draft.candidate(&before)?;
                assert_eq!(candidate.audio, before.audio);
                assert_eq!(candidate.base, before.base);
                assert_eq!(candidate.video_spans(), before.video_spans());
                assert_eq!(candidate.base.clips[2].id, tail);
                assert_eq!(
                    candidate.transition_graph(right),
                    before.transition_graph(right)
                );
                assert_eq!(
                    catalog_transition_overlap_frames(&candidate, seam),
                    Some(overlap)
                );
                assert_eq!(candidate.transition_graph(seam), Some(draft.preset()));

                let mut actual = before.clone();
                draft.apply(&mut actual)?;
                assert_eq!(actual, candidate);
                assert!(draft.apply(&mut actual).is_err());
                assert_eq!(actual, candidate);
                let mut restored = actual;
                restored.set_transition(seam, Some((TransitionKind::Dissolve, 250)))?;
                assert_eq!(restored, before);
            }
        }
        Ok(())
    }

    #[test]
    fn stale_exact_state_recipe_and_bounds_refused_before_the_authorized_edit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut t, seam) = cut(dir.path(), 120)?;
        t.base.clips[0].volume = 0.0;
        TransitionCatalogDraft::preflight_capture(&t)?;
        let draft = TransitionCatalogDraft::new(&t, seam, "pulse-aperture", 0.0)?;
        let original = t.clone();
        for invalid in [f32::NAN, f32::INFINITY, -0.01, 0.251] {
            assert!(TransitionCatalogDraft::new(&t, seam, "pulse-aperture", invalid).is_err());
        }
        assert!(TransitionCatalogDraft::new(&t, seam, "PULSE-APERTURE", 0.1).is_err());
        assert!(TransitionCatalogDraft::new(&t, 900, "pulse-aperture", 0.1).is_err());
        assert_eq!(t, original);
        for edit in [
            |t: &mut Timeline| {
                t.base.clips[0].volume = -0.0;
            },
            |t: &mut Timeline| {
                t.base.width += 2;
            },
            |t: &mut Timeline| {
                t.base.clips[1].media.path.set_file_name("different.mp4");
            },
        ] {
            let mut stale = t.clone();
            edit(&mut stale);
            let bytes = serde_json::to_vec(&stale)?;
            assert!(draft.apply(&mut stale).is_err());
            assert_eq!(serde_json::to_vec(&stale)?, bytes);
        }
        draft.apply(&mut t)?;
        assert!(TransitionCatalogDraft::new(&t, seam, "pulse-aperture", 0.0).is_err());
        let solid = t.transition_graph(seam).unwrap();
        assert_eq!(
            solid.published_value(FEATHER_NODE, PublishedField::RevealFeather),
            Some(0.0)
        );

        let mut big = original.clone();
        for id in 3..=40 {
            big.titles.push(Title {
                id,
                text: "scope cap".into(),
                start_ms: 10,
                end_ms: 40,
                x: 0.5,
                y: 0.5,
                size: 0.3,
                color: [129; 3],
            });
        }
        TransitionCatalogDraft::preflight_capture(&big)?;
        let extra = big.titles[0].clone();
        big.titles.push(Title { id: 41, ..extra });
        assert!(TransitionCatalogDraft::preflight_capture(&big).is_err());
        let mut sink = Snapshot {
            remaining: 4,
            hash: None,
        };
        assert!(stream_snapshot(&original, &mut sink).is_err());
        Ok(())
    }

    #[test]
    fn incompatible_ordinary_transitions_native_or_actually_too_long_refuse() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (t, seam) = cut(dir.path(), 24)?;
        let plan = |t: &Timeline| TransitionCatalogDraft::new(t, seam, "ember-rise", 0.14);

        let mut q = t.clone();
        q.set_transition(seam, Some((TransitionKind::Dissolve, 42)))?;
        assert_eq!(catalog_transition_overlap_frames(&q, seam).unwrap().1, 1);
        assert!(plan(&q).is_err());

        q = t.clone();
        q.set_transition(seam, Some((TransitionKind::PerspectiveFlip, 250)))?;
        assert!(plan(&q).is_err());
        q = t.clone();
        q.set_edit_lock(Lane::V1, true)?;
        assert!(plan(&q).is_err());
        q = t.clone();
        q.set_primary_retime(seam, Retime::Forward { speed: 1.25 })?;
        assert!(plan(&q).is_err());
        q = t.clone();
        q.set_transition(seam, None)?;
        q.detach_source_audio(seam, 1, 0)?;
        assert!(plan(&q).is_err());

        q = t.clone();
        q.base.fps = 30;
        assert!(plan(&q).is_err());
        q = t.clone();
        q.set_transition(seam, None)?;
        q.native_v1 = Some(NativeV1::from_legacy(&q)?);
        assert!(plan(&q).is_err());

        let mut long = Timeline::default();
        long.base.fps = 24;
        let a = long.append_video(media(dir.path(), "first-long.mp4", 15_000)?)?;
        long.append_video(media(dir.path(), "second-long.mp4", 15_248)?)?;
        long.set_transition(a, Some((TransitionKind::Dissolve, 250)))?;
        let tail = long.append_video(media(dir.path(), "one-ms.mp4", 1)?)?;
        long.set_gap_before(tail, 1)?;
        assert_eq!(long.duration_ms(), 30_000);
        assert_eq!(canonical_program_frames(&long)?, 722);
        assert!(TransitionCatalogDraft::new(&long, a, "ember-rise", 0.1).is_err());
        Ok(())
    }

    #[test]
    fn refuses_twin_even_at_zero_strength_and_does_not_flatten_animated_graphs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut t, seam) = cut(dir.path(), 60)?;
        t.set_transition_graph(seam, 500, TransitionPreset::twin_drift())?;
        let fitted = |i: usize, seek_ms: u64| -> Result<MotionTransitionSide> {
            let clip = &t.base.clips[i];
            Ok(MotionTransitionSide {
                clip_id: clip.id,
                in_ms: clip.in_ms,
                out_ms: clip.out_ms,
                seek_ms,
                window_ms: 500,
                fit_width: 320,
                fit_height: 180,
                vx: 0.2,
                vy: 0.0,
                confidence: 0.9,
                residual: 0.0,
                observed: MotionSourceClock {
                    first_pts: 0,
                    time_base_num: 1,
                    time_base_den: 1_000,
                    ticks: vec![0, 100, 200, 300, 400],
                },
                stamp: SourceStamp::read(&clip.media.path)?,
            })
        };
        let twin = MotionTransition {
            fps: 60,
            overlap_ms: 500,
            a: fitted(0, 1500)?,
            b: fitted(1, 0)?,
            strength: 0.0,
            phase_x: 0.0,
            phase_y: 0.0,
        };
        t.set_motion_transition(seam, Some(twin))?;
        let saved = t.clone();
        let error = TransitionCatalogDraft::new(&t, seam, "facet-cross", 0.1).unwrap_err();
        assert!(format!("{error:#}").contains("Twin Drift"));
        assert_eq!(t, saved);
        t.set_motion_transition(seam, None)?;
        let mut animated = transition_catalog::get("facet-cross").unwrap().preset()?;
        animated.set_published_animation(
            FEATHER_NODE,
            PublishedField::RevealFeather,
            Some(vec![
                PublishedCurveKey {
                    at_permille: 0,
                    value: 0.05,
                },
                PublishedCurveKey {
                    at_permille: 1000,
                    value: 0.2,
                },
            ]),
        )?;
        t.set_transition_graph(seam, 500, animated)?;
        let saved = t.clone();
        let error = TransitionCatalogDraft::new(&t, seam, "ember-rise", 0.2).unwrap_err();
        assert!(format!("{error:#}").contains("анимированные"));
        assert_eq!(t, saved);
        Ok(())
    }

    #[test]
    fn unchanged_editable_wire_for_all_presets_and_real_project_branch_portable_paths() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let (mut t, seam) = cut(root, 120)?;
        t.set_transition_graph(seam, 250, TransitionPreset::iris())?;
        let draft = TransitionCatalogDraft::new(&t, seam, "edge-return", 0.194)?;
        let v2 = draft.preset().clone();
        let mut v3 = v2.clone();
        v3.set_published_animation(
            FEATHER_NODE,
            PublishedField::RevealFeather,
            Some(vec![
                PublishedCurveKey {
                    at_permille: 0,
                    value: 0.04,
                },
                PublishedCurveKey {
                    at_permille: 1000,
                    value: 0.19,
                },
            ]),
        )?;
        for (i, preset) in [TransitionPreset::iris(), v2, v3].iter().enumerate() {
            let path = root.join(format!("legacy-v{}.ktransition", i + 1));
            preset.save_new(&path)?;
            let wire: Value = serde_json::from_slice(&fs::read(&path)?)?;
            assert_eq!(wire["version"], i + 1);
            assert!(wire.get("recipe_id").is_none());
            assert_eq!(&TransitionPreset::load(&path)?, preset);
        }
        let project = root.join("studio.kadrs");
        t.save(&project)?;
        let old_wire = fs::read(&project)?;
        let branches = BranchStore::for_project(&project)?;
        let before = t.clone();
        let old = branches.snapshot("Base", &before)?;
        draft.apply(&mut t)?;
        let changed = branches.snapshot("Edited offline recipe", &t)?;
        assert_eq!(branches.load(old.id)?.1, before);
        assert_eq!(branches.load(changed.id)?.1, t);
        assert_eq!(fs::read(&project)?, old_wire);
        let new = root.join("edited.kadrs");
        t.save(&new)?;
        assert_eq!(Timeline::load(&new)?, t);
        let wire: Value = serde_json::from_slice(&fs::read(&new)?)?;
        assert_eq!(wire["version"], 31); // Existing published-parameter schema.

        let cancel = AtomicBool::new(false);
        let bundle = root.join("portable");
        let moved = root.join("moved");
        assert_eq!(write_portable_copy(&t, &bundle, &cancel)?.assets, 2);
        fs::rename(&bundle, &moved)?;
        for clip in &t.base.clips {
            fs::remove_file(&clip.media.path)?;
        }
        let receipt = verify_portable_copy(&moved, &cancel)?;
        let reloaded = Timeline::load(&receipt.project_file)?;
        assert_eq!(reloaded.video_spans(), t.video_spans());
        assert_eq!(reloaded.transition_graph(seam), Some(draft.preset()));
        Ok(())
    }
}
