//! Version/transaction checks for the one authored SceneDocument flag. This
//! suite does not stand in for the S1 pixel or native GUI regressions.
use anyhow::{Context, Result};
use kadrs::{
    branches::BranchStore,
    branches_compare::{MergeKey, MergePlan, MergeStatus},
    catalog_portable::{verify_portable_copy, write_portable_copy},
    impact::ImpactPulse,
    impact_x_displacement::ImpactXDisplacement,
    media_relink_identity::RelinkFingerprint,
    model::Media,
    motion_stabilize::StabilizeBinding,
    recovery::RecoveryStore,
    scene3d::{SceneCamera, SceneDocument, SceneId, SceneLight, SceneObject},
    scene3d_motion::{
        evaluate_scene, SceneCameraKey, SceneObjectTrack, SceneTime, SceneTransformKey,
    },
    scene_mesh::{MeshTriangle, SceneMesh},
    scene_rig::{RigInfluence, RigJoint, RigLocal, RigNode, SceneRig},
    timeline::Timeline,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{fs, path::Path, sync::atomic::AtomicBool};

fn save(cut: &Timeline, path: &Path) -> Result<(Vec<u8>, Value)> {
    cut.save(path)?;
    let bytes = fs::read(path)?;
    let wire = serde_json::from_slice(&bytes)?;
    Ok((bytes, wire))
}

fn forged_rejected(path: &Path, wire: &Value) -> Result<()> {
    fs::write(path, serde_json::to_vec(wire)?)?;
    assert!(Timeline::load(path).is_err());
    Ok(())
}

fn transparency(cut: &mut Timeline, id: SceneId, on: bool) -> Result<()> {
    let mut scene = cut.scenes3d[&id].clone();
    scene.transparent_background = on;
    cut.update_scene_3d(id, scene)
}

#[test]
fn plain_and_opaque_legacy_bytes_retain_the_original_envelope() -> Result<()> {
    // The historical static scene writer did not emit any optional resource
    // fields. Independent projection protects order, field set and values.
    #[derive(Serialize)]
    struct LegacyScene<'a> {
        id: SceneId,
        name: &'a str,
        revision: u64,
        duration_ms: u64,
        camera: SceneCamera,
        light: SceneLight,
        background: [u8; 3],
        objects: &'a [SceneObject],
    }
    let dir = tempfile::tempdir()?;
    let p = dir.path().join("Ordinary.kadrs");
    let mut cut = Timeline::default();
    let (plain, plain_wire) = save(&cut, &p)?;
    assert_eq!(plain_wire["version"], 10);
    assert_eq!(save(&Timeline::load(&p)?, &p)?.0, plain);
    let id = cut.new_scene_3d("Old opaque scene".into())?;
    cut.add_scene_clip(id, 500, 125, 1125)?;
    let scene = &cut.scenes3d[&id];
    let legacy = LegacyScene {
        id,
        name: &scene.name,
        revision: scene.revision,
        duration_ms: scene.duration_ms,
        camera: scene.camera,
        light: scene.light,
        background: scene.background,
        objects: &scene.objects,
    };
    assert_eq!(serde_json::to_vec(scene)?, serde_json::to_vec(&legacy)?);
    assert!(!scene.transparent_background);
    let (old, wire) = save(&cut, &p)?;
    assert_eq!(wire["version"], 16);
    assert!(wire["timeline"]["scenes3d"]["1"]
        .get("transparent_background")
        .is_none());
    assert_eq!(save(&Timeline::load(&p)?, &p)?.0, old);
    Ok(())
}

#[test]
fn transparent_wire_requires_version_59_and_a_strict_bool_even_unplaced() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let p = dir.path().join("Unplaced.kadrs");
    let invalid = dir.path().join("Invalid.kadrs");
    let mut cut = Timeline::default();
    let id = cut.new_scene_3d("Transparent before placement".into())?;
    transparency(&mut cut, id, true)?;
    let (raw, wire) = save(&cut, &p)?;
    assert_eq!(wire["version"], 59);
    assert_eq!(
        wire["timeline"]["scenes3d"]["1"]["transparent_background"],
        true
    );
    assert!(cut.scene_clips.is_empty());
    assert_eq!(save(&Timeline::load(&p)?, &p)?.0, raw);
    for version in [1, 10, 15, 16, 17, 24, 57, 58, 60] {
        let mut malformed = wire.clone();
        malformed["version"] = json!(version);
        forged_rejected(&invalid, &malformed)?;
    }
    for bad in [
        Value::Null,
        json!(1),
        json!("true"),
        json!([]),
        json!({}),
        json!(false),
    ] {
        let mut malformed = wire.clone();
        malformed["timeline"]["scenes3d"]["1"]["transparent_background"] = bad;
        forged_rejected(&invalid, &malformed)?;
    }
    let mut absent = wire;
    absent["timeline"]["scenes3d"]["1"]
        .as_object_mut()
        .unwrap()
        .remove("transparent_background");
    forged_rejected(&invalid, &absent)?;
    let text = String::from_utf8(raw)?;
    let duplicate = text.replace(
        "\"transparent_background\": true",
        "\"transparent_background\": false, \"transparent_background\": true",
    );
    assert_ne!(duplicate, text);
    fs::write(&invalid, duplicate)?;
    assert!(Timeline::load(&invalid).is_err());
    transparency(&mut cut, id, false)?;
    let (_, cleared) = save(&cut, &p)?;
    assert_eq!(cleared["version"], 16);
    assert!(cleared["timeline"]["scenes3d"]["1"]
        .get("transparent_background")
        .is_none());
    Ok(())
}

fn minimal_skin() -> (SceneMesh, SceneRig) {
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
                weights: [1.0, 0.0, 0.0, 0.0]
            };
            3
        ],
        animation: Vec::new(),
        motion_amount: 0.0,
    };
    (mesh, rig)
}

#[test]
fn opaque_keys_still_coexist_with_separate_static_alpha_but_dormant_rigs_refuse_alpha() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let p = dir.path().join("Mixed scenes.kadrs");
    let mut cut = Timeline::default();
    let id = cut.new_scene_3d("Opaque controls".into())?;
    let original = cut.scenes3d[&id].clone();
    let mut camera = original.clone();
    camera.animation.camera.push(SceneCameraKey {
        ms: 0,
        value: camera.camera,
    });
    let mut transform = original.clone();
    transform.animation.objects.push(SceneObjectTrack {
        object_id: transform.objects[0].id,
        keys: vec![SceneTransformKey {
            ms: 0,
            value: transform.objects[0].transform,
        }],
    });
    let (mesh, rig) = minimal_skin();
    let mut rigged = original;
    let (_, instance) = rigged.insert_skin(mesh.clone(), rig.clone(), "Dormant static rig")?;
    rigged.objects.retain(|object| object.id != instance);
    assert!(!rigged.has_temporal_content());
    for (opaque, expected_alpha) in [(camera, true), (transform, true), (rigged, false)] {
        opaque.validate()?;
        assert_eq!(opaque.supports_transparent_background(), expected_alpha);
        assert!(!opaque.has_animated_transparent_background());
        if !expected_alpha {
            let mut scene = opaque.clone();
            scene.transparent_background = true;
            assert!(scene.validate().is_err());
            assert!(evaluate_scene(&scene, SceneTime::at_ms(0)).is_err());
            let before = serde_json::to_vec(&cut)?;
            assert!(cut.update_scene_3d(id, scene).is_err());
            assert_eq!(serde_json::to_vec(&cut)?, before);
        }
        let mut independent = cut.clone();
        independent.update_scene_3d(id, opaque)?;
        let alpha = independent.new_scene_3d("Separate valid transparent scene".into())?;
        transparency(&mut independent, alpha, true)?;
        assert_eq!(save(&independent, &p)?.1["version"], 59);
        assert_eq!(Timeline::load(&p)?, independent);
    }
    transparency(&mut cut, id, true)?;
    let mut draft = cut.scenes3d[&id].clone();
    let before = serde_json::to_vec(&draft)?;
    assert!(draft.insert_skin(mesh, rig, "Not a static asset").is_err());
    assert_eq!(serde_json::to_vec(&draft)?, before);
    Ok(())
}

fn ordinary(root: &Path) -> Result<(Timeline, u64)> {
    let mut cut = Timeline::default();
    (cut.base.width, cut.base.height, cut.base.fps) = (320, 180, 24);
    let path = root.join("Original.mp4");
    fs::write(&path, b"Opaque original for storage-only asset copying")?;
    let clip = cut.append_video(Media {
        path,
        duration_ms: 2_500,
        has_audio: false,
    })?;
    Ok((cut, clip))
}

#[test]
fn scene_revision_retains_both_link_clocks_branch_recovery_and_relocated_portable() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut cut, _) = ordinary(dir.path())?;
    let id = cut.new_scene_3d("Live resource".into())?;
    let first = cut.add_scene_clip(id, 500, 125, 1125)?;
    let second = cut.add_scene_clip(id, 1500, 375, 1125)?;
    let project = dir.path().join("Original.kadrs");
    let anchor = cut
        .save_with_recovery_anchor(&project)?
        .context("exact v16 anchor")?;
    let old_bytes = fs::read(&project)?;
    let before = Timeline::load(&project)?;
    let original = before.scenes3d[&id].clone();
    transparency(&mut cut, id, true)?;
    assert_eq!(cut.scenes3d[&id].revision, original.revision + 1);
    assert_eq!(cut.base, before.base);
    assert_eq!(cut.duration_ms(), before.duration_ms());
    assert_eq!(cut.scene_clips, before.scene_clips);
    assert_eq!(cut.scene_clips[0].id, first);
    assert_eq!(cut.scene_clips[1].id, second);
    assert_eq!(cut.scene_clip_at(1499).unwrap().scene_id, id);
    assert_eq!(cut.scene_clip_at(1500).unwrap().id, second);
    assert!(cut.scene_clip_at(2250).is_none());
    for fps in [24, 60, 120] {
        let start = u64::from(fps) / 2;
        let seam = u64::from(fps) * 3 / 2;
        assert_eq!(
            SceneTime::for_clip_frame(&cut.scene_clips[0], start, fps)?,
            SceneTime::at_ms(125)
        );
        assert_eq!(
            SceneTime::for_clip_frame(&cut.scene_clips[0], seam - 1, fps)?,
            SceneTime::for_clip_frame(&before.scene_clips[0], seam - 1, fps)?
        );
        assert!(SceneTime::for_clip_frame(&cut.scene_clips[0], seam, fps).is_err());
        assert_eq!(
            SceneTime::for_clip_frame(&cut.scene_clips[1], seam, fps)?,
            SceneTime::at_ms(375)
        );
    }
    let mut restored = cut.clone();
    restored
        .scenes3d
        .get_mut(&id)
        .unwrap()
        .transparent_background = false;
    restored.scenes3d.get_mut(&id).unwrap().revision = original.revision;
    assert_eq!(serde_json::to_vec(&restored)?, serde_json::to_vec(&before)?);
    let applied = serde_json::to_vec(&cut)?;
    transparency(&mut cut, id, true)?; // No-op does not increment a second time.
    assert!(cut.update_scene_3d(id, original).is_err()); // Stale substantive change.
    assert_eq!(serde_json::to_vec(&cut)?, applied);

    let store = BranchStore::for_project(&project)?;
    let opaque = store.snapshot("Opaque", &before)?;
    let transparent = store.snapshot("Transparent", &cut)?;
    assert_eq!(store.load(opaque.id)?.1, before);
    assert_eq!(store.restore(transparent.id, &before)?.timeline, cut);
    let merge = MergePlan::compare(Some(&before), &before, &cut)?;
    assert!(merge
        .rows()
        .iter()
        .any(|row| row.key == MergeKey::Other && row.status == MergeStatus::Unsupported));
    assert!(merge.apply(&before, &[MergeKey::Other]).is_err());
    let recovery = RecoveryStore::for_project(&project)?;
    recovery.snapshot_anchored(&anchor, &cut)?;
    let recovered = recovery.review(false)?.context("current recovery record")?;
    assert_eq!(recovered.timeline, cut);
    assert!(recovery.recheck(&recovered)?);

    let stop = AtomicBool::new(false);
    let dest = dir.path().join("Package");
    let built = write_portable_copy(&cut, &dest, &stop)?;
    assert_eq!(built.assets, 1); // Scene has no baked video, PNG or external model.
    let moved = dir.path().join("Moved");
    fs::rename(&dest, &moved)?;
    let old_v1 = &cut.base.clips[0].media.path;
    let old_v1_bytes = fs::read(old_v1)?;
    fs::rename(old_v1, old_v1.with_extension("withheld"))?;
    let receipt = verify_portable_copy(&moved, &stop)?;
    let portable = Timeline::load(&receipt.project_file)?;
    assert_eq!(portable.scenes3d, cut.scenes3d);
    assert_eq!(portable.scene_clips, cut.scene_clips);
    assert_ne!(portable.base.clips[0].media.path, *old_v1);
    assert_eq!(fs::read(&portable.base.clips[0].media.path)?, old_v1_bytes);
    assert_eq!(fs::read(&project)?, old_bytes);
    assert!(!old_v1.exists());
    Ok(())
}

#[test]
fn lower_bindings_hold_their_exact_version_and_keep_their_no_s1_scope() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (base, clip) = ordinary(dir.path())?;
    let mut x = base.clone();
    x.set_impact_pulses(vec![ImpactPulse {
        id: 53,
        peak_sample: 24_000,
        attack_samples: 1_000,
        hold_samples: 800,
        decay_samples: 4_800,
        intensity: 1.0,
        flash: 0.0,
        duck: 0.0,
    }])?;
    x.set_impact_x_displacement(Some(ImpactXDisplacement::new(53, 65)?))?;
    let mut o = base;
    let mut points = vec![[8, 0]; 60];
    points[0] = [0, 0];
    o.set_motion_stabilize(Some(StabilizeBinding::new(
        clip,
        24,
        320,
        180,
        RelinkFingerprint {
            bytes: 42,
            sha256: "ab".repeat(32),
        },
        points,
        880,
        1000,
        120,
    )?))?;
    let invalid = dir.path().join("Invalid combined.kadrs");
    let original_x = serde_json::to_value(x.impact_x_displacement)?;
    let pulse = serde_json::from_slice::<Value>(&serde_json::to_vec(&x.impact_pulses)?)?;
    for (mut cut, legacy) in [(x, 57), (o, 58)] {
        let id = cut.new_scene_3d("Unplaced with lower model".into())?;
        let path = dir.path().join(format!("Lower {legacy}.kadrs"));
        let (old, wire) = save(&cut, &path)?;
        assert_eq!(wire["version"], legacy);
        assert_eq!(save(&Timeline::load(&path)?, &path)?.0, old);
        transparency(&mut cut, id, true)?;
        let committed = serde_json::to_vec(&cut)?;
        assert!(cut.add_scene_clip(id, 500, 0, 500).is_err());
        assert_eq!(serde_json::to_vec(&cut)?, committed);
        let path59 = dir.path().join(format!("New over {legacy}.kadrs"));
        let (raw, mut later) = save(&cut, &path59)?;
        assert_eq!(later["version"], 59);
        assert_eq!(save(&Timeline::load(&path59)?, &path59)?.0, raw);
        let static_draft = cut.scenes3d[&id].clone();
        let mut animated_draft = static_draft.clone();
        animated_draft.animation.camera.push(SceneCameraKey {
            ms: 0,
            value: animated_draft.camera,
        });
        cut.update_scene_3d(id, animated_draft)?;
        let path60 = dir.path().join(format!("Animated over {legacy}.kadrs"));
        let (raw60, mut later60) = save(&cut, &path60)?;
        assert_eq!(later60["version"], 60);
        assert_eq!(save(&Timeline::load(&path60)?, &path60)?.0, raw60);
        let committed60 = serde_json::to_vec(&cut)?;
        assert!(cut.add_scene_clip(id, 500, 0, 500).is_err());
        assert_eq!(serde_json::to_vec(&cut)?, committed60);
        later60["version"] = json!(59);
        forged_rejected(&invalid, &later60)?;
        if legacy == 58 {
            later60["version"] = json!(60);
            later60["timeline"]["impact_x_displacement"] = original_x.clone();
            later60["timeline"]["impact_pulses"] = pulse.clone();
            forged_rejected(&invalid, &later60)?;

            later["timeline"]["impact_x_displacement"] = original_x.clone();
            later["timeline"]["impact_pulses"] = pulse.clone();
            forged_rejected(&invalid, &later)?; // Both together remain forbidden.
            later["version"] = json!(58);
            later["timeline"]["scenes3d"]["1"]
                .as_object_mut()
                .unwrap()
                .remove("transparent_background");
            forged_rejected(&invalid, &later)?; // The old gate remains equally strict.
        }
        assert_eq!(fs::read(&path)?, old);
    }
    Ok(())
}
