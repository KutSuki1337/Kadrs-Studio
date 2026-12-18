use anyhow::Result;
use kadrs::{
    branches::BranchStore,
    catalog_portable::{verify_portable_copy, write_portable_copy},
    recovery::RecoveryStore,
    scene3d::{SceneId, ScenePrimitive},
    scene_mesh::{MeshTriangle, SceneMesh},
    scene_rig::{
        RigChannel, RigInfluence, RigInterpolation, RigJoint, RigKey, RigLocal, RigNode,
        RigProperty, SceneRig, MAX_PROJECT_RIGS,
    },
    timeline::Timeline,
};
use serde_json::{json, Value};
use std::fs;
use std::sync::atomic::AtomicBool;

const ID: [f32; 16] = [
    1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.,
];

fn triangle() -> SceneMesh {
    SceneMesh {
        positions: vec![[-0.4, -0.5, 0.0], [0.5, -0.4, 0.0], [0.0, 0.6, 0.0]],
        triangles: vec![MeshTriangle {
            indices: [0, 1, 2],
            color: [225, 75, 35],
            double_sided: false,
        }],
    }
}

fn one_joint() -> SceneRig {
    SceneRig {
        nodes: vec![RigNode {
            parent: None,
            bind: RigLocal::Trs {
                translation: [0.0; 3],
                rotation_xyzw: [0., 0., 0., 1.],
                scale: [1.0; 3],
            },
        }],
        joints: vec![RigJoint {
            node: 0,
            inverse_bind: ID,
        }],
        influences: (0..3)
            .map(|_| RigInfluence {
                joints: [0; 4],
                weights: [1., 0., 0., 0.],
            })
            .collect(),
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
                    time_us: 1_000_000,
                    value: [0.75, 0.0, 0.0, 0.0],
                },
            ],
        }],
        motion_amount: 1.0,
    }
}

#[test]
fn v21_revision_and_sidecars_roundtrip_and_v20_remains_static() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("Проект с пробелами.kadrs");
    let mut cut = Timeline::default();
    let scene = cut.new_scene_3d("Same SceneId".into())?;
    let mut static_only = cut.scenes3d[&scene].clone();
    static_only.insert_mesh(triangle(), "Static control")?;
    cut.update_scene_3d(scene, static_only)?;
    cut.save(&path)?;
    let v20: Value = serde_json::from_slice(&fs::read(&path)?)?;
    assert_eq!(v20["version"], 20);
    assert!(!v20.to_string().contains("mesh_rigs"));
    assert_eq!(cut, Timeline::load(&path)?);
    let branch = BranchStore::for_project(&path)?;
    let old = branch.snapshot("Before rig", &cut)?;
    let mut draft = cut.scenes3d[&scene].clone();
    let (mesh_id, object_id) = draft.insert_skin(triangle(), one_joint(), "Articulated control")?;
    cut.update_scene_3d(scene, draft)?;
    let a = cut.add_scene_clip(scene, 250, 50, 550)?;
    let b = cut.add_scene_clip(scene, 1_100, 450, 1_300)?;
    assert_ne!(a, b);
    let before_motion = cut.clone();
    let before = branch.snapshot("Before motion change", &cut)?;
    let revision = cut.scenes3d[&scene].revision;
    let mut next = cut.scenes3d[&scene].clone();
    next.set_rig_motion_amount(mesh_id, 0.0)?;
    cut.update_scene_3d(scene, next)?;
    assert_eq!(cut.scenes3d[&scene].revision, revision + 1);
    assert_eq!(cut.scene_clips, before_motion.scene_clips);
    assert!(cut.scenes3d[&scene]
        .objects
        .iter()
        .any(|o| o.id == object_id && o.primitive == ScenePrimitive::Mesh(mesh_id)));
    assert_eq!(cut.scenes3d[&scene].mesh_rigs[&mesh_id].motion_amount, 0.0);
    assert!(cut.has_imported_scene_skins());
    cut.save(&path)?;
    let v21bytes = fs::read(&path)?;
    let v21: Value = serde_json::from_slice(&v21bytes)?;
    assert_eq!(v21["version"], 21);
    assert!(!String::from_utf8_lossy(&v21bytes).contains(".glb"));
    assert_eq!(cut, Timeline::load(&path)?);
    assert_eq!(branch.load(before.id)?.1, before_motion);
    assert_eq!(branch.restore(before.id, &cut)?.timeline, before_motion);
    assert!(!branch.load(old.id)?.1.has_imported_scene_skins());
    let recovery = RecoveryStore::for_project(&path)?;
    recovery.snapshot(&cut)?;
    assert_eq!(recovery.load()?.unwrap(), cut);
    let root = dir.path().join("Переносимая папка");
    let cancel = AtomicBool::new(false);
    let portable = write_portable_copy(&cut, &root, &cancel)?;
    assert_eq!(portable.assets, 0);
    assert_eq!(verify_portable_copy(&root, &cancel)?.assets, 0);
    assert_eq!(Timeline::load(&portable.project_file)?, cut);
    for (mut envelope, version, required) in [
        (v21, 20, "skinning resources, which require version 21"),
        (v20, 21, "requires an imported skinning resource"),
    ] {
        envelope["version"] = json!(version);
        let invalid = serde_json::to_vec(&envelope)?;
        fs::write(&path, &invalid)?;
        assert!(format!("{:#}", Timeline::load(&path).unwrap_err()).contains(required));
        assert_eq!(fs::read(&path)?, invalid);
    }
    Ok(())
}

#[test]
fn project_rig_cap_is_atomic_and_distinct_from_static_mesh_cap() -> Result<()> {
    let mut cut = Timeline::default();
    for index in 0..MAX_PROJECT_RIGS {
        let id = cut.new_scene_3d(format!("Bounded rig {index}"))?;
        let mut draft = cut.scenes3d[&id].clone();
        draft.insert_skin(triangle(), one_joint(), "Validate cumulative cap")?;
        cut.update_scene_3d(id, draft)?;
    }
    let id = cut.new_scene_3d("Extra rig outside total limit".into())?;
    assert_eq!(id, SceneId((MAX_PROJECT_RIGS + 1) as u64));
    let before = cut.clone();
    let mut candidate = cut.scenes3d[&id].clone();
    candidate.insert_skin(triangle(), one_joint(), "Uncommitted last rig")?;
    assert!(
        format!("{:#}", cut.update_scene_3d(id, candidate).unwrap_err())
            .contains("Лимит скелетных ресурсов проекта")
    );
    assert_eq!(cut, before);
    Ok(())
}
