use anyhow::Result;
use kadrs::{
    branches::BranchStore,
    catalog_portable::{verify_portable_copy, write_portable_copy},
    recovery::RecoveryStore,
    scene3d::{SceneCamera, SceneId, SceneLight, SceneObject},
    scene3d_motion::SceneAnimation,
    scene_material::{
        SceneBaseColor, SceneMaterial, MAX_MATERIAL_DIM, MAX_MATERIAL_RGB_BYTES,
        MAX_PROJECT_MATERIALS, MAX_PROJECT_MATERIAL_RGB_BYTES, MAX_SCENE_MATERIALS,
    },
    scene_mesh::{MeshTriangle, SceneMesh, SceneMeshId, MAX_MESH_TRIANGLES},
    scene_rig::{RigInfluence, RigJoint, RigLocal, RigNode, SceneRig},
    scene_rig_offsets::{RigOffsetKey, RigOffsetTracks},
    scene_rig_rotations::{RigRotationKey, RigRotationTracks},
    timeline::{AudioClip, Timeline, Title, MAX_TITLE_CHARS},
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::Path,
    sync::{atomic::AtomicBool, Arc},
};

const CORNERS: [[f32; 2]; 3] = [[0.0, 0.125], [1.0, 0.25], [0.35, 1.0]];
const IMAGE: [u8; 12] = [
    0x00, 0x23, 0xff, 0x17, 0x00, 0xa2, 0xbb, 0xc3, 0xde, 0x13, 0xa0, 0x42,
];

fn json_file(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn mesh() -> SceneMesh {
    SceneMesh {
        positions: vec![[-0.65, -0.5, 0.0], [0.72, -0.39, 0.2], [0.1, 0.56, 0.0]],
        triangles: vec![MeshTriangle {
            indices: [0, 1, 2],
            color: [255; 3],
            double_sided: true,
        }],
    }
}

fn material(dim: u16) -> SceneMaterial {
    SceneMaterial {
        base_color: Arc::new(SceneBaseColor {
            width: dim,
            height: dim,
            rgb: if dim == 2 {
                IMAGE.to_vec()
            } else {
                vec![0x51; usize::from(dim) * usize::from(dim) * 3]
            },
            triangle_uv: vec![CORNERS],
        }),
        gain_percent: 100,
    }
}

fn rig() -> SceneRig {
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
            inverse_bind: [
                1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.,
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
    }
}

fn insert_texture(cut: &mut Timeline) -> Result<(SceneId, SceneMeshId)> {
    let scene = cut.new_scene_3d("Один живой материал".into())?;
    let mut draft = cut.scenes3d[&scene].clone();
    let (id, _) =
        draft.insert_mesh_with_material(mesh(), None, Some(material(2)), "Цветная грань")?;
    cut.update_scene_3d(scene, draft)?;
    Ok((scene, id))
}

#[test]
fn strict_hex_uv_dimensions_and_field_structure_are_bounded() -> Result<()> {
    let original = material(2);
    let valid = serde_json::to_value(&original)?;
    assert_eq!(valid["base_color"]["rgb"], "0023ff1700a2bbc3de13a042");
    assert_eq!(
        serde_json::from_value::<SceneMaterial>(valid.clone())?,
        original
    );
    original.validate_for(&mesh())?;
    for (field, invalid) in [
        ("width", json!(0)),
        ("width", json!(257)),
        ("height", json!(257)),
        ("rgb", json!("0023FF1700a2bbc3de13a042")),
        ("rgb", json!("0023ff1700a2bbc3de13a04 ")),
        ("rgb", json!("0023ff1700a2bbc3de13a04")),
        ("rgb", json!([0, 35, 255])),
        ("rgb", json!("AB")),
        ("rgb", json!("00")),
        ("rgb", json!("ab".repeat(MAX_MATERIAL_RGB_BYTES + 1))),
        (
            "triangle_uv",
            json!([[[0.0, 0.0], [-0.1, 1.0], [0.0, 0.0]]]),
        ),
        ("triangle_uv", json!([[[0.0, 0.0], [1.0, 1.1], [0.0, 0.0]]])),
        (
            "triangle_uv",
            json!([[[0.0, -1.0e-50], [1.0, 1.0], [0.0, 0.0]]]),
        ),
        (
            "triangle_uv",
            json!([[[0.0, 0.0], [1.0, 1.00000001], [0.0, 0.0]]]),
        ),
        ("triangle_uv", json!([[[0.0, 0.0], [1.0, 1.0]]])),
        ("triangle_uv", json!(vec![CORNERS; MAX_MESH_TRIANGLES + 1])),
        ("uri", json!("external.png")),
    ] {
        let mut bad = valid.clone();
        bad["base_color"][field] = invalid;
        assert!(
            serde_json::from_value::<SceneMaterial>(bad).is_err(),
            "{field}"
        );
    }
    let mut bad = valid.clone();
    bad["gain_percent"] = json!(201);
    assert!(serde_json::from_value::<SceneMaterial>(bad).is_err());
    let mut invalid_count = original.clone();
    Arc::make_mut(&mut invalid_count.base_color)
        .triangle_uv
        .push(CORNERS);
    assert!(invalid_count.validate_for(&mesh()).is_err());
    let mut invalid_float = original.clone();
    Arc::make_mut(&mut invalid_float.base_color).triangle_uv[0][0][0] = f32::NAN;
    assert!(invalid_float.validate_for(&mesh()).is_err());
    assert!(serde_json::to_value(&invalid_float).is_err());
    Ok(())
}

#[test]
fn atomic_insert_and_gain_share_pixels_and_do_not_change_clips_or_old_drafts() -> Result<()> {
    let mut cut = Timeline::default();
    let (scene, id) = insert_texture(&mut cut)?;
    cut.add_scene_clip(scene, 250, 83, 991)?;
    cut.add_scene_clip(scene, 2_200, 791, 1_850)?;
    let v24 = cut.clone();
    assert!(cut.has_scene_materials());
    let old = &v24.scenes3d[&scene];
    let mut draft = old.clone();
    let previous = &old.mesh_materials[&id];
    assert!(!draft.set_mesh_material_gain(id, 100)?);
    assert!(Arc::ptr_eq(previous, &draft.mesh_materials[&id]));
    assert!(draft.set_mesh_material_gain(id, 201).is_err());
    assert!(draft.set_mesh_material_gain(SceneMeshId(900), 75).is_err());
    let mut wrong_uv = material(2);
    Arc::make_mut(&mut wrong_uv.base_color)
        .triangle_uv
        .push(CORNERS);
    assert!(draft
        .insert_mesh_with_material(mesh(), None, Some(wrong_uv), "Invalid")
        .is_err());
    assert!(draft
        .insert_mesh_with_material(mesh(), Some(rig()), Some(material(2)), "")
        .is_err());
    assert_eq!(draft, *old);

    assert!(draft.set_mesh_material_gain(id, 0)?);
    assert!(draft.set_mesh_material_gain(id, 200)?);
    assert!(!Arc::ptr_eq(previous, &draft.mesh_materials[&id]));
    assert!(Arc::ptr_eq(
        &previous.base_color,
        &draft.mesh_materials[&id].base_color
    ));
    assert_eq!(previous.gain_percent, 100);
    cut.update_scene_3d(scene, draft)?;
    assert_eq!(cut.scenes3d[&scene].revision, old.revision + 1);
    assert_eq!(cut.scene_clips, v24.scene_clips);
    assert_eq!(cut.duration_ms(), v24.duration_ms());
    assert_eq!(cut.scenes3d[&scene].mesh_materials[&id].gain_percent, 200);
    assert_eq!(v24.scenes3d[&scene].mesh_materials[&id].gain_percent, 100);
    let before_invalid = cut.clone();
    let mut orphan = cut.scenes3d[&scene].clone();
    orphan
        .mesh_materials
        .insert(SceneMeshId(900), Arc::new(material(2)));
    assert!(cut.update_scene_3d(scene, orphan).is_err());
    assert_eq!(cut, before_invalid);
    Ok(())
}

#[test]
fn exact_v23_shape_and_v24_required_material_with_older_layers() -> Result<()> {
    #[derive(Serialize)]
    struct V23<'a> {
        id: SceneId,
        name: &'a str,
        revision: u64,
        duration_ms: u64,
        camera: SceneCamera,
        light: SceneLight,
        background: [u8; 3],
        objects: &'a [SceneObject],
        mesh_assets: &'a BTreeMap<SceneMeshId, Arc<SceneMesh>>,
        mesh_rigs: &'a BTreeMap<SceneMeshId, Arc<SceneRig>>,
        mesh_rig_offsets: &'a BTreeMap<SceneMeshId, Arc<RigOffsetTracks>>,
        mesh_rig_rotations: &'a BTreeMap<SceneMeshId, Arc<RigRotationTracks>>,
        animation: &'a SceneAnimation,
    }
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v23 to v24.kadrs");
    let mut cut = Timeline::default();
    let scene = cut.new_scene_3d("Риг и слои".into())?;
    let mut draft = cut.scenes3d[&scene].clone();
    let (id, _) = draft.insert_skin(mesh(), rig(), "Existing rig")?;
    draft.set_rig_joint_offset_key(
        id,
        0,
        RigOffsetKey {
            time_us: 98_009,
            delta: [0.3, 0., 0.],
        },
    )?;
    draft.set_rig_joint_rotation_key(
        id,
        0,
        RigRotationKey::from_axis_angle(675_013, [0.0, 0.0, 1.0], 64.0)?,
    )?;
    draft
        .animation
        .camera
        .push(kadrs::scene3d_motion::SceneCameraKey {
            ms: 310,
            value: draft.camera,
        });
    cut.update_scene_3d(scene, draft)?;
    let old = &cut.scenes3d[&scene];
    let legacy = V23 {
        id: old.id,
        name: &old.name,
        revision: old.revision,
        duration_ms: old.duration_ms,
        camera: old.camera,
        light: old.light,
        background: old.background,
        objects: &old.objects,
        mesh_assets: &old.mesh_assets,
        mesh_rigs: &old.mesh_rigs,
        mesh_rig_offsets: &old.mesh_rig_offsets,
        mesh_rig_rotations: &old.mesh_rig_rotations,
        animation: &old.animation,
    };
    assert_eq!(
        serde_json::to_vec_pretty(old)?,
        serde_json::to_vec_pretty(&legacy)?
    );
    cut.save(&path)?;
    assert_eq!(json_file(&path)?["version"], 23);
    let old_bytes = fs::read(&path)?;
    Timeline::load(&path)?.save(&path)?;
    assert_eq!(fs::read(&path)?, old_bytes);
    let legacy = cut.clone();

    let mut draft = cut.scenes3d[&scene].clone();
    let (textured_rig, _) =
        draft.insert_mesh_with_material(mesh(), Some(rig()), Some(material(2)), "Textured rig")?;
    assert!(draft.mesh_rigs.contains_key(&textured_rig));
    cut.update_scene_3d(scene, draft)?;
    assert!(cut.has_manual_scene_rig_rotations() && cut.has_manual_scene_rig_offsets());
    assert_eq!(cut.duration_ms(), 0); // unplaced content still needs v24
    cut.save(&path)?;
    let wire = json_file(&path)?;
    assert_eq!(wire["version"], 24);
    assert_eq!(Timeline::load(&path)?, cut);
    assert!(wire["timeline"]["scenes3d"]["1"]["mesh_materials"].is_object());
    for v in [10, 14, 20, 21, 22, 23] {
        let mut mismatch = wire.clone();
        mismatch["version"] = json!(v);
        let bytes = serde_json::to_vec(&mismatch)?;
        fs::write(&path, &bytes)?;
        let err = format!("{:#}", Timeline::load(&path).unwrap_err());
        assert!(
            err.contains(&format!(
                "Embedded mesh materials require timeline version 24; found {v}"
            )),
            "{err}"
        );
        assert_eq!(fs::read(&path)?, bytes);
    }
    let mut claimed = json!({"version":24,"timeline":legacy});
    for explicit in [false, true] {
        if explicit {
            claimed["timeline"]["scenes3d"]["1"]["mesh_materials"] = json!({});
        }
        let bytes = serde_json::to_vec(&claimed)?;
        fs::write(&path, &bytes)?;
        assert!(format!("{:#}", Timeline::load(&path).unwrap_err())
            .contains("Timeline version 24 requires an embedded mesh material"));
        assert_eq!(fs::read(&path)?, bytes);
    }
    legacy.save(&path)?;
    assert_eq!(fs::read(&path)?, old_bytes);
    Ok(())
}

#[test]
fn scene_and_project_budget_reject_fifth_texture_in_writer_loader_and_edit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("material cap.kadrs");
    let mut t = Timeline::default();
    let full = material(MAX_MATERIAL_DIM);
    assert_eq!(full.base_color.rgb.len(), MAX_MATERIAL_RGB_BYTES);
    for _ in 0..(MAX_PROJECT_MATERIALS / MAX_SCENE_MATERIALS) {
        let id = t.new_scene_3d("Полный материал".into())?;
        let mut d = t.scenes3d[&id].clone();
        for _ in 0..MAX_SCENE_MATERIALS {
            d.insert_mesh_with_material(mesh(), None, Some(full.clone()), "Texture at byte cap")?;
        }
        let old = d.clone();
        assert!(d
            .insert_mesh_with_material(mesh(), None, Some(material(2)), "Too many")
            .is_err());
        assert_eq!(old, d);
        t.update_scene_3d(id, d)?;
    }
    let extra = t.new_scene_3d("Лимит проекта".into())?;
    let bytes: usize = t
        .scenes3d
        .values()
        .flat_map(|d| d.mesh_materials.values())
        .map(|m| m.base_color.rgb.len())
        .sum();
    assert_eq!(bytes, MAX_PROJECT_MATERIAL_RGB_BYTES);
    let mut bad = t.scenes3d[&extra].clone();
    bad.insert_mesh_with_material(mesh(), None, Some(material(2)), "Fifth")?;
    t.save(&path)?;
    let before = fs::read(&path)?;
    let valid = t.clone();
    assert!(
        format!("{:#}", t.update_scene_3d(extra, bad.clone()).unwrap_err())
            .contains("Project exceeds the mesh material budget")
    );
    assert_eq!(t, valid);
    assert_eq!(Timeline::load(&path)?, t);

    let mut invalid_state = t.clone();
    invalid_state.scenes3d.insert(extra, bad.clone());
    assert!(serde_json::to_vec(&invalid_state).is_err());
    assert!(invalid_state.save(&path).is_err());
    assert!(BranchStore::for_project(&path)?
        .snapshot("Fifth", &invalid_state)
        .is_err());
    assert!(RecoveryStore::for_project(&path)?
        .snapshot(&invalid_state)
        .is_err());
    assert_eq!(fs::read(&path)?, before);

    let mut invalid = json_file(&path)?;
    invalid["timeline"]["scenes3d"][extra.0.to_string()] = serde_json::to_value(&bad)?;
    let bytes = serde_json::to_vec(&invalid)?;
    fs::write(&path, &bytes)?;
    assert!(format!("{:#}", Timeline::load(&path).unwrap_err())
        .contains("Project exceeds the mesh material budget"));
    assert_eq!(fs::read(&path)?, bytes);
    Ok(())
}

#[test]
fn malformed_material_map_and_ordinary_v24_json_size_fail_closed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("bounded.kadrs");
    let mut t = Timeline::default();
    let (scene, _) = insert_texture(&mut t)?;
    t.save(&path)?;
    let good = fs::read(&path)?;
    let envelope = json_file(&path)?;
    let simple = serde_json::to_string(&envelope)?;
    let material =
        serde_json::to_string(&envelope["timeline"]["scenes3d"]["1"]["mesh_materials"]["1"])?;
    let field = format!("\"mesh_materials\":{{\"1\":{material}}}");
    assert!(simple.contains(&field));
    for malformed in [
        format!("\"mesh_materials\":{{\"1\":{material},\"1\":{material}}}"),
        format!("\"mesh_materials\":{{\"99\":{material}}}"),
        format!("\"mesh_materials\":{{\"0\":{material}}}"),
        format!("\"mesh_materials\":{{\"1\":{material},\"2\":{material},\"3\":{material}}}"),
    ] {
        let bytes = simple.replacen(&field, &malformed, 1);
        fs::write(&path, bytes.as_bytes())?;
        assert!(Timeline::load(&path).is_err());
        assert_eq!(fs::read(&path)?, bytes.as_bytes());
    }

    // Large valid v24 JSON, not a syntax error: only add legal whitespace.
    fs::write(&path, &good)?;
    {
        let mut file = fs::OpenOptions::new().append(true).open(&path)?;
        for _ in 0..256 {
            file.write_all(&[b' '; 64 * 1024])?;
        }
    }
    assert!(format!("{:#}", Timeline::load(&path).unwrap_err()).contains("16 MiB"));
    fs::write(&path, &good)?;

    // The writer must refuse an otherwise valid authoring state without
    // publishing a truncated project or changing its original snapshot.
    let long = "🌊".repeat(MAX_TITLE_CHARS);
    t.titles.extend((1..=1_050).map(|id| Title {
        id,
        text: long.clone(),
        start_ms: 0,
        end_ms: 40,
        x: 0.1,
        y: 0.1,
        size: 0.12,
        color: [255; 3],
    }));
    assert!(t.validate().is_ok());
    assert!(format!("{:#}", t.save(&path).unwrap_err()).contains("16 MiB"));
    assert_eq!(fs::read(&path)?, good);
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    assert!(Timeline::load(&path)?.scenes3d[&scene]
        .mesh_materials
        .contains_key(&SceneMeshId(1)));
    Ok(())
}

#[test]
fn v24_branch_recovery_and_portable_preserve_two_s1_instances_and_one_wav() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("Материал.kadrs");
    let wav = dir.path().join("original.wav");
    write_wav(&wav)?;
    let wav_bytes = fs::read(&wav)?;
    let mut t = Timeline::default();
    let (scene, id) = insert_texture(&mut t)?;
    t.add_scene_clip(scene, 60, 83, 991)?;
    t.add_scene_clip(scene, 1_800, 791, 1_850)?;
    for start_ms in [0, 1_250] {
        t.audio.push(AudioClip {
            id: t.fresh_id()?,
            path: wav.clone(),
            source_duration_ms: 500,
            in_ms: 0,
            out_ms: 500,
            start_ms,
            gain: 1.0,
            track: 0,
        });
    }
    let before = t.clone();
    before.save(&path)?;
    let saved = fs::read(&path)?;
    let branch = BranchStore::for_project(&path)?;
    let old = branch.snapshot("До усиления", &before)?;
    let mut d = t.scenes3d[&scene].clone();
    assert!(d.set_mesh_material_gain(id, 140)?);
    t.update_scene_3d(scene, d)?;
    let current = branch.snapshot("После усиления", &t)?;
    assert_eq!(branch.load(current.id)?.1, t);
    assert_eq!(branch.restore(old.id, &t)?.timeline, before);
    let recovery = RecoveryStore::for_project(&path)?;
    recovery.snapshot(&t)?;
    assert_eq!(recovery.load()?.unwrap(), t);

    let cancel = AtomicBool::new(false);
    let root = dir.path().join("Переносимо");
    let portable = write_portable_copy(&t, &root, &cancel)?;
    assert_eq!(portable.assets, 1);
    assert_eq!(verify_portable_copy(&root, &cancel)?.assets, 1);
    let data = fs::read(&portable.project_file)?;
    assert!(!String::from_utf8_lossy(&data).contains(".png"));
    assert!(!String::from_utf8_lossy(&data).contains(".glb"));
    let relocated = Timeline::load(&portable.project_file)?;
    assert_eq!(json_file(&portable.project_file)?["version"], 24);
    assert_eq!(relocated.scenes3d, t.scenes3d);
    assert_eq!(relocated.scene_clips, before.scene_clips);
    assert_eq!(relocated.audio[0].path, relocated.audio[1].path);
    assert_ne!(relocated.audio[0].path, wav);
    assert_eq!(fs::read(&relocated.audio[0].path)?, wav_bytes);
    assert_eq!(fs::read(&wav)?, wav_bytes);
    assert_eq!(fs::read(&path)?, saved);

    let branch_file = branch
        .directory()
        .join(format!("revision-{:04}.kbranch", current.id.get()));
    let checkpoint = dir.path().join("Материал.kadrs.autosave/latest.json");
    for file in [&branch_file, &checkpoint] {
        let bytes = fs::read(file)?;
        let mut wrong = json_file(file)?;
        assert_eq!(wrong["timeline_version"], 24);
        wrong["timeline_version"] = json!(23);
        fs::write(file, serde_json::to_vec(&wrong)?)?;
        let error = if file == &branch_file {
            branch.load(current.id).unwrap_err()
        } else {
            recovery.load().unwrap_err()
        };
        assert!(
            format!("{error:#}").contains("Embedded mesh materials require timeline version 24")
        );
        fs::write(file, bytes)?;
    }
    Ok(())
}

fn write_wav(path: &Path) -> Result<()> {
    let pcm_bytes = 24_000u32 * 2;
    let mut bytes = b"RIFF".to_vec();
    bytes.extend((36 + pcm_bytes).to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(16u32.to_le_bytes());
    bytes.extend(1u16.to_le_bytes());
    bytes.extend(1u16.to_le_bytes());
    bytes.extend(48_000u32.to_le_bytes());
    bytes.extend(96_000u32.to_le_bytes());
    bytes.extend(2u16.to_le_bytes());
    bytes.extend(16u16.to_le_bytes());
    bytes.extend(b"data");
    bytes.extend(pcm_bytes.to_le_bytes());
    bytes.resize(44 + pcm_bytes as usize, 0);
    fs::write(path, bytes)?;
    Ok(())
}
