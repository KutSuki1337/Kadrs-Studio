use anyhow::Result;
use kadrs::{
    branches::BranchStore,
    branches_compare::{MergeKey, MergePlan, MergeStatus},
    catalog_portable::{verify_portable_copy, write_portable_copy},
    foundation::graph::{
        NodeId, PublishedCurveKey, PublishedField, PublishedParameter, TransitionPreset,
    },
    model::{Clip, Media},
    motion_dna::MotionSourceClock,
    motion_transition::{review_pair, MotionTransition, MotionTransitionSide, SourceStamp},
    recovery::RecoveryStore,
    timeline::Timeline,
    track_locks::Lane,
};
use serde_json::Value;
use std::{fs, path::Path, sync::atomic::AtomicBool};

const TARGET: NodeId = NodeId(5);
const FIELD: PublishedField = PublishedField::RevealFeather;
const INITIAL_LENGTH: u64 = 800;

fn fixture(dir: &Path) -> Result<Timeline> {
    let mut t = Timeline::default();
    t.base.fps = 24;
    t.base.width = 640;
    t.base.height = 360;
    for (i, name) in ["До стыка.mp4", "После стыка.mp4", "Независимый.mp4"]
        .into_iter()
        .enumerate()
    {
        let p = dir.join(name);
        // Opaque independently hashed sentinels verify local path preservation;
        // real FFmpeg media, PTS, and PCM are separate acceptance.
        fs::write(&p, vec![13 + i as u8; 1_029])?;
        let id = t.append_video(Media {
            path: p,
            has_audio: true,
            duration_ms: 2_617,
        })?;
        assert_eq!(id, i as u64 + 1);
        t.trim_video(i, 203 + i as u64 * 174, 2_394 - i as u64 * 145)?;
    }
    let mut preset = TransitionPreset::sweep();
    preset.publish_parameter(PublishedParameter {
        node: TARGET,
        field: FIELD,
        label: "Мягкость края".into(),
    })?;
    assert_eq!(preset.version, 2);
    t.set_transition_graph(1, INITIAL_LENGTH, preset)?;
    t.validate()?;
    Ok(t)
}

fn curve_keys() -> Vec<PublishedCurveKey> {
    [(0, 0.0), (247, 0.02), (691, 0.22), (1000, 0.0)]
        .into_iter()
        .map(|(at_permille, value)| PublishedCurveKey { at_permille, value })
        .collect()
}

fn animated(t: &Timeline) -> Result<TransitionPreset> {
    let mut preset = t.transition_graph(1).unwrap().clone();
    preset.set_published_animation(TARGET, FIELD, Some(curve_keys()))?;
    assert_eq!(preset.version, 3);
    Ok(preset)
}

fn read(p: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(p)?)?)
}

fn review_fixture(t: &Timeline) -> Result<MotionTransition> {
    let pair = review_pair(t, 1)?;
    let side = |clip: &Clip, left: bool| -> Result<MotionTransitionSide> {
        Ok(MotionTransitionSide {
            clip_id: clip.id,
            in_ms: clip.in_ms,
            out_ms: clip.out_ms,
            seek_ms: if left {
                clip.out_ms - pair.overlap_ms
            } else {
                clip.in_ms
            },
            window_ms: pair.overlap_ms,
            fit_width: if left { 320 } else { 240 },
            fit_height: 180,
            vx: if left { 0.082 } else { -0.04 },
            vy: if left { -0.01 } else { 0.03 },
            confidence: 0.84,
            residual: 0.001,
            observed: MotionSourceClock {
                time_base_num: 1,
                time_base_den: 90_000,
                first_pts: 3370,
                ticks: vec![0, 7510, 15010, 22517, 30031, 37522, 45030, 52545, 60040],
            },
            stamp: SourceStamp::read(&clip.media.path)?,
        })
    };
    Ok(MotionTransition {
        fps: t.base.fps,
        overlap_ms: pair.overlap_ms,
        a: side(pair.a, true)?,
        b: side(pair.b, false)?,
        strength: 0.0,
        phase_x: 0.0,
        phase_y: 0.0,
    })
}

#[test]
fn v32_is_exactly_conditional_while_clear_restores_old_preset_and_project_bytes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let before = fixture(dir.path())?;
    let p = dir.path().join("Стык с ключами.kadrs");
    before.save(&p)?;
    let before_bytes = fs::read(&p)?;
    let before_shape = read(&p)?;
    assert_eq!(before_shape["version"], 31);
    let mut after = before.clone();
    let a = animated(&before)?;
    after.set_transition_graph(1, INITIAL_LENGTH, a.clone())?;
    after.save(&p)?;
    let shape = read(&p)?;
    assert_eq!(shape["version"], 32);
    assert_eq!(Timeline::load(&p)?, after);
    assert_eq!(before.duration_ms(), after.duration_ms());
    assert_eq!(before.video_spans(), after.video_spans());
    assert_eq!(before.transitions, after.transitions);
    assert_eq!(before.base, after.base);
    assert_eq!(before.audio, after.audio);
    let mut normalized = shape.clone();
    normalized["version"] = 31.into();
    let stored = normalized["timeline"]["transition_graphs"]["1"]
        .as_object_mut()
        .unwrap();
    assert_eq!(
        stored.remove("animation").unwrap()["keys"][2]["at_permille"],
        691
    );
    stored.insert("version".to_owned(), 2.into());
    assert_eq!(normalized, before_shape);

    let mut forged = shape;
    forged["version"] = 31.into();
    let bad = dir.path().join("Ошибка.kadrs");
    fs::write(&bad, serde_json::to_vec(&forged)?)?;
    assert!(
        format!("{:#}", Timeline::load(&bad).unwrap_err()).contains("require timeline version 32")
    );
    let mut missing = before_shape;
    missing["version"] = 32.into();
    fs::write(&bad, serde_json::to_vec(&missing)?)?;
    assert!(format!("{:#}", Timeline::load(&bad).unwrap_err())
        .contains("requires an animated Transition Lab parameter"));

    let mut cleared = a.clone();
    cleared.set_published_animation(TARGET, FIELD, None)?;
    assert_eq!(cleared, *before.transition_graph(1).unwrap());
    let expected_value = a.published_value(TARGET, FIELD);
    assert_eq!(cleared.published_value(TARGET, FIELD), expected_value);
    after.set_transition_graph(1, INITIAL_LENGTH, cleared)?;
    after.save(&p)?;
    assert_eq!(fs::read(&p)?, before_bytes);
    Ok(())
}

#[test]
fn split_and_twin_conflicts_refuse_atomically_without_removing_sources_or_curves() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let baseline = fixture(dir.path())?;
    let mut t = baseline.clone();
    let candidate = animated(&t)?;
    let drift = review_fixture(&t)?;
    let a_out = t.base.clips[0].out_ms;
    let b_in = t.base.clips[1].in_ms;

    t.set_motion_transition(1, Some(drift.clone()))?;
    let frozen = t.clone();
    assert!(t
        .set_transition_graph(1, INITIAL_LENGTH, candidate.clone())
        .is_err());
    assert_eq!(t, frozen);
    t.set_motion_transition(1, None)?;
    t.set_transition_graph(1, INITIAL_LENGTH, candidate.clone())?;
    let frozen = t.clone();
    assert!(t.set_motion_transition(1, Some(drift.clone())).is_err());
    assert_eq!(t, frozen);
    let mut forged = t.clone();
    forged.motion_transitions.insert(1, drift);
    assert!(
        format!("{:#}", forged.validate().unwrap_err())
            .contains("Twin Drift requires a compatible static graph or direct A/B Mix curve on V1 seam 1")
    );

    // Test at the two exact source overlap edges, and a millisecond to
    // either side: this first cut policy explicitly refuses the whole pair.
    for (clip, edge) in [(0, a_out - INITIAL_LENGTH), (1, b_in + INITIAL_LENGTH)] {
        for at in [edge - 1, edge, edge + 1] {
            assert!(format!("{:#}", t.split_video(clip, at).unwrap_err())
                .contains("Сначала снимите анимацию"));
            assert_eq!(t, frozen);
        }
    }

    let third_in = t.base.clips[2].in_ms;
    let duration = t.duration_ms();
    t.split_video(2, third_in + 500)?;
    assert_eq!(t.transition_graph(1), Some(&candidate));
    assert_eq!(t.duration_ms(), duration);
    for fps in [24, 60, 120] {
        let mut adjusted = t.clone();
        adjusted.base.fps = fps;
        adjusted.set_transition_graph(1, 637, candidate.clone())?;
        adjusted.validate()?;
        assert_eq!(adjusted.transition_graph(1), Some(&candidate));
    }
    let mut old_split = baseline;
    let i = old_split.base.clips[0].in_ms;
    let old = old_split.transition_graph(1).unwrap().clone();
    let right = old_split.split_video(0, i + 400)?;
    assert_eq!(old_split.transition_graph(right), Some(&old));
    Ok(())
}

#[test]
fn branches_recovery_portable_and_locks_preserve_the_same_curve_and_input_identity() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let before = fixture(dir.path())?;
    let p = dir.path().join("Оригинал.kadrs");
    before.save(&p)?;
    let sealed = fs::read(&p)?;
    let branch = BranchStore::for_project(&p)?;
    let parent = branch.snapshot("Статический параметр", &before)?;
    let target = animated(&before)?;
    let mut after = before.clone();
    after.set_transition_graph(1, INITIAL_LENGTH, target.clone())?;
    let rev = branch.snapshot("Проверенная кривая", &after)?;
    assert_eq!(branch.load(rev.id)?.1, after);
    assert_eq!(branch.restore(rev.id, &before)?.timeline, after);
    assert!(branch
        .snapshot_child("Не выдавать за scope v0.40", &after, parent.id)
        .is_err());
    let plan = MergePlan::compare(Some(&before), &before, &after)?;
    let key = MergeKey::Transition(1);
    let row = plan.rows().iter().find(|r| r.key == key).unwrap();
    assert_eq!(row.status, MergeStatus::Incoming);
    assert!(row.incoming.contains("ключей: 4"));
    assert!(row
        .note
        .as_ref()
        .is_some_and(|s| s.contains("кривая ручки")));
    assert_eq!(plan.apply(&before, &[key])?, after);

    let mut locked = before.clone();
    locked.set_edit_lock(Lane::V1, true)?;
    let before_locked = locked.clone();
    assert!(locked
        .set_transition_graph(1, INITIAL_LENGTH, target.clone())
        .is_err());
    assert_eq!(locked, before_locked);

    let asr_cancel = AtomicBool::new(false);
    let recovery = RecoveryStore::for_project(&p)?;
    recovery.snapshot(&after)?;
    assert_eq!(recovery.load()?.unwrap(), after);
    let stage = dir.path().join("Переносимая версия");
    let original = write_portable_copy(&after, &stage, &asr_cancel)?;
    assert_eq!(verify_portable_copy(&stage, &asr_cancel)?, original);
    let relocated = dir.path().join("Другой путь");
    fs::rename(&stage, &relocated)?;
    for clip in &before.base.clips {
        fs::remove_file(&clip.media.path)?;
    }
    let final_path = verify_portable_copy(&relocated, &asr_cancel)?.project_file;
    assert_eq!(read(&final_path)?["version"], 32);
    let restored = Timeline::load(&final_path)?;
    assert_eq!(restored.transition_graph(1), Some(&target));
    assert_eq!(restored.video_spans(), after.video_spans());
    assert!(restored
        .base
        .clips
        .iter()
        .all(|c| c.media.path.starts_with(&relocated)));
    assert_eq!(fs::read(&p)?, sealed);
    Ok(())
}
