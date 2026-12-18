use anyhow::Result;
use kadrs::branches::BranchStore;
use kadrs::recovery::RecoveryStore;
use kadrs::scene3d::{SceneCamera, SceneDocument, SceneId, SceneLight, SceneObject};
use kadrs::scene3d_motion::{SceneAnimation, SceneCameraKey, SceneObjectTrack, SceneTransformKey};
use kadrs::timeline::Timeline;
use serde::Serialize;
use serde_json::{json, Value};
use std::fs;

fn motion(scene: &SceneDocument) -> SceneAnimation {
    let second_angle = SceneCamera {
        position: [2.4, 3.8, 6.2],
        fov_y_degrees: 47.0,
        ..scene.camera
    };
    let object = &scene.objects[1];
    let mut turned = object.transform;
    turned.translation = [-0.20, 1.10, 0.32];
    turned.rotation_deg = [10.0, 68.0, -22.0];
    SceneAnimation {
        camera: vec![
            SceneCameraKey {
                ms: 0,
                value: scene.camera,
            },
            SceneCameraKey {
                ms: scene.duration_ms,
                value: second_angle,
            },
        ],
        objects: vec![SceneObjectTrack {
            object_id: object.id,
            keys: vec![
                SceneTransformKey {
                    ms: 200,
                    value: object.transform,
                },
                SceneTransformKey {
                    ms: 2_500,
                    value: turned,
                },
            ],
        }],
    }
}

fn scene(cut: &mut Timeline) -> Result<(SceneId, SceneDocument)> {
    let id = cut.new_scene_3d("Ключи камеры и куба".into())?;
    let doc = cut.scenes3d[&id].clone();
    Ok((id, doc))
}

#[test]
fn old_scene_struct_and_static_v16_bytes_contain_no_animation() -> Result<()> {
    // Exact 0.22 SceneDocument serialization shape and field order.
    #[derive(Serialize)]
    struct StaticV16<'a> {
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
    let mut cut = Timeline::default();
    let (id, static_scene) = scene(&mut cut)?;
    cut.add_scene_clip(id, 50, 900, 2_400)?;
    let legacy = StaticV16 {
        id,
        name: &static_scene.name,
        revision: static_scene.revision,
        duration_ms: static_scene.duration_ms,
        camera: static_scene.camera,
        light: static_scene.light,
        background: static_scene.background,
        objects: &static_scene.objects,
    };
    let old_scene_bytes = serde_json::to_vec_pretty(&legacy)?;
    assert_eq!(serde_json::to_vec_pretty(&static_scene)?, old_scene_bytes);
    let parsed = serde_json::from_slice::<SceneDocument>(&old_scene_bytes)?;
    assert!(parsed.animation.is_empty());
    assert_eq!(parsed, static_scene);

    let path = dir.path().join("v16 unchanged.kadrs");
    cut.save(&path)?;
    let old_project_bytes = fs::read(&path)?;
    let doc: Value = serde_json::from_slice(&old_project_bytes)?;
    assert_eq!(doc["version"], 16);
    assert!(doc["timeline"]["scenes3d"]["1"].get("animation").is_none());
    let reopened = Timeline::load(&path)?;
    assert_eq!(reopened, cut);
    reopened.save(&path)?;
    assert_eq!(fs::read(&path)?, old_project_bytes);

    let mut edit = static_scene;
    edit.animation = motion(&edit);
    cut.update_scene_3d(id, edit)?;
    cut.save(&path)?;
    let animated: Value = serde_json::from_slice(&fs::read(&path)?)?;
    assert_eq!(animated["version"], 17);
    let mut edit = cut.scenes3d[&id].clone();
    edit.animation = SceneAnimation::default();
    cut.update_scene_3d(id, edit)?;
    cut.save(&path)?;
    let stripped: Value = serde_json::from_slice(&fs::read(&path)?)?;
    assert_eq!(stripped["version"], 16);
    assert!(stripped["timeline"]["scenes3d"]["1"]
        .get("animation")
        .is_none());
    assert_eq!(Timeline::load(&path)?, cut);
    Ok(())
}

#[test]
fn v17_shared_animation_preserves_all_s1_handles_and_cas_history() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut cut = Timeline::default();
    let (id, static_scene) = scene(&mut cut)?;
    let a = cut.add_scene_clip(id, 500, 450, 1250)?;
    let b = cut.add_scene_clip(id, 1300, 2700, 3900)?;
    let before = cut.clone();
    let mut edit = static_scene.clone();
    edit.animation = motion(&edit);
    cut.update_scene_3d(id, edit.clone())?;
    let accepted = cut.clone();

    assert_eq!(accepted.scenes3d[&id].revision, 2);
    assert_eq!(accepted.scenes3d[&id].animation, edit.animation);
    assert_eq!(accepted.scene_clips, before.scene_clips);
    assert_eq!(accepted.duration_ms(), before.duration_ms());
    assert_eq!(accepted.base, before.base);
    assert_eq!(accepted.audio, before.audio);
    for clip in &accepted.scene_clips {
        assert_eq!(accepted.scenes3d[&clip.scene_id].animation, edit.animation);
    }
    assert!(before.scenes3d[&id].animation.is_empty());
    cut.update_scene_3d(id, edit)?;
    assert_eq!(cut, accepted);
    assert!(cut.update_scene_3d(id, static_scene).is_err());
    assert_eq!(cut, accepted);

    cut.edit_scene_clip(a, 650, 300, 950)?;
    assert_eq!(cut.scene_clips[0].source_ms_at(650), Some(300));
    assert_eq!(cut.scene_clips[1].id, b);
    assert_eq!(cut.scenes3d, accepted.scenes3d);
    let path = dir.path().join("3D motion #1.kadrs");
    cut.save(&path)?;
    assert_eq!(Timeline::load(&path)?, cut);
    let bytes = fs::read(&path)?;
    let project: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(project["version"], 17);
    assert_eq!(
        project["timeline"]["scenes3d"]["1"]["animation"]["camera"][1]["ms"],
        4_000
    );
    assert_eq!(
        project["timeline"]["scenes3d"]["1"]["animation"]["objects"][0]["object_id"],
        2
    );
    Ok(())
}

#[test]
fn invalid_keys_references_or_duration_edits_are_transactional() -> Result<()> {
    let mut cut = Timeline::default();
    let (id, mut doc) = scene(&mut cut)?;
    doc.animation = motion(&doc);
    cut.update_scene_3d(id, doc)?;
    let accepted = cut.clone();

    let faults: [fn(&mut SceneDocument); 10] = [
        |d| d.animation.camera[1].ms = d.duration_ms + 1,
        |d| d.animation.camera[1].ms = d.animation.camera[0].ms,
        |d| d.animation.camera.swap(0, 1),
        |d| d.animation.camera[0].value.fov_y_degrees = f32::NAN,
        |d| d.animation.objects[0].object_id = 99,
        |d| d.animation.objects[0].keys.clear(),
        |d| d.animation.objects.push(d.animation.objects[0].clone()),
        |d| d.animation.objects[0].keys[1].value.scale[1] = -1.0,
        |d| {
            d.objects.remove(1);
        },
        |d| d.duration_ms -= 1, // no instances at all; still can't discard last camera key
    ];
    for fault in faults {
        let mut bad = accepted.scenes3d[&id].clone();
        fault(&mut bad);
        assert!(bad.validate().is_err());
        assert!(cut.update_scene_3d(id, bad).is_err());
        assert_eq!(cut, accepted);
    }
    let mut valid = accepted.scenes3d[&id].clone();
    valid.animation.objects.clear();
    valid.objects.remove(1);
    cut.update_scene_3d(id, valid)?;
    assert_eq!(cut.scenes3d[&id].revision, 3);
    assert_eq!(cut.scenes3d[&id].animation.camera.len(), 2);
    Ok(())
}

#[test]
fn old_schema_cannot_hide_actual_animation_even_on_an_unplaced_asset() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("draft.kadrs");
    let mut cut = Timeline::default();
    let (id, mut doc) = scene(&mut cut)?;
    doc.animation = motion(&doc);
    cut.update_scene_3d(id, doc)?;
    assert_eq!(cut.duration_ms(), 0);
    cut.save(&path)?;
    let good = fs::read_to_string(&path)?;
    let document: Value = serde_json::from_str(&good)?;
    for v in [2, 10, 14, 15, 16] {
        let mut forged = document.clone();
        forged["version"] = json!(v);
        fs::write(&path, serde_json::to_vec(&forged)?)?;
        let error = format!("{:#}", Timeline::load(&path).unwrap_err());
        assert!(
            error.contains("3D scene animation is not supported"),
            "{error}"
        );
    }
    let mut empty = document.clone();
    empty["timeline"]["scenes3d"]["1"]
        .as_object_mut()
        .unwrap()
        .remove("animation");
    fs::write(&path, serde_json::to_vec(&empty)?)?;
    assert!(
        format!("{:#}", Timeline::load(&path).unwrap_err()).contains("requires 3D scene animation")
    );
    let duplicate = good.replacen(
        r#""animation": {"#,
        r#""animation": {"camera":[],"objects":[]}, "animation": {"#,
        1,
    );
    assert_ne!(duplicate, good);
    fs::write(&path, duplicate)?;
    assert!(format!("{:#}", Timeline::load(&path).unwrap_err()).contains("duplicate field"));
    fs::write(&path, good)?;
    assert_eq!(Timeline::load(&path)?, cut);
    Ok(())
}

#[test]
fn branches_and_recovery_keep_typed_keys_and_reject_mistagged_snapshots() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("Master.kadrs");
    let mut cut = Timeline::default();
    let (id, mut doc) = scene(&mut cut)?;
    cut.add_scene_clip(id, 0, 500, 2200)?;
    cut.save(&path)?;
    let static_bytes = fs::read(&path)?;
    doc.animation = motion(&doc);
    cut.update_scene_3d(id, doc)?;

    let branches = BranchStore::for_project(&path)?;
    let branch = branches.snapshot("Живая камера", &cut)?;
    let (_, loaded) = branches.load(branch.id)?;
    assert_eq!(loaded, cut);
    let recovery = RecoveryStore::for_project(&path)?;
    recovery.snapshot(&cut)?;
    assert_eq!(recovery.load()?.unwrap(), cut);
    assert_eq!(fs::read(&path)?, static_bytes);

    let branch_path = branches
        .directory()
        .join(format!("revision-{:04}.kbranch", branch.id.get()));
    let recovery_path = dir.path().join("Master.kadrs.autosave").join("latest.json");
    for candidate in [&branch_path, &recovery_path] {
        let mut forged: Value = serde_json::from_slice(&fs::read(candidate)?)?;
        assert_eq!(forged["timeline_version"], 17);
        forged["timeline_version"] = json!(16);
        fs::write(candidate, serde_json::to_vec(&forged)?)?;
    }
    assert!(format!("{:#}", branches.load(branch.id).unwrap_err())
        .contains("3D scene animation is not supported"));
    assert!(format!("{:#}", recovery.load().unwrap_err())
        .contains("3D scene animation is not supported"));
    assert_eq!(fs::read(&path)?, static_bytes);
    Ok(())
}
