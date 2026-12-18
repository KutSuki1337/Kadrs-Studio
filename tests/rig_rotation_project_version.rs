use anyhow::Result;
use kadrs::{
    branches::BranchStore,
    catalog_portable::{verify_portable_copy, write_portable_copy},
    recovery::RecoveryStore,
    scene3d::{SceneCamera, SceneDocument, SceneId, SceneLight, SceneObject},
    scene3d_motion::SceneAnimation,
    scene_mesh::{MeshTriangle, SceneMesh, SceneMeshId},
    scene_rig::{
        RigChannel, RigInfluence, RigInterpolation, RigJoint, RigKey, RigLocal, RigNode,
        RigProperty, SceneRig,
    },
    scene_rig_offsets::{RigOffsetKey, RigOffsetTracks},
    scene_rig_rotations::RigRotationKey,
    timeline::{AudioClip, Timeline},
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::{atomic::AtomicBool, Arc},
};

const ID: [f32; 16] = [
    1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.,
];

fn mesh() -> SceneMesh {
    SceneMesh {
        positions: vec![[-0.7, -0.5, 0.0], [0.55, -0.42, 0.0], [0.11, 0.62, 0.0]],
        triangles: vec![MeshTriangle {
            indices: [0, 1, 2],
            color: [225, 75, 35],
            double_sided: true,
        }],
    }
}

fn rig() -> SceneRig {
    SceneRig {
        nodes: vec![
            RigNode {
                parent: None,
                bind: RigLocal::Matrix(ID),
            },
            RigNode {
                parent: Some(0),
                bind: RigLocal::Trs {
                    translation: [0.0; 3],
                    rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
                    scale: [1.0; 3],
                },
            },
        ],
        joints: vec![
            RigJoint {
                node: 0,
                inverse_bind: ID,
            },
            RigJoint {
                node: 1,
                inverse_bind: ID,
            },
        ],
        influences: vec![
            RigInfluence {
                joints: [1, 0, 0, 0],
                weights: [1.0, 0.0, 0.0, 0.0]
            };
            3
        ],
        animation: vec![RigChannel {
            node: 1,
            target: RigProperty::Translation,
            interpolation: RigInterpolation::Linear,
            keys: vec![
                RigKey {
                    time_us: 0,
                    value: [0.0; 4],
                },
                RigKey {
                    time_us: 1_000_000,
                    value: [0.25, 0.0, 0.0, 0.0],
                },
            ],
        }],
        motion_amount: 0.35,
    }
}

fn insert_skin(t: &mut Timeline) -> Result<(SceneId, SceneMeshId)> {
    let scene = t.new_scene_3d("Один живой скелет".into())?;
    let mut draft = t.scenes3d[&scene].clone();
    let (mesh, _) = draft.insert_skin(mesh(), rig(), "Отдельный ресурс")?;
    t.update_scene_3d(scene, draft)?;
    Ok((scene, mesh))
}

fn with_xyz() -> Result<(Timeline, SceneId, SceneMeshId)> {
    let mut t = Timeline::default();
    let (scene, mesh) = insert_skin(&mut t)?;
    let mut draft = t.scenes3d[&scene].clone();
    // Translation remains legal even on this skinned matrix-authored parent.
    draft.set_rig_joint_offset_key(
        mesh,
        0,
        RigOffsetKey {
            time_us: 107_331,
            delta: [0.15, 0.25, -0.5],
        },
    )?;
    t.update_scene_3d(scene, draft)?;
    Ok((t, scene, mesh))
}

fn add_rotation(
    t: &mut Timeline,
    scene: SceneId,
    mesh: SceneMeshId,
    key: RigRotationKey,
) -> Result<()> {
    let mut draft = t.scenes3d[&scene].clone();
    draft.set_rig_joint_rotation_key(mesh, 1, key)?;
    t.update_scene_3d(scene, draft)
}

fn json_file(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn quaternion_key() -> Result<RigRotationKey> {
    RigRotationKey::from_axis_angle(675_013, [0.3, 0.4, 0.5], -82.0)
}

#[test]
fn older_scene_wire_order_and_v20_v21_v22_projects_are_unchanged() -> Result<()> {
    // Exact 0.31 scene field order before introducing the rotation map.
    #[derive(Serialize)]
    struct V22<'a> {
        id: SceneId,
        name: &'a str,
        revision: u64,
        duration_ms: u64,
        camera: SceneCamera,
        light: SceneLight,
        background: [u8; 3],
        objects: &'a [SceneObject],
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        mesh_assets: &'a BTreeMap<SceneMeshId, Arc<SceneMesh>>,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        mesh_rigs: &'a BTreeMap<SceneMeshId, Arc<SceneRig>>,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        mesh_rig_offsets: &'a BTreeMap<SceneMeshId, Arc<RigOffsetTracks>>,
        #[serde(skip_serializing_if = "SceneAnimation::is_empty")]
        animation: &'a SceneAnimation,
    }

    fn legacy(doc: &SceneDocument) -> V22<'_> {
        V22 {
            id: doc.id,
            name: &doc.name,
            revision: doc.revision,
            duration_ms: doc.duration_ms,
            camera: doc.camera,
            light: doc.light,
            background: doc.background,
            objects: &doc.objects,
            mesh_assets: &doc.mesh_assets,
            mesh_rigs: &doc.mesh_rigs,
            mesh_rig_offsets: &doc.mesh_rig_offsets,
            animation: &doc.animation,
        }
    }

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("Только старые слои.kadrs");
    let (mut offset, id, _) = with_xyz()?;
    // Also cover the neighbouring non-empty camera animation field.
    let mut doc = offset.scenes3d[&id].clone();
    doc.animation
        .camera
        .push(kadrs::scene3d_motion::SceneCameraKey {
            ms: 310,
            value: doc.camera,
        });
    offset.update_scene_3d(id, doc)?;

    let empty = Timeline::default();
    let mut skin = empty.clone();
    insert_skin(&mut skin)?;
    let mut static_only = empty.clone();
    let id = static_only.new_scene_3d("Статическая сетка".into())?;
    let mut draft = static_only.scenes3d[&id].clone();
    draft.insert_mesh(mesh(), "Static")?;
    static_only.update_scene_3d(id, draft)?;

    for (old, v) in [(empty, 10), (static_only, 20), (skin, 21), (offset, 22)] {
        assert!(!old.has_manual_scene_rig_rotations());
        for doc in old.scenes3d.values() {
            let previous_bytes = serde_json::to_vec_pretty(&legacy(doc))?;
            assert_eq!(serde_json::to_vec_pretty(doc)?, previous_bytes);
            assert_eq!(
                serde_json::from_slice::<SceneDocument>(&previous_bytes)?,
                *doc
            );
        }
        old.save(&path)?;
        let bytes = fs::read(&path)?;
        assert_eq!(json_file(&path)?["version"], v);
        assert!(!String::from_utf8_lossy(&bytes).contains("mesh_rig_rotations"));
        let read = Timeline::load(&path)?;
        assert_eq!(read, old);
        read.save(&path)?;
        assert_eq!(fs::read(&path)?, bytes);
    }
    Ok(())
}

#[test]
fn unplaced_identity_rotation_uses_v23_and_removal_restores_each_old_version() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("Риг без клипов.kadrs");
    let (with_xyz, translated_scene, translated_mesh) = with_xyz()?;
    let without_xyz = {
        let mut t = Timeline::default();
        let (s, m) = insert_skin(&mut t)?;
        (t, s, m)
    };
    for (mut t, scene, mesh, legacy_version) in [
        (with_xyz, translated_scene, translated_mesh, 22),
        (without_xyz.0, without_xyz.1, without_xyz.2, 21),
    ] {
        let before = t.scenes3d[&scene].clone();
        let key = RigRotationKey::from_axis_angle(3_500_091, [0.0, 1.0, 0.0], 0.0)?;
        add_rotation(&mut t, scene, mesh, key)?;
        let with_rot = t.scenes3d[&scene].clone();
        assert_eq!(with_rot.mesh_rig_offsets, before.mesh_rig_offsets);
        assert!(Arc::ptr_eq(
            &with_rot.mesh_rigs[&mesh],
            &before.mesh_rigs[&mesh]
        ));
        assert!(t.has_manual_scene_rig_rotations());
        assert_eq!(t.duration_ms(), 0);
        t.save(&path)?;
        let active = json_file(&path)?;
        assert_eq!(active["version"], 23);
        assert_eq!(Timeline::load(&path)?, t);

        let mut draft = with_rot.clone();
        assert!(!draft.remove_rig_joint_rotation_key(mesh, 1, 3_500_092)?);
        assert_eq!(draft, with_rot);
        assert!(draft.remove_rig_joint_rotation_key(mesh, 1, 3_500_091)?);
        t.update_scene_3d(scene, draft)?;
        assert!(!t.has_manual_scene_rig_rotations());
        assert_eq!(t.scenes3d[&scene].revision, before.revision + 2);
        t.save(&path)?;
        assert_eq!(json_file(&path)?["version"], legacy_version);
        assert!(!String::from_utf8_lossy(&fs::read(&path)?).contains("mesh_rig_rotations"));
        assert_eq!(t.scenes3d[&scene].mesh_rig_offsets, before.mesh_rig_offsets);
        assert!(with_rot.mesh_rig_rotations.contains_key(&mesh));
        assert_eq!(Timeline::load(&path)?, t);
    }
    Ok(())
}

#[test]
fn forged_v23_and_older_tags_refuse_payload_mismatch_without_edits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("forged-version.kadrs");
    let (mut t, scene, mesh) = with_xyz()?;
    let v22 = t.clone();
    add_rotation(&mut t, scene, mesh, quaternion_key()?)?;
    t.save(&path)?;
    let valid = json_file(&path)?;
    for v in [2, 10, 13, 14, 17, 18, 19, 20, 21, 22] {
        let mut forged = valid.clone();
        forged["version"] = json!(v);
        let wire = serde_json::to_vec(&forged)?;
        fs::write(&path, &wire)?;
        let err = format!("{:#}", Timeline::load(&path).unwrap_err());
        assert!(
            err.contains(&format!(
                "Manual joint rotations require timeline version 23; found {v}"
            )),
            "{err}"
        );
        assert_eq!(fs::read(&path)?, wire);
    }
    let old_v1 = json!({"version":1,"project":v22.base,"timeline":valid["timeline"]});
    let wire = serde_json::to_vec(&old_v1)?;
    fs::write(&path, &wire)?;
    assert!(format!("{:#}", Timeline::load(&path).unwrap_err())
        .contains("3D scenes are not supported by timeline version 1"));
    assert_eq!(fs::read(&path)?, wire);

    let mut forged = json!({"version":23,"timeline":v22});
    for explicit in [false, true] {
        if explicit {
            forged["timeline"]["scenes3d"]["1"]["mesh_rig_rotations"] = json!({});
        }
        let wire = serde_json::to_vec(&forged)?;
        fs::write(&path, &wire)?;
        assert!(format!("{:#}", Timeline::load(&path).unwrap_err())
            .contains("Timeline version 23 requires manual joint rotations"));
        assert_eq!(fs::read(&path)?, wire);
    }
    Ok(())
}

#[test]
fn invalid_rotation_apply_is_atomic_for_draft_and_live_scene() -> Result<()> {
    let (mut cut, scene, mesh) = with_xyz()?;
    let key = quaternion_key()?;
    let previous = cut.scenes3d[&scene].clone();
    let mut draft = previous.clone();
    assert!(draft
        .set_rig_joint_rotation_key(mesh, 0, key.clone())
        .is_err()); // actual joint, matrix bind
    assert!(draft
        .set_rig_joint_rotation_key(mesh, 9, key.clone())
        .is_err());
    assert_eq!(draft, previous);
    add_rotation(&mut cut, scene, mesh, key.clone())?;
    let applied = cut.clone();
    let mut stale = previous;
    stale.set_rig_joint_rotation_key(
        mesh,
        1,
        RigRotationKey {
            time_us: key.time_us + 1,
            ..key
        },
    )?;
    assert!(cut.update_scene_3d(scene, stale).is_err());
    assert_eq!(cut, applied);
    let mut forged = cut.scenes3d[&scene].clone();
    let rotations = Arc::make_mut(forged.mesh_rig_rotations.get_mut(&mesh).unwrap());
    rotations.tracks[0].keys[0].rotation_xyzw = [0.0; 4];
    assert!(cut.update_scene_3d(scene, forged).is_err());
    assert_eq!(cut, applied);
    Ok(())
}

#[test]
fn branch_recovery_and_one_copy_of_repeated_audio_reopen_both_live_s1_trims() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let main_file = dir.path().join("Повороты и звук.kadrs");
    let wav = dir.path().join("original.wav");
    write_silent_pcm(&wav)?;
    let before_audio_bytes = fs::read(&wav)?;
    let (mut cut, scene, mesh) = with_xyz()?;
    cut.add_scene_clip(scene, 250, 83, 991)?;
    cut.add_scene_clip(scene, 2_200, 791, 1_850)?;
    for start_ms in [0, 1_500] {
        cut.audio.push(AudioClip {
            id: cut.fresh_id()?,
            path: wav.clone(),
            source_duration_ms: 500,
            in_ms: 0,
            out_ms: 500,
            start_ms,
            gain: 1.0,
            track: 0,
        });
    }
    let v22 = cut.clone();
    v22.save(&main_file)?;
    let main_v22 = fs::read(&main_file)?;
    let branch = BranchStore::for_project(&main_file)?;
    let old = branch.snapshot("До поворота", &v22)?;
    let key = quaternion_key()?;
    add_rotation(&mut cut, scene, mesh, key)?;
    assert_eq!(cut.scene_clips, v22.scene_clips);
    assert_eq!(cut.duration_ms(), v22.duration_ms());
    assert_eq!(cut.audio, v22.audio);
    let new = branch.snapshot("После поворота", &cut)?;
    let branch_file = branch
        .directory()
        .join(format!("revision-{:04}.kbranch", new.id.get()));
    assert_eq!(json_file(&branch_file)?["timeline_version"], 23);
    assert_eq!(branch.load(new.id)?.1, cut);
    assert_eq!(branch.restore(old.id, &cut)?.timeline, v22);
    assert_eq!(branch.restore(new.id, &v22)?.timeline, cut);

    let recovery = RecoveryStore::for_project(&main_file)?;
    recovery.snapshot(&cut)?;
    let checkpoint = dir
        .path()
        .join("Повороты и звук.kadrs.autosave/latest.json");
    assert_eq!(json_file(&checkpoint)?["timeline_version"], 23);
    assert_eq!(recovery.load()?.unwrap(), cut);

    let cancel = AtomicBool::new(false);
    let root = dir.path().join("Переносимая v23");
    let portable = write_portable_copy(&cut, &root, &cancel)?;
    assert_eq!(portable.assets, 1);
    assert_eq!(verify_portable_copy(&root, &cancel)?.assets, 1);
    let portable_wire = fs::read(&portable.project_file)?;
    assert_eq!(json_file(&portable.project_file)?["version"], 23);
    assert!(!String::from_utf8_lossy(&portable_wire).contains(".glb"));
    let relocated = Timeline::load(&portable.project_file)?;
    assert_eq!(relocated.scene_clips, cut.scene_clips);
    assert_eq!(relocated.scenes3d, cut.scenes3d);
    assert_eq!(relocated.audio.len(), 2);
    assert_eq!(relocated.audio[0].path, relocated.audio[1].path);
    assert_ne!(relocated.audio[0].path, wav);
    assert_eq!(fs::read(&relocated.audio[0].path)?, before_audio_bytes);
    assert_eq!(fs::read(&wav)?, before_audio_bytes);
    assert_eq!(fs::read(&main_file)?, main_v22);

    for file in [&branch_file, &checkpoint] {
        let exact = fs::read(file)?;
        let mut wrong = json_file(file)?;
        wrong["timeline_version"] = json!(22);
        fs::write(file, serde_json::to_vec(&wrong)?)?;
        let problem = if file == &branch_file {
            branch.load(new.id).unwrap_err()
        } else {
            recovery.load().unwrap_err()
        };
        assert!(
            format!("{problem:#}").contains("Manual joint rotations require timeline version 23")
        );
        fs::write(file, exact)?;
    }
    Ok(())
}

fn write_silent_pcm(path: &Path) -> Result<()> {
    let samples = 24_000u32;
    let payload = samples * 4;
    let mut bytes = b"RIFF".to_vec();
    bytes.extend((36 + payload).to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(16u32.to_le_bytes());
    bytes.extend(1u16.to_le_bytes());
    bytes.extend(2u16.to_le_bytes());
    bytes.extend(48_000u32.to_le_bytes());
    bytes.extend(192_000u32.to_le_bytes());
    bytes.extend(4u16.to_le_bytes());
    bytes.extend(16u16.to_le_bytes());
    bytes.extend(b"data");
    bytes.extend(payload.to_le_bytes());
    bytes.resize(44 + payload as usize, 0);
    fs::write(path, bytes)?;
    Ok(())
}
