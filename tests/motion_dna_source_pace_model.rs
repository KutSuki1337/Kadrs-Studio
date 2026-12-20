//! Model/wire and durable state coverage only. The tiny fixed media bytes
//! used by the Portable case are not render/decoder fixtures.
use anyhow::{Context, Result};
use kadrs::{
    branches::BranchStore,
    branches_compare::{MergeKey, MergePlan, MergeStatus},
    catalog_portable::{verify_portable_copy, write_portable_copy},
    model::Media,
    motion_dna::{
        self, MotionBinding, MotionProfile, MotionQuality, MotionSample, MotionSimilarity,
        MotionSourceClock, SimilaritySample,
    },
    pip_chroma::PipChromaKey,
    recovery::RecoveryStore,
    scene3d::SceneId,
    scene3d_motion::SceneCameraKey,
    scene_mesh::{MeshTriangle, SceneMesh},
    scene_rig::{
        RigChannel, RigInfluence, RigInterpolation, RigJoint, RigKey, RigLocal, RigNode,
        RigProperty, SceneRig,
    },
    timeline::{Overlay, Timeline, TrackKind, TrackMatte, TrackMatteMode, MAX_MOTION_BINDINGS},
    track_locks::{authorize_edit, Lane},
};
use serde_json::{json, Value};
use std::{fs, path::Path, sync::atomic::AtomicBool};

fn binding(preset_version: u32) -> MotionBinding {
    let source_ticks = [0, 9_970, 66_613];
    MotionBinding {
        profile: MotionProfile {
            samples: [
                (0, 0.0, MotionQuality::Anchor, 1.0),
                (100, 0.13, MotionQuality::Measured, 0.82),
                (666, 0.22, MotionQuality::Measured, 0.75),
            ]
            .into_iter()
            .map(|(at_ms, x, quality, confidence)| MotionSample {
                at_ms,
                x,
                y: x * 0.5,
                confidence,
                quality,
            })
            .collect(),
            similarity: (preset_version >= 2).then(|| MotionSimilarity {
                samples: [(0.0, 0.0), (0.1, -8.0), (0.2, 14.0)]
                    .into_iter()
                    .map(|(log2_zoom, roll_deg)| SimilaritySample {
                        log2_zoom,
                        roll_deg,
                    })
                    .collect(),
                translation_enabled: true,
                zoom_enabled: true,
                roll_enabled: true,
                source_clock: (preset_version >= 3).then(|| MotionSourceClock {
                    time_base_num: 1,
                    time_base_den: 100_000,
                    first_pts: 317,
                    ticks: source_ticks.to_vec(),
                }),
            }),
        },
        strength: 1.25,
    }
}

fn ordinary(dir: &Path) -> Result<(Timeline, u64)> {
    let mut cut = Timeline::default();
    (cut.base.width, cut.base.height, cut.base.fps) = (320, 180, 24);
    cut.append_video(Media {
        path: dir.join("Underlying movie.mp4"),
        duration_ms: 2_500,
        has_audio: false,
    })?;
    let id = cut.fresh_id()?;
    cut.overlays.push(Overlay {
        id,
        media: Media {
            path: dir.join("Visible layer.mp4"),
            duration_ms: 2_500,
            has_audio: false,
        },
        in_ms: 250,
        out_ms: 750,
        start_ms: 500,
        x: 0.25,
        y: 0.25,
        width: 0.4,
        opacity: 1.0,
    });
    cut.validate()?;
    Ok((cut, id))
}

fn save(cut: &Timeline, path: &Path) -> Result<(Vec<u8>, Value)> {
    cut.save(path)?;
    let raw = fs::read(path)?;
    let wire = serde_json::from_slice(&raw)?;
    Ok((raw, wire))
}

fn reject_wire(path: &Path, wire: &Value) -> Result<()> {
    fs::write(path, serde_json::to_vec(wire)?)?;
    assert!(Timeline::load(path).is_err());
    Ok(())
}

#[test]
fn explicit_pace_preserves_legacy_wire_and_detached_preset() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (mut cut, id) = ordinary(root.path())?;
    let path = root.path().join("Source pace.kadrs");
    for (profile, project) in [(1, 10), (2, 26), (3, 27)] {
        cut.set_motion_binding(id, Some(binding(profile)))?;
        let (raw, wire) = save(&cut, &path)?;
        assert_eq!(wire["version"], project);
        assert!(wire["timeline"].get("motion_source_paced").is_none());
        assert_eq!(save(&Timeline::load(&path)?, &path)?.0, raw);
    }
    let old = cut.clone();
    let (fit_bytes, _) = save(&old, &path)?;
    let preset = root.path().join("Original reference.kmotion");
    motion_dna::write_new(&preset, &binding(3).profile)?;
    let preset_bytes = fs::read(&preset)?;
    let authored = MotionBinding {
        profile: motion_dna::read(&preset)?,
        strength: binding(3).strength,
    };
    cut.set_motion_binding_with_pacing(id, Some(authored.clone()), true)?;
    assert!(cut.motion_source_paced(id));
    assert_eq!(cut.motion_binding(id), old.motion_binding(id));
    assert_eq!(cut.base, old.base);
    assert_eq!(cut.overlays, old.overlays);
    assert_eq!(cut.duration_ms(), old.duration_ms());
    let (raw62, wire) = save(&cut, &path)?;
    assert_eq!(wire["version"], 62);
    assert_eq!(wire["timeline"]["motion_source_paced"], json!([id]));
    let reopened = Timeline::load(&path)?;
    assert_eq!(reopened, cut);
    assert_eq!(save(&reopened, &path)?.0, raw62);
    assert_eq!(fs::read(&preset)?, preset_bytes);
    assert_eq!(motion_dna::read(&preset)?, authored.profile);
    assert!(serde_json::from_slice::<Value>(&preset_bytes)?["profile"]
        .get("motion_source_paced")
        .is_none());

    cut.set_motion_binding(id, Some(authored))?; // Default call selects fit, even on identical curve.
    assert!(!cut.motion_source_paced(id));
    assert_eq!(save(&cut, &path)?.0, fit_bytes);
    let mut dormant = binding(3);
    dormant.strength = 0.0;
    cut.overlays[0].out_ms = 260; // 10 ms, one program frame at the authored 24 fps.
    cut.set_motion_binding_with_pacing(id, Some(dormant.clone()), true)?;
    assert!(!cut.motion_binding(id).unwrap().is_active());
    assert_eq!(save(&cut, &path)?.1["version"], 62);
    let dormant_cut = Timeline::load(&path)?;
    assert!(dormant_cut.motion_source_paced(id));
    cut.set_motion_binding_with_pacing(id, None, false)?;
    assert!(!cut.motion_source_paced(id));
    assert_eq!(save(&cut, &path)?.1["version"], 10);

    // Independent one-frame control with a genuinely nonzero change.
    cut.set_motion_binding_with_pacing(id, Some(binding(3)), true)?;
    assert!(cut.motion_binding(id).unwrap().is_active());
    assert_eq!(save(&cut, &path)?.1["version"], 62);
    Ok(())
}

#[test]
fn malformed_locations_ids_versions_and_missing_clock_are_not_repaired() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (mut cut, id) = ordinary(root.path())?;
    let good = root.path().join("Good.kadrs");
    let bad = root.path().join("Forged.kadrs");
    cut.set_motion_binding_with_pacing(id, Some(binding(3)), true)?;
    let (raw, wire) = save(&cut, &good)?;
    for version in [1, 10, 13, 14, 26, 27, 56, 57, 58, 59, 60, 61, 63] {
        let mut candidate = wire.clone();
        candidate["version"] = json!(version);
        reject_wire(&bad, &candidate)?;
    }
    for value in [
        Value::Null,
        json!([]),
        json!(false),
        json!({}),
        json!([0]),
        json!([id, id]),
        json!([id.to_string()]),
        json!([id as f64]),
        json!([1]),
        json!([id + 1]),
        json!((1..=MAX_MOTION_BINDINGS + 1).collect::<Vec<_>>()),
    ] {
        let mut candidate = wire.clone();
        candidate["timeline"]["motion_source_paced"] = value;
        reject_wire(&bad, &candidate)?;
    }
    let mut missing = wire.clone();
    missing["timeline"]
        .as_object_mut()
        .unwrap()
        .remove("motion_source_paced");
    reject_wire(&bad, &missing)?;
    for mut candidate in [wire.clone(), missing.clone()] {
        candidate["motion_source_paced"] = Value::Null;
        reject_wire(&bad, &candidate)?;
    }
    for version in [1, 10, 13, 14, 27, 62] {
        let mut candidate = if version == 62 {
            wire.clone()
        } else {
            missing.clone()
        };
        candidate["version"] = json!(version);
        candidate["timeline"]["base"]["motion_source_paced"] = json!([id]);
        reject_wire(&bad, &candidate)?;
        candidate["timeline"]["base"]
            .as_object_mut()
            .unwrap()
            .remove("motion_source_paced");
        candidate["project"] = json!({"motion_source_paced": null});
        reject_wire(&bad, &candidate)?;
    }
    let mut legacy_root = json!({"version":1,"project":cut.base});
    legacy_root["project"]["motion_source_paced"] = Value::Null;
    reject_wire(&bad, &legacy_root)?;
    let mut downgraded = wire;
    let key = id.to_string();
    downgraded["timeline"]["motion_bindings"][key.as_str()]["profile"]["similarity"]
        .as_object_mut()
        .unwrap()
        .remove("source_clock");
    reject_wire(&bad, &downgraded)?;
    let raw = String::from_utf8(raw)?;
    let repeated = raw.replacen(
        "\"motion_source_paced\": [",
        &format!("\"motion_source_paced\": [{id}], \"motion_source_paced\": ["),
        1,
    );
    assert_ne!(raw, repeated);
    fs::write(&bad, repeated)?;
    assert!(Timeline::load(&bad).is_err());

    let mut no_attachment = cut.clone();
    no_attachment.motion_bindings.remove(&id);
    no_attachment.repair_tracks_fx();
    assert!(no_attachment.motion_source_paced(id)); // Still-invalid live overlay, not a deletion.
    assert!(no_attachment.validate().is_err());
    assert!(no_attachment.save(&good).is_err());
    assert_eq!(fs::read(&good)?, raw.as_bytes());
    Ok(())
}

#[test]
fn rejected_pacing_edits_are_atomic_and_ordinary_clip_deletion_clears_the_owner() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (mut cut, id) = ordinary(root.path())?;
    cut.set_motion_binding(id, Some(binding(3)))?;
    let original = serde_json::to_vec(&cut)?;
    let mut not_measured = binding(3);
    for row in &mut not_measured.profile.samples[1..] {
        row.quality = MotionQuality::Unreliable;
        row.confidence = 0.0;
    }
    for invalid in [None, Some(binding(1)), Some(binding(2)), Some(not_measured)] {
        assert!(cut
            .set_motion_binding_with_pacing(id, invalid, true)
            .is_err());
        assert_eq!(serde_json::to_vec(&cut)?, original);
    }
    for stale in [0, 1, id + 8] {
        assert!(cut
            .set_motion_binding_with_pacing(stale, Some(binding(3)), true)
            .is_err());
        assert_eq!(serde_json::to_vec(&cut)?, original);
    }

    let mut locked = cut.clone();
    locked.set_edit_lock(Lane::Video(0), true)?;
    let locked_bytes = serde_json::to_vec(&locked)?;
    assert!(locked
        .set_motion_binding_with_pacing(id, Some(binding(3)), true)
        .is_err());
    assert_eq!(serde_json::to_vec(&locked)?, locked_bytes);
    let mut raw_changed = locked.clone();
    raw_changed.motion_source_paced.insert(id); // Only change is the pacing bit.
    assert!(authorize_edit(&locked, &raw_changed).is_err());
    raw_changed.track_locks = cut.track_locks.clone();
    assert!(authorize_edit(&locked, &raw_changed).is_err()); // Combined unlock/edit is not authorized.

    let (mut blocked, id) = ordinary(root.path())?;
    blocked.set_pip_chroma(Some(PipChromaKey {
        clip_id: id,
        rgb: [0, 255, 0],
        threshold_milli: 100,
        softness_milli: 50,
    }))?;
    let keyed = serde_json::to_vec(&blocked)?;
    assert!(blocked
        .set_motion_binding_with_pacing(id, Some(binding(3)), true)
        .is_err());
    assert_eq!(serde_json::to_vec(&blocked)?, keyed);

    let (mut matte, id) = ordinary(root.path())?;
    let donor_id = matte.fresh_id()?;
    matte.overlays.push(Overlay {
        id: donor_id,
        ..matte.overlays[0].clone()
    });
    let other = matte.add_track(TrackKind::Video, "Matte donor".into())?;
    matte.set_overlay_track(donor_id, other)?;
    matte.set_track_matte(Some(TrackMatte {
        target_id: id,
        donor_id,
        mode: TrackMatteMode::Luma,
        strength_per_mille: 1000,
    }))?;
    let matte_before = serde_json::to_vec(&matte)?;
    assert!(matte
        .set_motion_binding_with_pacing(id, Some(binding(3)), true)
        .is_err());
    assert_eq!(serde_json::to_vec(&matte)?, matte_before);

    cut.set_motion_binding_with_pacing(id, Some(binding(3)), true)?;
    let current = serde_json::to_vec(&cut)?;
    cut.set_motion_binding_with_pacing(id, Some(binding(3)), true)?;
    assert_eq!(serde_json::to_vec(&cut)?, current);
    let mut former = cut.clone();
    former.overlays[0].start_ms = 750;
    former.overlays[0].out_ms += 25;
    former.repair_tracks_fx();
    assert!(former.motion_source_paced(id));
    assert_eq!(former.motion_binding(id), cut.motion_binding(id));
    former.validate()?;
    former.overlays.retain(|layer| layer.id != id);
    former.repair_tracks_fx();
    assert!(!former.motion_source_paced(id));
    assert!(former.motion_binding(id).is_none());
    former.validate()?;
    assert_eq!(
        save(&former, &root.path().join("Deleted.kadrs"))?.1["version"],
        10
    );
    Ok(())
}

fn add_alpha_resource(cut: &mut Timeline) -> Result<SceneId> {
    let id = cut.new_scene_3d("Lower v59".into())?;
    let mut doc = cut.scenes3d[&id].clone();
    doc.transparent_background = true;
    cut.update_scene_3d(id, doc)?;
    Ok(id)
}

fn add_rigged_alpha_resource(cut: &mut Timeline) -> Result<SceneId> {
    let id = cut.new_scene_3d("Lower v61".into())?;
    let mut doc = cut.scenes3d[&id].clone();
    let mesh = SceneMesh {
        positions: vec![[-0.5, 0.0, 0.0], [0.5, 0.0, 0.0], [0.0, 0.8, 0.0]],
        triangles: vec![MeshTriangle {
            indices: [0, 1, 2],
            color: [20, 70, 120],
            double_sided: true,
        }],
    };
    let rig = SceneRig {
        nodes: vec![RigNode {
            parent: None,
            bind: RigLocal::Trs {
                translation: [0.0; 3],
                rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
                scale: [1.0; 3],
            },
        }],
        joints: vec![RigJoint {
            node: 0,
            inverse_bind: [
                1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
            ],
        }],
        influences: vec![
            RigInfluence {
                joints: [0; 4],
                weights: [1.0, 0.0, 0.0, 0.0],
            };
            3
        ],
        animation: vec![RigChannel {
            node: 0,
            target: RigProperty::Translation,
            interpolation: RigInterpolation::Linear,
            keys: vec![RigKey {
                time_us: 40_000,
                value: [1.0, 0.0, 0.0, 0.0],
            }],
        }],
        motion_amount: 1.0,
    };
    doc.insert_skin(mesh, rig, "Opaque input")?;
    doc.transparent_background = true;
    cut.update_scene_3d(id, doc)?;
    Ok(id)
}

#[test]
fn branch_recovery_and_moved_portable_keep_v62_and_prior_alpha_tiers() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (mut cut, id) = ordinary(root.path())?;
    let extra = cut.fresh_id()?;
    cut.overlays.push(Overlay {
        id: extra,
        start_ms: 1500,
        ..cut.overlays[0].clone()
    });
    cut.set_motion_binding(id, Some(binding(3)))?;
    cut.set_motion_binding(extra, Some(binding(2)))?;
    let plain = root.path().join("Plain.kadrs");
    let alpha = add_alpha_resource(&mut cut)?;
    assert_eq!(save(&cut, &plain)?.1["version"], 59);
    let keyed = add_alpha_resource(&mut cut)?;
    let mut doc = cut.scenes3d[&keyed].clone();
    doc.animation.camera.push(SceneCameraKey {
        ms: 0,
        value: doc.camera,
    });
    cut.update_scene_3d(keyed, doc)?;
    assert_eq!(save(&cut, &plain)?.1["version"], 60);
    let rigged = add_rigged_alpha_resource(&mut cut)?;
    let before = cut.clone();

    let media = [
        cut.base.clips[0].media.path.clone(),
        cut.overlays[0].media.path.clone(),
    ];
    for (index, path) in media.iter().enumerate() {
        fs::write(path, format!("original distinct storage fixture {index}"))?;
    }
    let project = root.path().join("Before.kadrs");
    let anchor = before
        .save_with_recovery_anchor(&project)?
        .context("v61 recovery anchor")?;
    let baseline = fs::read(&project)?;
    assert_eq!(serde_json::from_slice::<Value>(&baseline)?["version"], 61);
    cut.set_motion_binding_with_pacing(id, Some(binding(3)), true)?;
    let (raw, wire) = save(&cut, &plain)?;
    assert_eq!(wire["version"], 62);
    assert_eq!(save(&Timeline::load(&plain)?, &plain)?.0, raw);
    assert_eq!(cut.scenes3d, before.scenes3d);
    assert!(cut.scenes3d[&alpha].transparent_background);
    assert!(cut.scenes3d[&keyed].has_animated_transparent_background());
    assert!(cut.scenes3d[&rigged].has_rigged_transparent_background());
    assert!(!cut.motion_source_paced(extra));
    let mut cleared = cut.clone();
    cleared.set_motion_binding(id, Some(binding(3)))?;
    assert_eq!(save(&cleared, &plain)?.0, baseline);

    let branches = BranchStore::for_project(&project)?;
    let old = branches.snapshot("Fit", &before)?;
    let new = branches.snapshot("Source tempo", &cut)?;
    assert_eq!(branches.restore(old.id, &cut)?.timeline, before);
    assert_eq!(branches.restore(new.id, &before)?.timeline, cut);
    let diff = MergePlan::compare(Some(&before), &before, &cut)?;
    assert!(diff
        .rows()
        .iter()
        .any(|row| row.key == MergeKey::Other && row.status == MergeStatus::Unsupported));
    assert!(diff.apply(&before, &[MergeKey::Other]).is_err());
    let recovery = RecoveryStore::for_project(&project)?;
    recovery.snapshot_anchored(&anchor, &cut)?;
    let recovered = recovery.review(false)?.context("v62 above saved v61")?;
    assert_eq!(recovered.timeline, cut);
    assert!(recovery.recheck(&recovered)?);

    let stop = AtomicBool::new(false);
    let portable = root.path().join("Portable");
    let moved = root.path().join("Moved");
    assert_eq!(write_portable_copy(&cut, &portable, &stop)?.assets, 2);
    fs::rename(&portable, &moved)?;
    for path in &media {
        fs::rename(path, path.with_extension("withheld"))?;
    }
    let validated = verify_portable_copy(&moved, &stop)?;
    let reopened = Timeline::load(&validated.project_file)?;
    assert_eq!(reopened.motion_source_paced, cut.motion_source_paced);
    assert_eq!(reopened.motion_bindings, cut.motion_bindings);
    assert_eq!(reopened.scenes3d, cut.scenes3d);
    assert_eq!(
        reopened.overlays[0].media.path,
        reopened.overlays[1].media.path
    );
    assert_ne!(reopened.overlays[0].media.path, media[1]);
    assert_eq!(
        fs::read(&reopened.overlays[0].media.path)?,
        b"original distinct storage fixture 1"
    );
    assert_eq!(fs::read(&project)?, baseline);
    assert!(media.iter().all(|p| !p.exists()));
    Ok(())
}
