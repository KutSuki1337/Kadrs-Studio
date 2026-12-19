//! Project model and durable-state checks. Media bytes in the Portable case
//! are deliberately storage-only; physical S1 rendering has a separate suite.
use anyhow::{Context, Result};
use kadrs::{
    branches::BranchStore,
    branches_compare::{MergeKey, MergePlan, MergeStatus},
    catalog_portable::{verify_portable_copy, write_portable_copy},
    model::Media,
    recovery::RecoveryStore,
    scene3d::{SceneDocument, SceneId, ScenePrimitive},
    scene3d_motion::{
        evaluate_scene, SceneAnimation, SceneCameraKey, SceneObjectTrack, SceneTime,
        SceneTransformKey,
    },
    scene_material::{SceneBaseColor, SceneMaterial},
    scene_mesh::{MeshTriangle, SceneMesh, SceneMeshId},
    timeline::Timeline,
};
use serde_json::{json, Value};
use std::{
    fs,
    path::Path,
    sync::{atomic::AtomicBool, Arc},
};

fn save(cut: &Timeline, path: &Path) -> Result<(Vec<u8>, Value)> {
    cut.save(path)?;
    let bytes = fs::read(path)?;
    let wire = serde_json::from_slice(&bytes)?;
    Ok((bytes, wire))
}

fn reject_wire(path: &Path, wire: &Value) -> Result<()> {
    fs::write(path, serde_json::to_vec(wire)?)?;
    assert!(Timeline::load(path).is_err());
    Ok(())
}

#[test]
fn version_60_requires_keys_and_alpha_in_the_same_scene_even_unplaced() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let p = dir.path().join("Scene format.kadrs");
    let bad = dir.path().join("Malformed.kadrs");
    let mut cut = Timeline::default();
    let alpha = cut.new_scene_3d("Static transparent".into())?;
    let camera = cut.new_scene_3d("Opaque keyed".into())?;
    let mut static_doc = cut.scenes3d[&alpha].clone();
    assert!(static_doc.supports_animated_transparent_background());
    static_doc.transparent_background = true;
    cut.update_scene_3d(alpha, static_doc)?;
    let mut camera_doc = cut.scenes3d[&camera].clone();
    camera_doc.animation.camera.push(SceneCameraKey {
        ms: 0,
        value: camera_doc.camera,
    });
    let opaque = camera_doc.clone();
    cut.update_scene_3d(camera, camera_doc)?;
    assert!(!cut.scenes3d[&camera].has_animated_transparent_background());
    let (static_wire_bytes, wire59) = save(&cut, &p)?;
    assert_eq!(wire59["version"], 59);
    assert_eq!(save(&Timeline::load(&p)?, &p)?.0, static_wire_bytes);
    let mut forged = wire59.clone();
    forged["version"] = json!(60); // A key and true in separate scenes do not qualify.
    reject_wire(&bad, &forged)?;

    let mut active = cut.scenes3d[&camera].clone();
    active.transparent_background = true;
    cut.update_scene_3d(camera, active)?;
    assert!(cut.scenes3d[&camera].has_animated_transparent_background());
    let (wire60_bytes, wire60) = save(&cut, &p)?;
    assert_eq!(wire60["version"], 60); // Even a single unchanged key at zero.
    assert!(cut.scene_clips.is_empty());
    assert_eq!(save(&Timeline::load(&p)?, &p)?.0, wire60_bytes);
    for version in [1, 10, 16, 17, 24, 56, 57, 58, 59, 61] {
        let mut wire = wire60.clone();
        wire["version"] = json!(version);
        reject_wire(&bad, &wire)?;
    }
    let id = camera.0.to_string();
    for value in [Value::Null, json!(false), json!("true"), json!(1)] {
        let mut wire = wire60.clone();
        wire["timeline"]["scenes3d"][id.as_str()]["transparent_background"] = value;
        reject_wire(&bad, &wire)?;
    }
    let mut missing_keys = wire60.clone();
    missing_keys["timeline"]["scenes3d"][id.as_str()]
        .as_object_mut()
        .unwrap()
        .remove("animation");
    reject_wire(&bad, &missing_keys)?;

    let mut no_keys = cut.scenes3d[&camera].clone();
    no_keys.animation = SceneAnimation::default();
    cut.update_scene_3d(camera, no_keys)?;
    assert_eq!(save(&cut, &p)?.1["version"], 59); // Clear keys, keep true.
    let mut no_alpha = cut.scenes3d[&alpha].clone();
    no_alpha.transparent_background = false;
    cut.update_scene_3d(alpha, no_alpha)?;
    let mut legacy_camera = opaque;
    legacy_camera.revision = cut.scenes3d[&camera].revision;
    cut.update_scene_3d(camera, legacy_camera)?;
    let (legacy_bytes, legacy) = save(&cut, &p)?;
    assert_eq!(legacy["version"], 17);
    assert!(legacy["timeline"]["scenes3d"][id.as_str()]
        .get("transparent_background")
        .is_none());
    assert_eq!(save(&Timeline::load(&p)?, &p)?.0, legacy_bytes);
    Ok(())
}

fn mesh_and_material() -> (SceneMesh, SceneMaterial) {
    (
        SceneMesh {
            positions: vec![[-0.5, 0.0, 0.0], [0.5, 0.0, 0.0], [0.0, 0.8, 0.0]],
            triangles: vec![MeshTriangle {
                indices: [0, 1, 2],
                color: [20, 70, 120],
                double_sided: true,
            }],
        },
        SceneMaterial {
            base_color: Arc::new(SceneBaseColor {
                width: 1,
                height: 1,
                rgb: vec![100, 105, 120],
                triangle_uv: vec![[[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]],
            }),
            gain_percent: 100,
        },
    )
}

fn put_object_key(scene: &mut SceneDocument) {
    scene.animation.objects.push(SceneObjectTrack {
        object_id: scene.objects[0].id,
        keys: vec![SceneTransformKey {
            ms: 0,
            value: scene.objects[0].transform,
        }],
    });
}

#[test]
fn static_alpha_materials_survive_but_any_mesh_blocks_keys_and_vice_versa() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let p = dir.path().join("Old static RGB texture.kadrs");
    let bad = dir.path().join("Forged incompatible assets.kadrs");
    let mut cut = Timeline::default();
    let id = cut.new_scene_3d("Alpha with embedded material".into())?;
    let mut static_mesh = cut.scenes3d[&id].clone();
    static_mesh.transparent_background = true;
    let (mesh, material) = mesh_and_material();
    let (_, instance) = static_mesh.insert_mesh_with_material(
        mesh.clone(),
        None,
        Some(material.clone()),
        "Mesh",
    )?;
    assert!(static_mesh.supports_transparent_background());
    assert!(!static_mesh.supports_animated_transparent_background());
    cut.update_scene_3d(id, static_mesh)?;
    let (raw, wire) = save(&cut, &p)?;
    assert_eq!(wire["version"], 59);
    assert_eq!(save(&Timeline::load(&p)?, &p)?.0, raw);

    let mut unplaced_mesh = cut.scenes3d[&id].clone();
    unplaced_mesh.objects.retain(|object| object.id != instance);
    assert!(unplaced_mesh.supports_transparent_background());
    unplaced_mesh.validate()?;
    cut.update_scene_3d(id, unplaced_mesh)?;
    let mut invalid = cut.scenes3d[&id].clone();
    put_object_key(&mut invalid);
    assert!(!invalid.supports_transparent_background());
    assert!(!invalid.supports_animated_transparent_background());
    assert!(invalid.validate().is_err());
    assert!(evaluate_scene(&invalid, SceneTime::at_ms(0)).is_err());
    let before = serde_json::to_vec(&cut)?;
    let mut forged = save(&cut, &p)?.1;
    forged["version"] = json!(60);
    forged["timeline"]["scenes3d"]["1"]["animation"] =
        serde_json::from_slice(&serde_json::to_vec(&invalid.animation)?)?;
    reject_wire(&bad, &forged)?;
    assert!(cut.update_scene_3d(id, invalid.clone()).is_err());
    assert_eq!(serde_json::to_vec(&cut)?, before);
    invalid.transparent_background = false;
    invalid.validate()?; // Explicitly turning the flag off restores prior animation eligibility.
    cut.update_scene_3d(id, invalid)?;
    assert_eq!(save(&cut, &p)?.1["version"], 24);

    let id = cut.new_scene_3d("Primitive animated alpha".into())?;
    let mut active = cut.scenes3d[&id].clone();
    put_object_key(&mut active);
    active.transparent_background = true;
    active.validate()?;
    let active_bytes = serde_json::to_vec(&active)?;
    assert!(active.insert_mesh(mesh.clone(), "Not allowed").is_err());
    assert!(active
        .insert_mesh_with_material(mesh.clone(), None, Some(material), "Not allowed")
        .is_err());
    assert_eq!(serde_json::to_vec(&active)?, active_bytes);
    cut.update_scene_3d(id, active.clone())?;

    active.objects[1].primitive = ScenePrimitive::Mesh(SceneMeshId(77));
    assert!(!active.supports_animated_transparent_background()); // Instance guard also independent of resource map.
    assert!(active.validate().is_err());
    active.objects[1].primitive = ScenePrimitive::Cube;
    active.transparent_background = false;
    active.insert_mesh(mesh, "Allowed after making opaque")?;
    active.validate()?;
    Ok(())
}

#[test]
fn two_links_keep_their_own_rational_source_clocks_after_shared_apply_and_reopen() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let old_source = dir.path().join("Storage-only original.mp4");
    let source_bytes = b"Portable asset identity, not video footage";
    fs::write(&old_source, source_bytes)?;
    let mut cut = Timeline::default();
    (cut.base.width, cut.base.height, cut.base.fps) = (320, 180, 24);
    cut.append_video(Media {
        path: old_source.clone(),
        duration_ms: 2_500,
        has_audio: false,
    })?;
    let id = cut.new_scene_3d("Shared scene with distinct trims".into())?;
    let first = cut.add_scene_clip(id, 500, 125, 1125)?;
    let second = cut.add_scene_clip(id, 1500, 375, 1125)?;
    let mut stored = cut.scenes3d[&id].clone();
    stored.transparent_background = true;
    cut.update_scene_3d(id, stored)?;
    let base = cut.clone();
    let project = dir.path().join("Original v59.kadrs");
    let anchor = base
        .save_with_recovery_anchor(&project)?
        .context("exact v59 recovery anchor")?;
    let original_wire = fs::read(&project)?;
    let mut active = base.scenes3d[&id].clone();
    let original = active.clone();
    let left_cam = active.camera;
    let mut right_cam = left_cam;
    right_cam.position[0] += 4.0;
    right_cam.target[0] += 4.0;
    active.animation.camera = vec![
        SceneCameraKey {
            ms: 0,
            value: left_cam,
        },
        SceneCameraKey {
            ms: 2000,
            value: right_cam,
        },
    ];
    let left_transform = active.objects[1].transform;
    let mut right_transform = left_transform;
    right_transform.translation[0] += 8.0;
    active.animation.objects = vec![SceneObjectTrack {
        object_id: active.objects[1].id,
        keys: vec![
            SceneTransformKey {
                ms: 0,
                value: left_transform,
            },
            SceneTransformKey {
                ms: 2000,
                value: right_transform,
            },
        ],
    }];
    cut.update_scene_3d(id, active.clone())?;
    assert_eq!(cut.scenes3d[&id].revision, original.revision + 1);
    assert_eq!(cut.scene_clips, base.scene_clips);
    assert_eq!(
        [cut.scene_clips[0].id, cut.scene_clips[1].id],
        [first, second]
    );
    assert_eq!(cut.base, base.base);
    assert_eq!(cut.duration_ms(), base.duration_ms());
    cut.update_scene_3d(id, active)?; // Identical submitted graph is a no-op even with old revision.
    assert!(cut.update_scene_3d(id, original).is_err());
    assert_eq!(cut.scenes3d[&id].revision, base.scenes3d[&id].revision + 1);

    let candidate = dir.path().join("Candidate v60.kadrs");
    let (v60, wire) = save(&cut, &candidate)?;
    assert_eq!(wire["version"], 60);
    let reopened = Timeline::load(&candidate)?;
    assert_eq!(save(&reopened, &candidate)?.0, v60);
    assert_eq!(reopened, cut);
    let stored = &reopened.scenes3d[&id];
    for fps in [24_u32, 60, 120] {
        let rate = u64::from(fps);
        let touch = rate * 3 / 2;
        for (window, start, end, source_in) in [
            (&reopened.scene_clips[0], rate / 2, touch, 125),
            (&reopened.scene_clips[1], touch, rate * 9 / 4, 375),
        ] {
            assert_eq!(window.scene_id, id);
            assert!(SceneTime::for_clip_frame(window, start - 1, fps).is_err());
            assert!(SceneTime::for_clip_frame(window, end, fps).is_err());
            assert_eq!(
                SceneTime::for_clip_frame(window, start, fps)?,
                SceneTime::at_ms(source_in)
            );
            for frame in [start, start + (end - start) / 2, end - 1] {
                let time = SceneTime::for_clip_frame(window, frame, fps)?;
                let expected_fraction =
                    (source_in * rate + (frame - start) * 1000) as f64 / (2000 * rate) as f64;
                let posed = evaluate_scene(stored, time)?;
                assert!(posed.transparent_background);
                let actual_camera_x = f64::from(posed.camera.position[0] - left_cam.position[0]);
                let actual_object_x = f64::from(
                    posed.objects[1].transform.translation[0] - left_transform.translation[0],
                );
                assert!((actual_camera_x - 4.0 * expected_fraction).abs() < 1e-6);
                assert!((actual_object_x - 8.0 * expected_fraction).abs() < 1e-6);
            }
        }
        let last_left = SceneTime::for_clip_frame(&reopened.scene_clips[0], touch - 1, fps)?;
        assert!(last_left.rounded_ms() > 1000);
        assert_eq!(
            SceneTime::for_clip_frame(&reopened.scene_clips[1], touch, fps)?,
            SceneTime::at_ms(375)
        );
    }

    let branches = BranchStore::for_project(&project)?;
    let old = branches.snapshot("Static alpha", &base)?;
    let new = branches.snapshot("Animated alpha", &cut)?;
    assert_eq!(branches.restore(old.id, &cut)?.timeline, base);
    assert_eq!(branches.restore(new.id, &base)?.timeline, cut);
    let diff = MergePlan::compare(Some(&base), &base, &cut)?;
    assert!(diff
        .rows()
        .iter()
        .any(|row| row.key == MergeKey::Other && row.status == MergeStatus::Unsupported));
    assert!(diff.apply(&base, &[MergeKey::Other]).is_err());
    let recovery = RecoveryStore::for_project(&project)?;
    recovery.snapshot_anchored(&anchor, &cut)?;
    let recovered = recovery
        .review(false)?
        .context("v60 recovered from v59 base")?;
    assert_eq!(recovered.timeline, cut);
    assert!(recovery.recheck(&recovered)?);

    let cancel = AtomicBool::new(false);
    let portable_dir = dir.path().join("Temporary Portable");
    let relocated = dir.path().join("Relocated Portable");
    assert_eq!(write_portable_copy(&cut, &portable_dir, &cancel)?.assets, 1);
    fs::rename(&portable_dir, &relocated)?;
    fs::rename(&old_source, old_source.with_extension("withheld"))?;
    let receipt = verify_portable_copy(&relocated, &cancel)?;
    let portable = Timeline::load(&receipt.project_file)?;
    assert_eq!(portable.scenes3d, cut.scenes3d);
    assert_eq!(portable.scene_clips, cut.scene_clips);
    assert_ne!(portable.base.clips[0].media.path, old_source);
    assert_eq!(fs::read(&portable.base.clips[0].media.path)?, source_bytes);
    assert_eq!(fs::read(&project)?, original_wire);
    assert!(!old_source.exists());
    Ok(())
}
