use anyhow::Result;
use kadrs::{
    branches::BranchStore,
    branches_compare::{MergeKey, MergePlan, MergeStatus},
    catalog_portable::{verify_portable_copy, write_portable_copy},
    foundation::graph::TransitionPreset,
    model::{Clip, Media},
    motion_dna::MotionSourceClock,
    motion_transition::{review_pair, MotionTransition, MotionTransitionSide, SourceStamp},
    recovery::RecoveryStore,
    timeline::{Timeline, TransitionKind},
    track_locks::Lane,
};
use serde_json::Value;
use std::{fs, path::Path, sync::atomic::AtomicBool};

fn options(t: &Timeline, id: u64) -> Result<MotionTransition> {
    let pair = review_pair(t, id)?;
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
        strength: 1.0,
        phase_x: 0.0,
        phase_y: 0.0,
    })
}

// Opaque tiny files exercise wire format, atomic history and media relocation.
// Real FFmpeg input/PTS/render and GUI proof live in independent acceptance.
fn sequence(path: &Path) -> Result<(Timeline, u64, u64)> {
    let mut t = Timeline::default();
    t.base.fps = 24;
    for (i, f) in ["A original.mp4", "B original.mp4"].into_iter().enumerate() {
        let p = path.join(f);
        fs::write(&p, vec![13 + i as u8; 1029])?;
        let id = t.append_video(Media {
            duration_ms: 2617,
            has_audio: true,
            path: p,
        })?;
        assert_eq!(id, (i + 1) as u64);
        t.trim_video(i, 203 + i as u64 * 174, 2394 - i as u64 * 145)?;
    }
    t.set_transition_graph(1, 800, TransitionPreset::sweep())?;
    Ok((t, 1, 2))
}

#[test]
fn v28_requires_typed_motion_and_preserves_old_canonical_bytes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut t, left, right) = sequence(dir.path())?;
    let path = dir.path().join("Project.kadrs");
    t.save(&path)?;
    let original = fs::read(&path)?;
    let old: Value = serde_json::from_slice(&original)?;
    assert_eq!(old["version"], 14);
    assert!(old["timeline"].get("motion_transitions").is_none());
    let measured = options(&t, left)?;
    assert_eq!(measured.b.clip_id, right);
    t.set_motion_transition(left, Some(measured.clone()))?;
    t.save(&path)?;
    let bytes = fs::read(&path)?;
    let mut json: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(json["version"], 28);
    assert_eq!(Timeline::load(&path)?, t);
    assert_eq!(
        Timeline::load(&path)?.motion_transition(left),
        Some(&measured)
    );
    let forged = dir.path().join("Forged.kadrs");
    json["version"] = 27.into();
    fs::write(&forged, serde_json::to_vec(&json)?)?;
    assert!(format!("{:#}", Timeline::load(&forged).unwrap_err()).contains("version 28"));
    json["version"] = 28.into();
    json["timeline"]
        .as_object_mut()
        .unwrap()
        .remove("motion_transitions");
    fs::write(&forged, serde_json::to_vec(&json)?)?;
    assert!(format!("{:#}", Timeline::load(&forged).unwrap_err())
        .contains("requires a measured motion transition"));
    let mut corrupt: Value = serde_json::from_slice(&bytes)?;
    corrupt["timeline"]["motion_transitions"]["1"]["b"]["observed"]["ticks"][2] = 1.into();
    fs::write(&forged, serde_json::to_vec(&corrupt)?)?;
    assert!(Timeline::load(&forged).is_err());
    let mut wrong_owner: Value = serde_json::from_slice(&bytes)?;
    wrong_owner["timeline"]["motion_transitions"]["1"]["a"]["clip_id"] = 3.into();
    fs::write(&forged, serde_json::to_vec(&wrong_owner)?)?;
    assert!(Timeline::load(&forged).is_err());
    let json: Value = serde_json::from_slice(&bytes)?;
    let item = serde_json::to_string(&json["timeline"]["motion_transitions"]["1"])?;
    let raw = String::from_utf8(bytes.clone())?;
    let section = "\"motion_transitions\": {";
    assert_eq!(raw.matches(section).count(), 1);
    let injected = raw.replacen(section, &format!(r#"{section}"1":{item},"#), 1);
    fs::write(&forged, injected)?;
    assert!(format!("{:#}", Timeline::load(&forged).unwrap_err()).contains("Duplicate"));
    t.set_motion_transition(left, None)?;
    t.save(&path)?;
    assert_eq!(fs::read(&path)?, original);
    Ok(())
}

#[test]
fn locks_media_staleness_and_removal_are_fail_closed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut t, left, _) = sequence(dir.path())?;
    let measured = options(&t, left)?;
    let before = t.clone();
    let mut locked = t.clone();
    locked.set_edit_lock(Lane::V1, true)?;
    let frozen = locked.clone();
    assert!(locked
        .set_motion_transition(left, Some(measured.clone()))
        .is_err());
    assert_eq!(locked, frozen);
    let mut malformed = measured.clone();
    malformed.strength = f32::NAN;
    assert!(t.set_motion_transition(left, Some(malformed)).is_err());
    assert_eq!(t, before);
    t.set_motion_transition(left, Some(measured.clone()))?;
    assert_eq!(t.video_spans(), before.video_spans());
    assert_eq!(t.transitions, before.transitions);
    t.trim_video(1, 378, 2249)?;
    assert!(t.motion_transition(left).is_some());
    assert!(!measured.matches_timeline(&t, left));
    t.validate()?;
    let stale = t.clone();
    assert!(t
        .set_motion_transition(left, Some(measured.clone()))
        .is_err());
    assert_eq!(t, stale);
    t.trim_video(1, 377, 2249)?;
    assert!(measured.matches_timeline(&t, left));
    assert!(measured.sources_match(&review_pair(&t, left)?));
    let source = t.base.clips[1].media.path.clone();
    fs::write(&source, vec![15_u8; 1029])?; // same length, changed content
    assert!(!measured.sources_match(&review_pair(&t, left)?));
    let stale_disk = t.clone();
    assert!(t
        .set_motion_transition(left, Some(measured.clone()))
        .is_err());
    assert_eq!(t, stale_disk);
    fs::write(&source, vec![14_u8; 1029])?;
    t.set_transition(left, Some((TransitionKind::Dissolve, 800)))?;
    assert!(t.motion_transition(left).is_none());
    Ok(())
}

#[test]
fn branch_merge_restore_recovery_and_portable_track_the_exact_same_edit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (t, left, _) = sequence(dir.path())?;
    let path = dir.path().join("Branch Example.kadrs");
    t.save(&path)?;
    let original = fs::read(&path)?;
    let store = BranchStore::for_project(&path)?;
    let base = store.snapshot("Unwarped", &t)?;
    let mut next = t.clone();
    let mut measured = options(&t, left)?;
    measured.phase_y = 0.014;
    next.set_motion_transition(left, Some(measured.clone()))?;
    let edited = store.snapshot("Measured phase", &next)?;
    assert_eq!(store.load(base.id)?.1, t);
    assert_eq!(store.load(edited.id)?.1, next);
    assert_eq!(store.restore(edited.id, &t)?.timeline, next);
    let p = MergePlan::compare(Some(&t), &t, &next)?;
    let key = MergeKey::Transition(left);
    let row = p.rows().iter().find(|m| m.key == key).unwrap();
    assert_eq!(row.status, MergeStatus::Incoming);
    assert!(row
        .note
        .as_deref()
        .unwrap_or_default()
        .contains("согласование"));
    assert_eq!(p.apply(&t, &[key])?, next);
    let mut local = next.clone();
    let mut other = measured.clone();
    other.phase_y = -0.015;
    local.set_motion_transition(left, Some(other))?;
    let clash = MergePlan::compare(Some(&t), &local, &next)?;
    assert!(clash
        .rows()
        .iter()
        .any(|r| r.key == key && r.status == MergeStatus::Conflict));
    assert!(clash.apply(&local, &[key]).is_err());
    let recovery = RecoveryStore::for_project(&path)?;
    recovery.snapshot(&next)?;
    assert_eq!(recovery.load()?.unwrap(), next);
    let portable = dir.path().join("Relocated");
    let cancel = AtomicBool::new(false);
    let receipt = write_portable_copy(&next, &portable, &cancel)?;
    assert_eq!(verify_portable_copy(&portable, &cancel)?, receipt);
    assert_eq!(receipt.assets, 2);
    let loaded = Timeline::load(&receipt.project_file)?;
    assert_eq!(loaded.motion_transition(left), Some(&measured));
    assert!(measured.matches_timeline(&loaded, left));
    assert!(measured.sources_match(&review_pair(&loaded, left)?));
    assert_eq!(loaded.video_spans(), t.video_spans());
    assert_ne!(loaded.base.clips[0].media.path, t.base.clips[0].media.path);
    assert_eq!(fs::read(&path)?, original);
    Ok(())
}
