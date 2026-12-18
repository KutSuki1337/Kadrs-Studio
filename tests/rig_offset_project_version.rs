use anyhow::Result;
use kadrs::{
    branches::BranchStore,
    catalog_portable::{verify_portable_copy, write_portable_copy},
    model::Media,
    native_v1::NativeV1,
    recovery::RecoveryStore,
    scene3d::{SceneCamera, SceneDocument, SceneId, SceneLight, SceneObject},
    scene3d_motion::{SceneAnimation, SceneTime},
    scene_mesh::{MeshTriangle, SceneMesh, SceneMeshId},
    scene_rig::{
        RigChannel, RigInfluence, RigInterpolation, RigJoint, RigKey, RigLocal, RigNode,
        RigProperty, SceneRig,
    },
    scene_rig_offsets::RigOffsetKey,
    timeline::Timeline,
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

fn triangle() -> SceneMesh {
    SceneMesh {
        positions: vec![[-0.4, -0.5, 0.0], [0.5, -0.4, 0.0], [0.0, 0.6, 0.0]],
        triangles: vec![MeshTriangle {
            indices: [0, 1, 2],
            color: [150, 210, 235],
            double_sided: true,
        }],
    }
}

fn one_joint() -> SceneRig {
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
                    rotation_xyzw: [0., 0., 0., 1.],
                    scale: [1.0; 3],
                },
            },
        ],
        joints: vec![RigJoint {
            node: 1,
            inverse_bind: ID,
        }],
        influences: vec![
            RigInfluence {
                joints: [0; 4],
                weights: [1., 0., 0., 0.],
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
                    value: [0.75, 0.0, 0.0, 0.0],
                },
            ],
        }],
        motion_amount: 0.0,
    }
}

fn add_rig(t: &mut Timeline) -> Result<(SceneId, SceneMeshId)> {
    let id = t.new_scene_3d("Один общий ресурс".into())?;
    let mut draft = t.scenes3d[&id].clone();
    let (mesh, _) = draft.insert_skin(triangle(), one_joint(), "Живая сетка")?;
    t.update_scene_3d(id, draft)?;
    Ok((id, mesh))
}

fn make_key(
    t: &mut Timeline,
    scene: SceneId,
    mesh: SceneMeshId,
    time_us: u32,
    delta: [f32; 3],
) -> Result<()> {
    let mut draft = t.scenes3d[&scene].clone();
    draft.set_rig_joint_offset_key(mesh, 1, RigOffsetKey { time_us, delta })?;
    t.update_scene_3d(scene, draft)
}

fn read_json(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

#[test]
fn legacy_v21_scene_bytes_and_older_project_saves_stay_exact() -> Result<()> {
    // Exact 0.30 SceneDocument constructor wire order, before offsets existed.
    #[derive(Serialize)]
    struct V21<'a> {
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
        #[serde(skip_serializing_if = "SceneAnimation::is_empty")]
        animation: &'a SceneAnimation,
    }

    fn legacy(doc: &SceneDocument) -> V21<'_> {
        V21 {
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
            animation: &doc.animation,
        }
    }

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("Нет ручных ключей.kadrs");
    let empty = Timeline::default();
    let mut static_only = empty.clone();
    let id = static_only.new_scene_3d("Сетка без скелета".into())?;
    let mut draft = static_only.scenes3d[&id].clone();
    draft.insert_mesh(triangle(), "Static")?;
    static_only.update_scene_3d(id, draft)?;
    let mut rigged = Timeline::default();
    add_rig(&mut rigged)?;
    for (old, version) in [(empty, 10), (static_only, 20), (rigged, 21)] {
        assert!(!old.has_manual_scene_rig_offsets());
        for doc in old.scenes3d.values() {
            let legacy_bytes = serde_json::to_vec_pretty(&legacy(doc))?;
            assert_eq!(serde_json::to_vec_pretty(doc)?, legacy_bytes);
            let parse: SceneDocument = serde_json::from_slice(&legacy_bytes)?;
            assert_eq!(parse, *doc);
        }
        old.save(&path)?;
        let bytes = fs::read(&path)?;
        assert_eq!(read_json(&path)?["version"], version);
        assert!(!String::from_utf8_lossy(&bytes).contains("mesh_rig_offsets"));
        let reopened = Timeline::load(&path)?;
        assert_eq!(reopened, old);
        reopened.save(&path)?;
        assert_eq!(fs::read(&path)?, bytes);
    }
    Ok(())
}

#[test]
fn unplaced_zero_key_uses_v22_and_last_delete_returns_to_v21() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("Черновик без S1.kadrs");
    let mut cut = Timeline::default();
    let (scene, mesh) = add_rig(&mut cut)?;
    let v21_doc = cut.scenes3d[&scene].clone();
    let retained = Arc::clone(&v21_doc.mesh_rigs[&mesh]);
    make_key(&mut cut, scene, mesh, 2_608_901, [0.0; 3])?;
    assert!(cut.has_manual_scene_rig_offsets());
    assert_eq!(cut.duration_ms(), 0);
    cut.save(&path)?;
    assert_eq!(read_json(&path)?["version"], 22);
    assert_eq!(Timeline::load(&path)?, cut);
    assert!(Arc::ptr_eq(
        &retained,
        &cut.scenes3d[&scene].mesh_rigs[&mesh]
    ));
    let live_v22 = cut.clone();
    let mut remove = cut.scenes3d[&scene].clone();
    assert!(!remove.remove_rig_joint_offset_key(mesh, 1, 2_608_902)?);
    assert_eq!(remove, cut.scenes3d[&scene]);
    assert!(remove.remove_rig_joint_offset_key(mesh, 1, 2_608_901)?);
    cut.update_scene_3d(scene, remove)?;
    assert!(cut.scenes3d[&scene].mesh_rig_offsets.is_empty());
    assert!(!cut.has_manual_scene_rig_offsets());
    assert_eq!(cut.scenes3d[&scene].revision, v21_doc.revision + 2);
    assert_eq!(cut.scenes3d[&scene].mesh_rigs, v21_doc.mesh_rigs);
    assert!(live_v22.has_manual_scene_rig_offsets());
    cut.save(&path)?;
    assert_eq!(read_json(&path)?["version"], 21);
    assert!(!String::from_utf8_lossy(&fs::read(&path)?).contains("mesh_rig_offsets"));
    assert_eq!(Timeline::load(&path)?, cut);
    Ok(())
}

#[test]
fn two_live_placements_restore_and_reopen_from_v22_branch_recovery_and_portable() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("Ручная правка скелета #1.kadrs");
    let mut cut = Timeline::default();
    let (scene, mesh) = add_rig(&mut cut)?;
    let a = cut.add_scene_clip(scene, 250, 83, 991)?;
    let b = cut.add_scene_clip(scene, 2_200, 791, 1_850)?;
    assert_ne!(a, b);
    let before = cut.clone();
    before.save(&path)?;
    let main_v21 = fs::read(&path)?;
    let branch = BranchStore::for_project(&path)?;
    let baseline = branch.snapshot("До ручных ключей", &before)?;
    let stale = cut.scenes3d[&scene].clone();
    make_key(&mut cut, scene, mesh, 575_001, [0.25, -0.5, 0.75])?;
    assert_eq!(cut.scene_clips, before.scene_clips);
    assert_eq!(cut.duration_ms(), before.duration_ms());
    assert_eq!(cut.scenes3d[&scene].revision, stale.revision + 1);
    let saved_content = cut.clone();
    assert!(cut.update_scene_3d(scene, stale).is_err());
    assert_eq!(cut, saved_content);

    let active = branch.snapshot("После ручных ключей", &cut)?;
    let branch_file = branch
        .directory()
        .join(format!("revision-{:04}.kbranch", active.id.get()));
    assert_eq!(read_json(&branch_file)?["timeline_version"], 22);
    assert_eq!(branch.load(active.id)?.1, cut);
    assert_eq!(branch.restore(active.id, &before)?.timeline, cut);
    assert_eq!(branch.restore(baseline.id, &cut)?.timeline, before);
    assert_eq!(fs::read(&path)?, main_v21);
    let recovery = RecoveryStore::for_project(&path)?;
    recovery.snapshot(&cut)?;
    let checkpoint = path.parent().unwrap().join(format!(
        "{}.autosave/latest.json",
        path.file_name().unwrap().to_string_lossy()
    ));
    assert_eq!(read_json(&checkpoint)?["timeline_version"], 22);
    assert_eq!(recovery.load()?.unwrap(), cut);

    let portable_dir = dir.path().join("Копия без доступа к исходному GLB");
    let cancel = AtomicBool::new(false);
    let portable = write_portable_copy(&cut, &portable_dir, &cancel)?;
    assert_eq!(portable.assets, 0);
    assert_eq!(verify_portable_copy(&portable_dir, &cancel)?.assets, 0);
    assert_eq!(read_json(&portable.project_file)?["version"], 22);
    let reopen = Timeline::load(&portable.project_file)?;
    assert_eq!(reopen, cut);
    let doc = &reopen.scenes3d[&scene];
    assert_eq!(
        doc.mesh_rigs[&mesh].animation,
        before.scenes3d[&scene].mesh_rigs[&mesh].animation
    );
    let exact = &doc.mesh_rig_offsets[&mesh].tracks[0].keys[0];
    assert_eq!((exact.time_us, exact.delta), (575_001, [0.25, -0.5, 0.75]));

    // The same version gate applies to an ordinary file and both sidecars.
    for (target, key) in [
        (&branch_file, "timeline_version"),
        (&checkpoint, "timeline_version"),
    ] {
        let bytes = fs::read(target)?;
        let mut forged = read_json(target)?;
        forged[key] = json!(21);
        fs::write(target, serde_json::to_vec(&forged)?)?;
        let problem = if target == &branch_file {
            branch.load(active.id).unwrap_err()
        } else {
            recovery.load().unwrap_err()
        };
        assert!(format!("{problem:#}").contains("Manual joint offsets require timeline version 22"));
        fs::write(target, bytes)?;
    }
    Ok(())
}

#[test]
fn forged_legacy_or_empty_v22_projects_are_rejected_without_rewriting() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("forged.kadrs");
    let mut cut = Timeline::default();
    let (scene, mesh) = add_rig(&mut cut)?;
    let v21 = cut.clone();
    make_key(&mut cut, scene, mesh, 60_001, [0.25, 0.0, 0.0])?;
    cut.save(&path)?;
    let wire = read_json(&path)?;
    for version in [2, 10, 13, 14, 17, 18, 19, 20, 21] {
        let mut forged = wire.clone();
        forged["version"] = json!(version);
        let bytes = serde_json::to_vec(&forged)?;
        fs::write(&path, &bytes)?;
        let message = format!("{:#}", Timeline::load(&path).unwrap_err());
        assert!(
            message.contains(&format!(
                "Manual joint offsets require timeline version 22; found {version}"
            )),
            "{message}"
        );
        assert_eq!(fs::read(&path)?, bytes);
    }
    let old_v1 = json!({"version":1,"project":v21.base,"timeline":wire["timeline"]});
    let bytes = serde_json::to_vec(&old_v1)?;
    fs::write(&path, &bytes)?;
    assert!(format!("{:#}", Timeline::load(&path).unwrap_err())
        .contains("3D scenes are not supported by timeline version 1"));
    assert_eq!(fs::read(&path)?, bytes);

    let mut empty = json!({"version":22,"timeline":v21});
    for explicit_empty in [false, true] {
        if explicit_empty {
            empty["timeline"]["scenes3d"]["1"]["mesh_rig_offsets"] = json!({});
        }
        let bytes = serde_json::to_vec(&empty)?;
        fs::write(&path, &bytes)?;
        assert!(format!("{:#}", Timeline::load(&path).unwrap_err())
            .contains("Timeline version 22 requires manual joint offsets"));
        assert_eq!(fs::read(&path)?, bytes);
    }
    Ok(())
}

#[test]
fn native_v1_keeps_its_guard_and_each_s1_trim_keeps_the_rational_clock() -> Result<()> {
    let dir = tempfile::tempdir()?;
    // This is a persistence/authoring proof, not a decoded CFR proof. Native
    // media eligibility remains the separate check used by the real editor.
    let media = dir.path().join("native-model-fixture.mp4");
    fs::write(&media, b"Model-only Native V1 path fixture")?;
    for fps in [24, 60, 120] {
        let mut cut = Timeline::default();
        cut.base.fps = fps;
        cut.append_video(Media {
            path: media.clone(),
            duration_ms: 4_000,
            has_audio: false,
        })?;
        cut.trim_video(0, 1_000, 3_000)?;
        let native = NativeV1::from_legacy(&cut)?;
        cut.native_v1 = Some(native.clone());
        let (scene, mesh) = add_rig(&mut cut)?;
        cut.add_scene_clip(scene, 250, 83, 991)?;
        cut.add_scene_clip(scene, 2_200, 791, 1_850)?;
        let old_shadow = cut.base.clone();
        make_key(&mut cut, scene, mesh, 1_550_007, [0.0, 0.25, 0.0])?;
        assert_eq!(cut.native_v1.as_ref(), Some(&native));
        assert_eq!(cut.base, old_shadow);
        for clip in &cut.scene_clips {
            let first = round_frame(clip.start_ms, fps);
            let end = round_frame(clip.checked_end_ms().unwrap(), fps);
            let exact = SceneTime::for_clip_frame(clip, first + 1, fps)?;
            let expected = 1_000.0 * clip.in_ms as f64 + 1_000_000.0 / f64::from(fps);
            assert!((exact.as_microseconds_f64() - expected).abs() < 1e-8);
            assert!(
                (exact.as_microseconds_f64() - 1_000.0 * exact.rounded_ms() as f64).abs() > 0.1
            );
            assert_eq!(
                SceneTime::for_clip_frame(clip, first, fps)?,
                SceneTime::at_ms(clip.in_ms)
            );
            assert!(SceneTime::for_clip_frame(clip, end, fps).is_err());
        }
        let saved = cut.clone();
        assert!(cut.trim_video(0, 1_001, 3_001).is_err());
        assert_eq!(cut, saved);
        let path = dir.path().join(format!("native-{fps}.kadrs"));
        cut.save(&path)?;
        assert_eq!(read_json(&path)?["version"], 22);
        assert_eq!(Timeline::load(&path)?, cut);
        let mut bad = read_json(&path)?;
        bad["timeline"]["base"]["clips"][0]["in_ms"] = json!(1_001);
        bad["timeline"]["base"]["clips"][0]["out_ms"] = json!(3_001);
        fs::write(&path, serde_json::to_vec(&bad)?)?;
        assert!(format!("{:#}", Timeline::load(&path).unwrap_err())
            .contains("does not match its projected legacy trim"));
    }
    Ok(())
}

fn round_frame(ms: u64, fps: u32) -> u64 {
    (ms * u64::from(fps) + 500) / 1_000
}
