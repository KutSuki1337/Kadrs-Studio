//! Focused authoritative model tests; local fixture bytes exercise storage,
//! not the media/source proof or the compositor's pixel output.
use super::*;
use crate::{
    branches::BranchStore,
    branches_compare::{MergeKey, MergePlan, MergeStatus},
    catalog_portable::{verify_portable_copy, write_portable_copy},
    impact::ImpactPreset,
    motion_dna::MotionProfile,
    motion_transition::SourceStamp,
    recovery::RecoveryStore,
    sdr_lut::CubeLut,
    speed_curve::SpeedKey,
    temporal_brush::{reverse_frame_shadow, BrushPoint},
};
use serde_json::{json, Value};
use std::sync::atomic::AtomicBool;

fn media(dir: &Path, name: &str, duration_ms: u64) -> Result<Media> {
    let path = dir.join(name);
    fs::write(&path, format!("storage only: {name}"))?;
    Ok(Media {
        path,
        duration_ms,
        has_audio: true,
    })
}

fn ordinary(dir: &Path, fps: u32) -> Result<(Timeline, u64, u64)> {
    let mut timeline = Timeline::default();
    timeline.base.fps = fps;
    let left = timeline.append_video(media(dir, "neighbor.mp4", 2000)?)?;
    let target = timeline.append_video(media(dir, "target.mp4", 4000)?)?;
    timeline.trim_video(1, 500, 2500)?;
    timeline.set_gap_before(target, 250)?;
    Ok((timeline, left, target))
}

fn freeze(id: u64) -> TemporalStroke {
    TemporalStroke {
        id,
        start_ms: 200,
        end_ms: 1200,
        mode: TemporalMode::Freeze { anchor_ms: 850 },
        points: vec![BrushPoint { x: 0.4, y: 0.5 }],
        radius: 0.18,
        feather: 0.25,
        strength: 0.7,
    }
}

fn reverse(fps: u32, id: u64, start_frame: u64, end_frame: u64) -> Result<TemporalStroke> {
    let (start_ms, end_ms) = reverse_frame_shadow(fps, start_frame, end_frame)?;
    Ok(TemporalStroke {
        start_ms,
        end_ms,
        mode: TemporalMode::ReverseFrames {
            fps,
            start_frame,
            end_frame,
        },
        ..freeze(id)
    })
}

#[test]
fn exact_authoring_trim_and_clear_preserve_other_clips_at_every_rate() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    for fps in [24, 60, 120] {
        let (mut t, left, owner) = ordinary(tmp.path(), fps)?;
        let prior = freeze(1);
        t.set_temporal_strokes(left, vec![prior.clone()])?;
        let before = t.clone();
        let a = u64::from(fps / 2) + 1;
        let effect = reverse(fps, 6, a, a + 5)?;
        t.validate_temporal_reverse_target(owner, &effect)?;
        t.set_temporal_strokes(owner, vec![effect.clone()])?;
        assert_eq!(t.project_schema_version(), 37);
        assert_eq!(t.base, before.base);
        assert_eq!(t.video_spans(), before.video_spans());
        assert_eq!(t.temporal_strokes_for(left), &[prior.clone()]);
        assert_eq!(t.temporal_strokes_for(owner), &[effect.clone()]);
        let current = t.active_temporal_strokes(&t.base.clips[1]);
        assert_eq!(
            current[0].mode,
            TemporalMode::ReverseFrames {
                fps,
                start_frame: 1,
                end_frame: 6
            }
        );

        let bound = t.clone();
        assert!(t.trim_video(1, 501, 2500).is_err());
        assert!(t.trim_video(1, 750, 2500).is_err());
        assert!(t.split_video(1, 1250).is_err());
        assert!(t.remove_video(1).is_err());
        assert_eq!(t, bound);

        t.trim_video(1, 250, 2250)?;
        let local = t.active_temporal_strokes(&t.base.clips[1]);
        assert_eq!(
            local[0].mode,
            TemporalMode::ReverseFrames {
                fps,
                start_frame: a - u64::from(fps / 4),
                end_frame: a + 5 - u64::from(fps / 4)
            }
        );
        assert_eq!(t.temporal_strokes_for(owner), &[effect.clone()]);
        assert_eq!(t.temporal_strokes_for(left), &[prior]);
        t.set_temporal_strokes(owner, vec![])?;
        assert_eq!(t.project_schema_version(), 13);
        t.split_video(1, 1250)?;
    }
    Ok(())
}

#[test]
fn reverse_exclusivity_connections_and_locks_are_checked_before_mutation() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (mut t, left, owner) = ordinary(tmp.path(), 60)?;
    let r = reverse(60, 4, 31, 36)?;
    let prior = freeze(4);
    t.set_temporal_strokes(owner, vec![prior.clone()])?;
    let first = t.clone();
    assert!(t
        .set_temporal_strokes(owner, vec![prior.clone(), reverse(60, 5, 31, 36)?])
        .is_err());
    assert_eq!(t, first);
    let pulse = ImpactPulse::from_preset(9, 3000, ImpactPreset::default())?;
    t.set_impact_pulses(vec![pulse])?;
    let link = TemporalImpactBinding {
        pulse_id: pulse.id,
        amount_permille: 700,
    };
    t.set_temporal_impact(owner, r.id, Some(link))?;
    let linked = t.clone();
    assert!(t.set_temporal_strokes(owner, vec![r.clone()]).is_err());
    assert_eq!(t, linked);
    t.set_temporal_impact(owner, r.id, None)?;

    t.set_edit_lock(Lane::V1, true)?;
    assert!(t.set_temporal_strokes(owner, vec![r.clone()]).is_err());
    assert_eq!(t.temporal_strokes_for(owner), &[prior]);
    t.set_edit_lock(Lane::V1, false)?;
    t.set_temporal_strokes(owner, vec![r.clone()])?;
    let bound = t.clone();
    assert!(t
        .set_temporal_strokes(left, vec![reverse(60, 6, 9, 15)?])
        .is_err());
    assert!(t.set_temporal_impact(owner, r.id, Some(link)).is_err());
    let follow = TemporalFollow {
        clip_id: owner,
        stroke_id: r.id,
        trim_in_ms: 500,
        trim_out_ms: 2500,
        stroke_start_ms: r.start_ms,
        stroke_end_ms: r.end_ms,
        mode: r.mode,
        reference_ms: r.start_ms,
        seek_ms: 0,
        window_ms: 2000,
        fit_width: 320,
        fit_height: 180,
        profile: MotionProfile {
            samples: vec![],
            similarity: None,
        },
        source: SourceStamp::read(&t.base.clips[1].media.path)?,
        strength: 1.0,
    };
    let err = t
        .set_temporal_follow(owner, r.id, Some(follow))
        .unwrap_err();
    assert!(format!("{err:#}").contains("нельзя привязать"));
    assert_eq!(t, bound);
    t.set_edit_lock(Lane::V1, true)?;
    let locked = t.clone();
    t.validate_temporal_reverse_target(owner, &r)?; // reading/rendering
    assert!(t.set_temporal_strokes(owner, vec![]).is_err());
    let mut weaker = r;
    weaker.strength = 0.2;
    assert!(t.set_temporal_strokes(owner, vec![weaker]).is_err());
    assert_eq!(t, locked);
    Ok(())
}

#[test]
fn reverse_rejects_raw_invalid_and_staged_timing_effect_changes_without_partial_state() -> Result<()>
{
    let tmp = tempfile::tempdir()?;
    let (mut t, left, owner) = ordinary(tmp.path(), 60)?;
    let r = reverse(60, 8, 33, 41)?;
    t.set_temporal_strokes(owner, vec![r.clone()])?;
    let stable = t.clone();
    assert!(t
        .set_primary_retime(owner, Retime::Reverse { speed: 1.0 })
        .is_err());
    let curve = SpeedCurve {
        keys: vec![SpeedKey {
            source_ms: 0,
            speed: 1.7,
            ..Default::default()
        }],
    };
    assert!(t.set_speed_curve(owner, Some(curve)).is_err());
    assert!(t
        .set_motion_blur(
            owner,
            Some(MotionBlur {
                amount: 18,
                ..Default::default()
            })
        )
        .is_err());
    assert!(t
        .set_color_grade(
            owner,
            ColorGrade {
                brightness: 0.1,
                ..Default::default()
            }
        )
        .is_err());

    let mut cut_without_gap = stable.clone();
    cut_without_gap.set_gap_before(owner, 0)?;
    let no_gap = cut_without_gap.clone();
    assert!(cut_without_gap
        .set_transition(left, Some((TransitionKind::Dissolve, 250)))
        .is_err());
    assert_eq!(cut_without_gap, no_gap);
    assert!(t.detach_source_audio(owner, 1, 0).is_err());
    assert_eq!(t, stable);

    let off_grid_gap = t.set_gap_before(owner, 1);
    assert!(off_grid_gap.is_err()); // ordinary program loses one output frame here
    assert_eq!(t, stable);
    let mut raw = stable.clone();
    raw.base.clips[1].blur_frames = 3;
    assert!(raw.validate().is_err());
    raw = stable.clone();
    raw.base.fps = 24;
    assert!(raw.validate().is_err());
    raw = stable.clone();
    raw.track_matte = Some(TrackMatte {
        target_id: 100,
        donor_id: 101,
        mode: TrackMatteMode::Luma,
        strength_per_mille: 900,
    });
    assert!(raw.validate_temporal_reverse_target(owner, &r).is_err());
    raw = stable.clone();
    raw.base.clips.remove(1);
    raw.repair_tracks_fx();
    assert_eq!(raw.temporal_strokes_for(owner), &[r.clone()]);
    assert!(raw.validate().is_err());

    let cube =
        CubeLut::parse(b"LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n")?;
    assert!(t
        .set_v1_sdr_lut(Some(SdrLutApplication {
            clip_id: owner,
            cube,
            strength: 0
        }))
        .is_err());
    assert_eq!(t, stable);
    t.set_color_grade(
        left,
        ColorGrade {
            brightness: 0.1,
            ..Default::default()
        },
    )?;
    assert_eq!(t.temporal_strokes_for(owner), &[r]);
    Ok(())
}

#[test]
fn version_37_roundtrip_old_wire_and_malformed_refusal() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (mut t, legacy_id, owner) = ordinary(root, 120)?;
    t.set_temporal_strokes(legacy_id, vec![freeze(2)])?;
    let path = root.join("project.kadrs");
    t.save(&path)?;
    let original = fs::read(&path)?;
    let prior: Value = serde_json::from_slice(&original)?;
    assert_eq!(prior["version"], 13);
    assert_eq!(Timeline::load(&path)?, t);
    let a = 61;
    let mut r = reverse(120, 3, a, a + 5)?;
    r.strength = 0.0;
    t.set_temporal_strokes(owner, vec![r.clone()])?;
    assert!(t.active_temporal_strokes(&t.base.clips[1]).is_empty());
    t.save(&path)?;
    let correct: Value = serde_json::from_slice(&fs::read(&path)?)?;
    assert_eq!(correct["version"], 37);
    assert_eq!(Timeline::load(&path)?, t);
    let mode = &correct["timeline"]["temporal_strokes"][owner.to_string().as_str()][0]["mode"];
    assert_eq!(
        mode,
        &json!({"ReverseFrames":{"fps":120,"start_frame":61,"end_frame":66}})
    );
    let bad_path = root.join("bad.kadrs");
    for old in [13, 29, 35, 36, 38] {
        let mut changed = correct.clone();
        changed["version"] = json!(old);
        fs::write(&bad_path, serde_json::to_vec(&changed)?)?;
        assert!(Timeline::load(&bad_path).is_err(), "v{old}");
    }
    let mut no_reverse = prior.clone();
    no_reverse["version"] = json!(37);
    fs::write(&bad_path, serde_json::to_vec(&no_reverse)?)?;
    assert!(Timeline::load(&bad_path).is_err());

    let key = owner.to_string();
    let payload = correct["timeline"]["temporal_strokes"][key.as_str()].clone();
    let valid = serde_json::to_string(&correct)?;
    let repeated = valid.replace(
        "\"temporal_strokes\":{",
        &format!("\"temporal_strokes\":{{\"{key}\":{payload},"),
    );
    assert_ne!(repeated, valid);
    fs::write(&bad_path, repeated)?;
    assert!(Timeline::load(&bad_path).is_err());
    let duplicate_member = valid.replace(
        "\"fps\":120,\"start_frame\"",
        "\"fps\":120,\"fps\":120,\"start_frame\"",
    );
    // Canonical Value sort order may put end_frame first; fps and start_frame
    // are adjacent in this variant's named object in either ordering.
    assert_ne!(duplicate_member, valid);
    fs::write(&bad_path, duplicate_member)?;
    assert!(Timeline::load(&bad_path).is_err());
    let mut bad_shadow = correct.clone();
    bad_shadow["timeline"]["temporal_strokes"][key.as_str()][0]["start_ms"] = json!(1000);
    fs::write(&bad_path, serde_json::to_vec(&bad_shadow)?)?;
    assert!(Timeline::load(&bad_path).is_err());
    let mut long_group = correct.clone();
    long_group["timeline"]["temporal_strokes"][key.as_str()] = json!(vec![r; 9]);
    fs::write(&bad_path, serde_json::to_vec(&long_group)?)?;
    assert!(Timeline::load(&bad_path).is_err());
    t.set_temporal_strokes(owner, vec![])?;
    t.save(&path)?;
    assert_eq!(fs::read(&path)?, original);
    Ok(())
}

#[test]
fn genuine_branch_recovery_and_portable_pin_v37_without_selective_rebinding() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (mut t, _, owner) = ordinary(root, 24)?;
    let file = root.join("cut.kadrs");
    let anchor = t
        .save_with_recovery_anchor(&file)?
        .context("missing exact anchor")?;
    let old = fs::read(&file)?;
    let before = t.clone();
    let r = reverse(24, 1, 13, 18)?;
    t.set_temporal_strokes(owner, vec![r.clone()])?;
    let after = t.clone();

    let branch = BranchStore::for_project(&file)?;
    let revision = branch.snapshot("Reverse window", &after)?;
    assert_eq!(branch.load(revision.id)?.1, after);
    let merge = MergePlan::compare(Some(&before), &before, &after)?;
    assert!(merge
        .rows()
        .iter()
        .any(|row| row.key == MergeKey::Other && row.status == MergeStatus::Unsupported));
    assert!(merge.apply(&before, &[MergeKey::Other]).is_err());

    let recovery = RecoveryStore::for_project(&file)?;
    recovery.snapshot_anchored(&anchor, &after)?;
    let staged = recovery.review(false)?.context("missing v37 journal")?;
    assert_eq!(staged.timeline, after);
    assert!(recovery.recheck(&staged)?);
    assert_eq!(fs::read(&file)?, old);

    let cancel = AtomicBool::new(false);
    let archive = root.join("portable");
    let moved = root.join("portable-moved");
    assert_eq!(write_portable_copy(&after, &archive, &cancel)?.assets, 2);
    fs::rename(&archive, &moved)?;
    for clip in &t.base.clips {
        fs::remove_file(&clip.media.path)?;
    }
    let receipt = verify_portable_copy(&moved, &cancel)?;
    let recovered = Timeline::load(&receipt.project_file)?;
    assert_eq!(recovered.project_schema_version(), 37);
    assert_eq!(recovered.temporal_strokes_for(owner), &[r]);
    assert_eq!(recovered.video_spans(), after.video_spans());
    assert!(recovered
        .base
        .clips
        .iter()
        .all(|clip| clip.media.path.starts_with(&moved)));
    Ok(())
}
