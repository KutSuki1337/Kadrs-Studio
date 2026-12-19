//! Model and persistence checks for an embedded rig with transparent
//! background. Media bytes in the Portable case are storage-only.
use anyhow::{Context, Result};
use kadrs::{
    branches::BranchStore,
    branches_compare::{MergeKey, MergePlan, MergeStatus},
    catalog_portable::{verify_portable_copy, write_portable_copy},
    model::Media,
    recovery::RecoveryStore,
    scene3d::{SceneDocument, SceneId, ScenePrimitive},
    scene3d_motion::{evaluate_scene, SceneCameraKey, SceneTime},
    scene_material::{SceneBaseColor, SceneMaterial},
    scene_mesh::{MeshTriangle, SceneMesh, SceneMeshId},
    scene_rig::{
        RigChannel, RigInfluence, RigInterpolation, RigJoint, RigKey, RigLocal, RigNode,
        RigProperty, SceneRig,
    },
    scene_rig_offsets::RigOffsetKey,
    scene_rig_rotations::RigRotationKey,
    timeline::Timeline,
};
use serde::Serialize;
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

fn geometry() -> (SceneMesh, SceneRig, SceneMaterial) {
    (
        SceneMesh {
            positions: vec![[-0.5, 0.0, 0.0], [0.5, 0.0, 0.0], [0.0, 0.8, 0.0]],
            triangles: vec![MeshTriangle {
                indices: [0, 1, 2],
                color: [20, 70, 120],
                double_sided: true,
            }],
        },
        SceneRig {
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
                keys: vec![
                    RigKey {
                        time_us: 0,
                        value: [0.0; 4],
                    },
                    RigKey {
                        time_us: 750_000,
                        value: [3.0, 0.0, 0.0, 0.0],
                    },
                ],
            }],
            motion_amount: 1.0,
        },
        SceneMaterial {
            base_color: Arc::new(SceneBaseColor {
                width: 1,
                height: 1,
                rgb: vec![47, 105, 163],
                triangle_uv: vec![[[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]],
            }),
            gain_percent: 100,
        },
    )
}

fn add_opaque_rig(cut: &mut Timeline, with_texture: bool) -> Result<(SceneId, SceneMeshId, u64)> {
    let id = cut.new_scene_3d("Existing opaque imported rig".into())?;
    let mut scene = cut.scenes3d[&id].clone();
    let (mesh, rig, material) = geometry();
    let (resource, instance) = scene.insert_mesh_with_material(
        mesh,
        Some(rig),
        with_texture.then_some(material),
        "Rig",
    )?;
    cut.update_scene_3d(id, scene)?;
    Ok((id, resource, instance))
}

fn set_alpha(cut: &mut Timeline, id: SceneId, on: bool) -> Result<()> {
    let mut scene = cut.scenes3d[&id].clone();
    scene.transparent_background = on;
    cut.update_scene_3d(id, scene)
}

fn add_old_alpha_scene(cut: &mut Timeline, with_keys: bool) -> Result<SceneId> {
    let id = cut.new_scene_3d("Independent old alpha".into())?;
    let mut scene = cut.scenes3d[&id].clone();
    scene.transparent_background = true;
    if with_keys {
        scene.animation.camera.push(SceneCameraKey {
            ms: 0,
            value: scene.camera,
        });
    }
    cut.update_scene_3d(id, scene)?;
    Ok(id)
}

#[test]
fn v61_requires_flag_and_rig_in_same_scene_and_preserves_old_envelopes() -> Result<()> {
    let root = tempfile::tempdir()?;
    let p = root.path().join("Version.kadrs");
    let bad = root.path().join("Forged.kadrs");
    let mut cut = Timeline::default();
    let (id, _, _) = add_opaque_rig(&mut cut, true)?;
    let name = id.0.to_string();
    let (legacy, initial) = save(&cut, &p)?;
    assert_eq!(initial["version"], 24);
    let json_rig = &initial["timeline"]["scenes3d"][name.as_str()];
    assert!(json_rig.get("transparent_background").is_none());
    assert_eq!(save(&Timeline::load(&p)?, &p)?.0, legacy);

    let static_alpha = add_old_alpha_scene(&mut cut, false)?;
    let (baseline59, mut faked) = save(&cut, &p)?;
    assert_eq!(faked["version"], 59);
    faked["version"] = json!(61); // An opaque rig and a different alpha scene do not qualify.
    reject_wire(&bad, &faked)?;
    assert_eq!(save(&Timeline::load(&p)?, &p)?.0, baseline59);
    let dynamic_alpha = add_old_alpha_scene(&mut cut, true)?;
    let (baseline60, mut faked) = save(&cut, &p)?;
    assert_eq!(faked["version"], 60);
    faked["version"] = json!(61); // Neither does unrelated primitive animation.
    reject_wire(&bad, &faked)?;
    assert_eq!(save(&Timeline::load(&p)?, &p)?.0, baseline60);

    set_alpha(&mut cut, id, true)?;
    let (bytes, wire) = save(&cut, &p)?;
    assert_eq!(wire["version"], 61);
    assert!(cut.scene_clips.is_empty());
    assert_eq!(save(&Timeline::load(&p)?, &p)?.0, bytes);
    assert!(cut.scenes3d[&id].has_rigged_transparent_background());
    assert!(!cut.scenes3d[&id].has_animated_transparent_background());
    assert!(cut.scenes3d[&dynamic_alpha].has_animated_transparent_background());
    assert!(cut.scenes3d[&static_alpha].transparent_background);
    for version in [1, 17, 21, 24, 57, 58, 59, 60, 62] {
        let mut forged = wire.clone();
        forged["version"] = json!(version);
        reject_wire(&bad, &forged)?;
    }
    for value in [Value::Null, json!(false), json!("true"), json!(1)] {
        let mut forged = wire.clone();
        forged["timeline"]["scenes3d"][name.as_str()]["transparent_background"] = value;
        reject_wire(&bad, &forged)?;
    }
    let raw = String::from_utf8(bytes)?;
    let duplicate = raw.replacen(
        "\"transparent_background\": true",
        "\"transparent_background\": true, \"transparent_background\": false",
        1,
    );
    assert_ne!(raw, duplicate);
    fs::write(&bad, duplicate)?;
    assert!(Timeline::load(&bad).is_err());

    let mut restored = cut.clone();
    restored
        .scenes3d
        .get_mut(&id)
        .unwrap()
        .transparent_background = false;
    restored.scenes3d.get_mut(&id).unwrap().revision -= 1;
    assert_eq!(save(&restored, &p)?.0, baseline60);
    set_alpha(&mut cut, id, false)?;
    assert_eq!(save(&cut, &p)?.1["version"], 60); // Ordinary Clear keeps other tiers.
    Ok(())
}

fn keep_serialized_bytes<T: Serialize, R>(
    value: &mut T,
    refused: impl FnOnce(&mut T) -> Result<R>,
) -> Result<()> {
    let before = serde_json::to_vec(value)?;
    assert!(refused(value).is_err());
    assert_eq!(serde_json::to_vec(value)?, before);
    Ok(())
}

#[test]
fn supported_shape_distinguishes_dormant_resources_from_unsupported_ones() -> Result<()> {
    let root = tempfile::tempdir()?;
    let p = root.path().join("Dormant.kadrs");
    let bad = root.path().join("Infeasible.kadrs");
    let mut cut = Timeline::default();
    let (id, asset, instance) = add_opaque_rig(&mut cut, true)?;
    let opaque = cut.scenes3d[&id].clone();
    assert!(opaque.supports_imported_rig_transparent_background());
    assert!(!opaque.supports_animated_transparent_background());
    assert!(!opaque.has_rigged_transparent_background());
    let offset = RigOffsetKey {
        time_us: 100_000,
        delta: [0.1, 0.0, 0.0],
    };
    let rotation = RigRotationKey::from_axis_angle(100_000, [0.0, 0.0, 1.0], 10.0)?;
    let (mesh, rig, material) = geometry();
    let mut without_animation = opaque.clone();
    Arc::make_mut(without_animation.mesh_rigs.get_mut(&asset).unwrap())
        .animation
        .clear();
    let mut only_zero_anchor = opaque.clone();
    Arc::make_mut(only_zero_anchor.mesh_rigs.get_mut(&asset).unwrap()).animation[0]
        .keys
        .truncate(1);
    let mut with_cam = opaque.clone();
    with_cam.animation.camera.push(SceneCameraKey {
        ms: 0,
        value: with_cam.camera,
    });
    let mut with_offset = opaque.clone();
    with_offset.set_rig_joint_offset_key(asset, 0, offset)?;
    let mut with_rotation = opaque.clone();
    with_rotation.set_rig_joint_rotation_key(asset, 0, rotation)?;
    let mut with_extra_mesh = opaque.clone();
    let (_, extra_object) = with_extra_mesh.insert_mesh(mesh.clone(), "Extra geometry")?;
    with_extra_mesh
        .objects
        .retain(|object| object.id != extra_object); // Still disallowed when dormant.
    let mut with_second_rig = opaque.clone();
    with_second_rig.insert_skin(mesh.clone(), rig.clone(), "Extra rig")?;
    let mut with_two_instances = opaque.clone();
    let mut duplicate = opaque
        .objects
        .iter()
        .find(|o| o.id == instance)
        .unwrap()
        .clone();
    duplicate.id += 100;
    with_two_instances.objects.push(duplicate);
    let initial = serde_json::to_vec(&cut)?;
    for mut scene in [
        without_animation,
        only_zero_anchor,
        with_cam,
        with_offset,
        with_rotation,
        with_extra_mesh,
        with_second_rig,
        with_two_instances,
    ] {
        scene.validate()?; // All are valid in the unchanged opaque editor.
        assert!(!scene.supports_imported_rig_transparent_background());
        assert!(!scene.supports_transparent_background());
        scene.transparent_background = true;
        assert!(scene.has_rigged_transparent_background()); // Tier marker is not a validity shortcut.
        assert!(scene.validate().is_err());
        assert!(cut.update_scene_3d(id, scene).is_err());
        assert_eq!(serde_json::to_vec(&cut)?, initial);
    }

    set_alpha(&mut cut, id, true)?;
    let mut draft = cut.scenes3d[&id].clone();
    keep_serialized_bytes(&mut draft, |s| s.insert_mesh(mesh.clone(), "Refused"))?;
    keep_serialized_bytes(&mut draft, |s| s.insert_skin(mesh.clone(), rig, "Refused"))?;
    keep_serialized_bytes(&mut draft, |s| {
        s.insert_mesh_with_material(mesh, None, Some(material), "Refused")
    })?;
    keep_serialized_bytes(&mut draft, |s| s.set_rig_joint_offset_key(asset, 0, offset))?;
    keep_serialized_bytes(&mut draft, |s| {
        s.set_rig_joint_rotation_key(asset, 0, rotation)
    })?;

    let mut invalid_wire = save(&cut, &p)?.1;
    invalid_wire["timeline"]["scenes3d"]["1"]["mesh_rigs"]["1"]["animation"] = json!([]);
    reject_wire(&bad, &invalid_wire)?; // Schema marker alone does not bypass validation.
    draft.set_rig_motion_amount(asset, 0.0)?;
    assert!(draft.supports_imported_rig_transparent_background());
    assert!(!draft.has_temporal_content());
    let sampled = evaluate_scene(&draft, SceneTime::at_ms(500))?;
    assert!(sampled.transparent_background);
    assert!(sampled.mesh_rigs.is_empty());
    assert_eq!(
        sampled.mesh_assets[&asset].positions,
        opaque.mesh_assets[&asset].positions
    );
    assert_eq!(sampled.mesh_materials, opaque.mesh_materials);
    cut.update_scene_3d(id, draft)?;
    assert_eq!(save(&cut, &p)?.1["version"], 61);
    let mut uninstanced = cut.scenes3d[&id].clone();
    uninstanced.objects.retain(|object| object.id != instance);
    uninstanced.set_rig_motion_amount(asset, 1.)?;
    assert!(!uninstanced.has_temporal_content());
    cut.update_scene_3d(id, uninstanced)?;
    assert_eq!(save(&cut, &p)?.1["version"], 61);
    let reopened = Timeline::load(&p)?;
    assert_eq!(reopened, cut);
    let asset_doc = &reopened.scenes3d[&id];
    assert!(asset_doc.mesh_rigs.contains_key(&asset));
    assert!(asset_doc.mesh_materials.contains_key(&asset));
    let sampled_dormant = evaluate_scene(asset_doc, SceneTime::at_ms(500))?;
    assert!(sampled_dormant.transparent_background);
    assert!(sampled_dormant.mesh_assets.is_empty());
    assert!(sampled_dormant.mesh_materials.is_empty());
    assert!(sampled_dormant
        .objects
        .iter()
        .all(|obj| !matches!(obj.primitive, ScenePrimitive::Mesh(_))));
    Ok(())
}

#[test]
fn linked_rig_revision_keeps_both_source_trims_in_reopen_branch_recovery_and_portable() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let media = root.path().join("Storage-only original.mp4");
    let source_bytes = b"Portable asset identity, not video footage";
    fs::write(&media, source_bytes)?;
    let mut base = Timeline::default();
    (base.base.width, base.base.height, base.base.fps) = (320, 180, 24);
    base.append_video(Media {
        path: media.clone(),
        duration_ms: 2_500,
        has_audio: false,
    })?;
    let (id, asset, _instance) = add_opaque_rig(&mut base, false)?;
    let first = base.add_scene_clip(id, 500, 125, 1125)?;
    let second = base.add_scene_clip(id, 1500, 375, 1125)?;
    let project = root.path().join("Before.kadrs");
    let anchor = base
        .save_with_recovery_anchor(&project)?
        .context("exact v21 anchor")?;
    let old_wire = fs::read(&project)?;
    assert_eq!(serde_json::from_slice::<Value>(&old_wire)?["version"], 21);
    let mut cut = base.clone();
    let old = base.scenes3d[&id].clone();
    let mut active = old.clone();
    active.transparent_background = true;
    cut.update_scene_3d(id, active.clone())?;
    assert_eq!(cut.scenes3d[&id].revision, old.revision + 1);
    assert_eq!(cut.scene_clips, base.scene_clips);
    assert_eq!(
        [cut.scene_clips[0].id, cut.scene_clips[1].id],
        [first, second]
    );
    assert_eq!(cut.base, base.base);
    let committed = serde_json::to_vec(&cut)?;
    cut.update_scene_3d(id, active)?; // Exact repeated content is a no-op, even with its former revision.
    assert!(cut.update_scene_3d(id, old).is_err());
    assert_eq!(serde_json::to_vec(&cut)?, committed);

    let candidate = root.path().join("After.kadrs");
    let (raw, wire) = save(&cut, &candidate)?;
    assert_eq!(wire["version"], 61);
    let reopened = Timeline::load(&candidate)?;
    assert_eq!(save(&reopened, &candidate)?.0, raw);
    let doc: &SceneDocument = &reopened.scenes3d[&id];
    assert!(doc.has_temporal_content());
    assert!(doc.has_rigged_transparent_background());
    for fps in [24_u32, 60, 120] {
        let rate = u64::from(fps);
        let seam = rate * 3 / 2;
        for (window, start, end, source_in) in [
            (&reopened.scene_clips[0], rate / 2, seam, 125),
            (&reopened.scene_clips[1], seam, rate * 9 / 4, 375),
        ] {
            assert!(SceneTime::for_clip_frame(window, start - 1, fps).is_err());
            assert!(SceneTime::for_clip_frame(window, end, fps).is_err());
            assert_eq!(
                SceneTime::for_clip_frame(window, start, fps)?,
                SceneTime::at_ms(source_in)
            );
            for frame in [start, start + 1, end - 1] {
                let time = SceneTime::for_clip_frame(window, frame, fps)?;
                let expected_shift = (3.0 * (source_in * rate + (frame - start) * 1000) as f64
                    / (750 * rate) as f64)
                    .min(3.0);
                let pose = evaluate_scene(doc, time)?;
                assert!(pose.transparent_background);
                let x = f64::from(pose.mesh_assets[&asset].positions[0][0]);
                assert!((x - (-0.5 + expected_shift)).abs() < 1e-6);
            }
        }
    }

    let store = BranchStore::for_project(&project)?;
    let old = store.snapshot("Opaque", &base)?;
    let new = store.snapshot("Rig alpha", &cut)?;
    assert_eq!(store.restore(old.id, &cut)?.timeline, base);
    assert_eq!(store.restore(new.id, &base)?.timeline, cut);
    let diff = MergePlan::compare(Some(&base), &base, &cut)?;
    assert!(diff
        .rows()
        .iter()
        .any(|row| row.key == MergeKey::Other && row.status == MergeStatus::Unsupported));
    assert!(diff.apply(&base, &[MergeKey::Other]).is_err());
    let recovery = RecoveryStore::for_project(&project)?;
    recovery.snapshot_anchored(&anchor, &cut)?;
    let preview = recovery
        .review(false)?
        .context("v61 from anchored opaque v21")?;
    assert_eq!(preview.timeline, cut);
    assert!(recovery.recheck(&preview)?);

    let stop = AtomicBool::new(false);
    let package = root.path().join("Portable");
    let moved = root.path().join("Moved");
    assert_eq!(write_portable_copy(&cut, &package, &stop)?.assets, 1);
    fs::rename(&package, &moved)?;
    fs::rename(&media, media.with_extension("withheld"))?;
    let receipt = verify_portable_copy(&moved, &stop)?;
    let portable = Timeline::load(&receipt.project_file)?;
    assert_eq!(portable.scenes3d, cut.scenes3d);
    assert_eq!(portable.scene_clips, cut.scene_clips);
    assert_ne!(portable.base.clips[0].media.path, media);
    assert_eq!(fs::read(&portable.base.clips[0].media.path)?, source_bytes);
    assert_eq!(fs::read(&project)?, old_wire);
    assert!(!media.exists());
    Ok(())
}
