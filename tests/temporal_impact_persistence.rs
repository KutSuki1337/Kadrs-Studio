use anyhow::Result;
use kadrs::{
    branches::BranchStore,
    branches_compare::{MergeKey, MergePlan, MergeStatus},
    catalog_portable::{verify_portable_copy, write_portable_copy},
    impact::{ImpactPreset, ImpactPulse},
    model::Media,
    recovery::RecoveryStore,
    retime::Retime,
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    temporal_impact::TemporalImpactBinding,
    timeline::Timeline,
    track_locks::{authorize_edit, Lane},
};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

const STROKE: u64 = 5;
const OTHER_STROKE: u64 = 9;
const LINKED: u64 = 83;
const OTHER: u64 = 37;
const DRIVE: TemporalImpactBinding = TemporalImpactBinding {
    pulse_id: LINKED,
    amount_permille: 667,
};

fn fixture(root: &Path) -> Result<(Timeline, u64, PathBuf)> {
    let source = root.join("свой клип.mp4");
    // Storage suite validates identity/bytes without pretending synthetic
    // opaque bytes decode as a movie; the separate native/media suite does.
    fs::write(&source, b"immutable authored asset bytes")?;
    let mut timeline = Timeline::default();
    timeline.base.fps = 60;
    let clip = timeline.append_video(Media {
        path: source.clone(),
        duration_ms: 3_200,
        has_audio: true,
    })?;
    timeline.trim_video(0, 320, 2_700)?;
    timeline.set_gap_before(clip, 209)?;
    let brush = TemporalStroke {
        id: STROKE,
        start_ms: 450,
        end_ms: 2_000,
        mode: TemporalMode::Freeze { anchor_ms: 1333 },
        points: vec![BrushPoint { x: 0.53, y: 0.42 }],
        radius: 0.14,
        feather: 0.15,
        strength: 0.89,
    };
    timeline.set_temporal_strokes(
        clip,
        vec![
            brush.clone(),
            TemporalStroke {
                id: OTHER_STROKE,
                mode: TemporalMode::Delay { delay_ms: 211 },
                ..brush
            },
        ],
    )?;
    timeline.set_impact_pulses(vec![
        ImpactPulse::from_preset(OTHER, 12719, ImpactPreset::default())?,
        ImpactPulse::from_preset(LINKED, 49_007, ImpactPreset::default())?,
    ])?;
    timeline.validate()?;
    Ok((timeline, clip, source))
}

#[test]
fn v30_only_when_linked_strict_keys_migration_and_back_to_old_exact_bytes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (mut t, clip, _) = fixture(tmp.path())?;
    let p = tmp.path().join("Монтаж.kadrs");
    t.save(&p)?;
    let old = fs::read(&p)?;
    let j: Value = serde_json::from_slice(&old)?;
    assert_eq!(j["version"], 13);
    assert!(j["timeline"].get("temporal_impacts").is_none());
    assert_eq!(Timeline::load(&p)?, t);
    let original = t.clone();
    t.set_temporal_impact(clip, STROKE, Some(DRIVE))?;
    let linked = t.clone();
    assert_eq!(t.impact_pulses, original.impact_pulses);
    assert_eq!(t.temporal_strokes, original.temporal_strokes);
    assert_eq!(t.temporal_follows, original.temporal_follows);
    assert_eq!(t.base, original.base);
    assert_eq!(t.video_spans(), original.video_spans());
    assert_eq!(
        t.impact_canvas_end_sample(),
        original.impact_canvas_end_sample()
    );
    assert_eq!(t.detached_audio, original.detached_audio);
    t.save(&p)?;
    let j: Value = serde_json::from_slice(&fs::read(&p)?)?;
    assert_eq!(j["version"], 30);
    let clip_key = clip.to_string();
    let stroke_key = STROKE.to_string();
    assert_eq!(
        j["timeline"]["temporal_impacts"][&clip_key][&stroke_key],
        json!({"pulse_id":LINKED,"amount_permille":667})
    );
    assert_eq!(Timeline::load(&p)?, linked);
    let bad = tmp.path().join("wrong.kadrs");
    for update in [json!(0), json!(1001), json!(555.1), json!(null), json!(-1)] {
        let mut outside = j.clone();
        outside["timeline"]["temporal_impacts"][&clip_key][&stroke_key]["amount_permille"] = update;
        fs::write(&bad, serde_json::to_vec(&outside)?)?;
        assert!(Timeline::load(&bad).is_err());
    }
    for invalid in [
        json!({}),
        json!({"1":{}}),
        json!({"999":{"5":{"pulse_id":LINKED,"amount_permille":700}}}),
        json!({"1":{"999":{"pulse_id":LINKED,"amount_permille":700}}}),
        json!({"1":{"5":{"pulse_id":999,"amount_permille":700}}}),
        json!({"1":{"5":{"pulse_id":LINKED,"amount_permille":700,"phase_shift_ms":3}}}),
    ] {
        let mut outside = j.clone();
        outside["timeline"]["temporal_impacts"] = invalid;
        fs::write(&bad, serde_json::to_vec(&outside)?)?;
        assert!(Timeline::load(&bad).is_err());
    }
    let mut missing = j.clone();
    missing["timeline"]
        .as_object_mut()
        .unwrap()
        .remove("temporal_impacts");
    fs::write(&bad, serde_json::to_vec(&missing)?)?;
    assert!(format!("{:#}", Timeline::load(&bad).unwrap_err())
        .contains("requires a Temporal Brush Impact binding"));
    let mut older = j.clone();
    older["version"] = 29.into();
    fs::write(&bad, serde_json::to_vec(&older)?)?;
    assert!(
        format!("{:#}", Timeline::load(&bad).unwrap_err()).contains("requires timeline version 30")
    );
    let wire = serde_json::to_string(&j)?;
    let marker = r#""temporal_impacts":{"1":{"#;
    assert_eq!(wire.matches(marker).count(), 1);
    let duplicate_link = wire.replacen(
        marker,
        &format!(r#"{marker}"5":{{"amount_permille":667,"pulse_id":{LINKED}}},"#),
        1,
    );
    fs::write(&bad, duplicate_link)?;
    assert!(format!("{:#}", Timeline::load(&bad).unwrap_err()).contains("duplicate"));
    let groups = format!(
        r#""temporal_impacts":{{"1":{{"5":{{"amount_permille":667,"pulse_id":{LINKED}}}}},"1":{{"#
    );
    fs::write(&bad, wire.replacen(marker, &groups, 1))?;
    assert!(format!("{:#}", Timeline::load(&bad).unwrap_err()).contains("duplicate"));
    t.set_temporal_impact(clip, STROKE, None)?;
    t.save(&p)?;
    assert_eq!(fs::read(&p)?, old);
    Ok(())
}

#[test]
fn stable_ownership_split_disabling_and_v1_lock_are_non_destructive() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut t, clip, _) = fixture(dir.path())?;
    let initial = t.clone();
    assert!(t
        .set_temporal_impact(
            clip,
            STROKE,
            Some(TemporalImpactBinding {
                pulse_id: 1_000,
                ..DRIVE
            })
        )
        .is_err());
    assert!(t.set_temporal_impact(clip, 100, Some(DRIVE)).is_err());
    assert_eq!(t, initial);
    t.set_temporal_impact(clip, STROKE, Some(DRIVE))?;
    t.set_temporal_impact(
        clip,
        OTHER_STROKE,
        Some(TemporalImpactBinding {
            pulse_id: OTHER,
            ..DRIVE
        }),
    )?;
    let bound = t.clone();
    let mut locked = t.clone();
    locked.set_edit_lock(Lane::V1, true)?;
    let before = locked.clone();
    assert!(locked.set_temporal_impact(clip, STROKE, None).is_err());
    assert!(locked
        .set_temporal_impact(
            clip,
            STROKE,
            Some(TemporalImpactBinding {
                amount_permille: 9,
                ..DRIVE
            })
        )
        .is_err());
    let mut pulses = before.impact_pulses.clone();
    pulses
        .iter_mut()
        .find(|pulse| pulse.id == LINKED)
        .unwrap()
        .hold_samples += 1;
    assert!(locked.set_impact_pulses(pulses).is_err());
    let mut altered = before.clone();
    altered
        .impact_pulses
        .iter_mut()
        .find(|pulse| pulse.id == LINKED)
        .unwrap()
        .intensity = 0.1;
    assert!(authorize_edit(&locked, &altered).is_err());
    assert_eq!(locked, before);
    let mut harmless = before.impact_pulses.clone();
    let k = harmless
        .iter_mut()
        .find(|pulse| pulse.id == LINKED)
        .unwrap();
    k.flash = 0.11;
    k.duck = 0.24;
    locked.set_impact_pulses(harmless)?;
    assert_eq!(locked.temporal_impacts, before.temporal_impacts);
    assert!(locked.set_impact_pulses(vec![]).is_err());
    let copy_id = t.split_video(0, 1_200)?;
    assert_ne!(clip, copy_id);
    assert_eq!(t.temporal_impact(copy_id, STROKE), Some(DRIVE));
    assert_eq!(
        t.temporal_impact(copy_id, OTHER_STROKE).unwrap().pulse_id,
        OTHER
    );
    assert_eq!(t.impact_pulses, bound.impact_pulses);
    t.set_primary_retime(copy_id, Retime::Forward { speed: 2.0 })?;
    assert!(!t.temporal_enabled(copy_id));
    assert_eq!(t.temporal_impact(copy_id, STROKE), Some(DRIVE));
    assert!(t
        .set_temporal_impact(
            copy_id,
            STROKE,
            Some(TemporalImpactBinding {
                amount_permille: 10,
                ..DRIVE
            })
        )
        .is_err());
    let remain: Vec<_> = t
        .impact_pulses
        .iter()
        .filter(|pulse| pulse.id != LINKED)
        .copied()
        .collect();
    t.set_impact_pulses(remain)?;
    assert_eq!(t.temporal_impact(clip, STROKE), None);
    assert_eq!(t.temporal_impact(copy_id, STROKE), None);
    assert_eq!(
        t.temporal_impact(copy_id, OTHER_STROKE).unwrap().pulse_id,
        OTHER
    );
    t.set_impact_pulses(bound.impact_pulses)?;
    assert_eq!(t.temporal_impact(copy_id, STROKE), None);
    t.set_temporal_strokes(clip, vec![])?;
    assert!(!t.temporal_impacts.contains_key(&clip));
    t.remove_video(1)?;
    assert!(t.temporal_impacts.is_empty());
    t.validate()?;
    Ok(())
}

#[test]
fn branches_recovery_portable_keep_link_but_selective_merge_never_invents_it() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (old, id, source) = fixture(tmp.path())?;
    let path = tmp.path().join("История.kadrs");
    old.save(&path)?;
    let saved = fs::read(&path)?;
    let store = BranchStore::for_project(&path)?;
    let previous = store.snapshot("Без огибающей", &old)?;
    let mut bound = old.clone();
    bound.set_temporal_impact(id, STROKE, Some(DRIVE))?;
    let new = store.snapshot("С огибающей", &bound)?;
    assert_eq!(store.load(new.id)?.1, bound);
    assert_eq!(store.restore(new.id, &old)?.timeline, bound);
    let plan = MergePlan::compare(Some(&old), &old, &bound)?;
    assert!(plan
        .rows()
        .iter()
        .any(|row| row.key == MergeKey::Other && row.status == MergeStatus::Unsupported));
    assert!(plan.apply(&old, &[MergeKey::Other]).is_err());
    assert!(store
        .snapshot_child("Не объединяется", &bound, previous.id)
        .is_err());
    let db = RecoveryStore::for_project(&path)?;
    db.snapshot(&bound)?;
    assert_eq!(db.load()?.unwrap(), bound);
    let flag = AtomicBool::new(false);
    let portable = tmp.path().join("переносимый проект");
    let info = write_portable_copy(&bound, &portable, &flag)?;
    assert_eq!(verify_portable_copy(&portable, &flag)?, info);
    assert_eq!(info.assets, 1);
    let relocated = tmp.path().join("другая папка");
    fs::rename(&portable, &relocated)?;
    fs::rename(&source, tmp.path().join("выведен старый медиафайл.mp4"))?;
    let got = verify_portable_copy(&relocated, &flag)?;
    let copy = Timeline::load(&got.project_file)?;
    assert_eq!(copy.temporal_impact(id, STROKE), Some(DRIVE));
    assert_eq!(copy.impact_pulses, bound.impact_pulses);
    assert_eq!(copy.temporal_strokes, bound.temporal_strokes);
    assert_eq!(copy.video_spans(), bound.video_spans());
    assert_eq!(fs::read(&path)?, saved);
    assert!(copy.base.clips[0].media.path.starts_with(&relocated));
    Ok(())
}
