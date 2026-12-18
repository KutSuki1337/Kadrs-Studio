use anyhow::Result;
use kadrs::{
    branches::BranchStore,
    branches_compare::{MergeKey, MergePlan, MergeStatus},
    catalog_portable::{verify_portable_copy, write_portable_copy},
    impact::{ImpactPulse, MAX_IMPACT_PULSES},
    impact_v2::{ImpactChroma, ImpactChromaDirection},
    recovery::RecoveryStore,
    rhythm::BeatMarker,
    scene_material::{SceneBaseColor, SceneMaterial},
    scene_mesh::{MeshTriangle, SceneMesh},
    scene_rig::{RigInfluence, RigJoint, RigLocal, RigNode, SceneRig},
    scene_rig_rotations::RigRotationKey,
    timeline::{AudioClip, Timeline, Title},
};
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

fn timeline() -> Timeline {
    let mut t = Timeline::default();
    t.titles.push(Title {
        id: 1,
        text: "Проект с точным authored clock".into(),
        start_ms: 0,
        end_ms: 1000,
        x: 0.12,
        y: 0.15,
        size: 0.09,
        color: [230, 220, 200],
    });
    t
}

fn pulse(id: u64, peak_sample: u64) -> ImpactPulse {
    ImpactPulse {
        id,
        peak_sample,
        attack_samples: 441,
        hold_samples: 577,
        decay_samples: 3103,
        intensity: 0.72,
        flash: 0.0,
        duck: 0.0,
    }
}

fn fx() -> ImpactChroma {
    ImpactChroma {
        amount: 4,
        direction: ImpactChromaDirection::Left,
        offset_samples: -1337,
    }
}

fn json_file(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn mesh() -> SceneMesh {
    SceneMesh {
        positions: vec![[-0.55, -0.4, 0.0], [0.61, -0.33, 0.2], [0.1, 0.56, 0.0]],
        triangles: vec![MeshTriangle {
            indices: [0, 1, 2],
            color: [255; 3],
            double_sided: true,
        }],
    }
}

fn add_rotation(t: &mut Timeline) -> Result<()> {
    let scene = t.new_scene_3d("Риг прежней версии".into())?;
    let mut draft = t.scenes3d[&scene].clone();
    let rig = SceneRig {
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
    let (m, _) = draft.insert_skin(mesh(), rig, "Mesh")?;
    draft.set_rig_joint_rotation_key(
        m,
        0,
        RigRotationKey::from_axis_angle(500_017, [0.2, 0.3, 0.5], 75.0)?,
    )?;
    t.update_scene_3d(scene, draft)
}

fn add_material(t: &mut Timeline) -> Result<()> {
    let scene = t.new_scene_3d("Материал прежней версии".into())?;
    let mut draft = t.scenes3d[&scene].clone();
    let material = SceneMaterial {
        base_color: Arc::new(SceneBaseColor {
            width: 1,
            height: 1,
            rgb: vec![0x54, 0xbb, 0xf0],
            triangle_uv: vec![[[0.15, 0.2], [0.95, 0.2], [0.25, 0.99]]],
        }),
        gain_percent: 112,
    };
    draft.insert_mesh_with_material(mesh(), None, Some(material), "Embedded")?;
    t.update_scene_3d(scene, draft)
}

#[test]
fn legacy_v11_v23_v24_bytes_return_after_removing_chroma_only() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("История форматов Impact.kadrs");
    let mut old_v11 = timeline();
    let mut v1 = pulse(7, 25_013);
    v1.flash = 0.51;
    v1.duck = 0.24;
    old_v11.set_impact_pulses(vec![v1])?;
    let mut old_v23 = old_v11.clone();
    add_rotation(&mut old_v23)?;
    let mut old_v24 = old_v23.clone();
    add_material(&mut old_v24)?;
    for (mut t, version) in [(old_v11, 11), (old_v23, 23), (old_v24, 24)] {
        let before = t.clone();
        t.save(&path)?;
        let legacy = fs::read(&path)?;
        let old_wire = json_file(&path)?;
        assert_eq!(old_wire["version"], version);
        assert!(old_wire["timeline"].get("impact_chroma").is_none());
        t.set_impact_state(vec![v1], BTreeMap::from([(v1.id, fx())]))?;
        t.save(&path)?;
        let new_wire = json_file(&path)?;
        assert_eq!(new_wire["version"], 25);
        assert_eq!(
            new_wire["timeline"]["impact_pulses"],
            old_wire["timeline"]["impact_pulses"]
        );
        assert_eq!(
            new_wire["timeline"]["scenes3d"],
            old_wire["timeline"]["scenes3d"]
        );
        assert_eq!(
            new_wire["timeline"]["impact_chroma"]["7"],
            json!({"amount":4,"direction":"left","offset_samples":-1337})
        );
        assert_eq!(Timeline::load(&path)?, t);
        t.set_impact_state(vec![v1], BTreeMap::new())?;
        assert_eq!(t, before);
        t.save(&path)?;
        assert_eq!(fs::read(&path)?, legacy);
    }
    Ok(())
}

#[test]
fn edits_keep_surviving_ids_and_refuse_orphans_duplicate_pulses_or_bad_shape_atomically(
) -> Result<()> {
    let mut t = timeline();
    t.set_beat_markers(vec![BeatMarker {
        id: 31,
        sample: 14_671,
    }])?;
    let old_guides = t.beat_markers.clone();
    let a = pulse(5, 22_039);
    let b = pulse(9, 48_000); // at exclusive canvas end; stored but dormant
    let edge = ImpactChroma {
        amount: 12,
        direction: ImpactChromaDirection::Right,
        offset_samples: 9600,
    };
    t.set_impact_state(vec![b, a], BTreeMap::from([(5, fx()), (9, edge)]))?;
    assert_eq!(t.impact_pulses, [a, b]);
    assert_eq!(t.impact_canvas_end_sample(), 48_000);
    assert_eq!(t.duration_ms(), 1000);
    assert_eq!(t.beat_markers, old_guides);
    let prior = t.clone();
    for (pulses, fx_map) in [
        (vec![a, b], BTreeMap::from([(0, fx())])),
        (vec![a, b], BTreeMap::from([(11, fx())])),
        (
            vec![a, b],
            BTreeMap::from([(9, ImpactChroma { amount: 0, ..fx() })]),
        ),
        (
            vec![a, b],
            BTreeMap::from([(9, ImpactChroma { amount: 13, ..fx() })]),
        ),
        (
            vec![a, b],
            BTreeMap::from([(
                9,
                ImpactChroma {
                    offset_samples: -9601,
                    ..fx()
                },
            )]),
        ),
        (vec![a, a], BTreeMap::from([(5, fx())])),
        (
            vec![ImpactPulse {
                intensity: f32::NAN,
                ..a
            }],
            BTreeMap::from([(5, fx())]),
        ),
    ] {
        assert!(t.set_impact_state(pulses, fx_map).is_err());
        assert_eq!(t, prior);
    }
    let moved = ImpactPulse {
        peak_sample: 14_671,
        ..a
    };
    t.set_impact_pulses(vec![pulse(14, 18_001), moved])?;
    assert_eq!(t.impact_pulses[0], moved);
    assert_eq!(t.impact_chroma, BTreeMap::from([(5, fx())]));
    t.set_impact_pulses(vec![pulse(14, 18_001)])?;
    assert!(t.impact_chroma.is_empty());
    assert_eq!(t.duration_ms(), 1000);
    assert_eq!(t.beat_markers, old_guides);
    Ok(())
}

#[test]
fn ordinary_load_rejects_forged_versions_duplicates_cap_and_foreign_id() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("malformed.kadrs");
    let mut t = timeline();
    t.set_impact_state(vec![pulse(7, 25_013)], BTreeMap::from([(7, fx())]))?;
    t.save(&path)?;
    let good = json_file(&path)?;
    for version in [2, 10, 11, 13, 14, 20, 22, 23, 24] {
        let mut forged = good.clone();
        forged["version"] = json!(version);
        let wire = serde_json::to_vec(&forged)?;
        fs::write(&path, &wire)?;
        let err = format!("{:#}", Timeline::load(&path).unwrap_err());
        assert!(
            err.contains(&format!(
                "Impact chroma requires timeline version 25; found {version}"
            )),
            "{err}"
        );
        assert_eq!(fs::read(&path)?, wire);
    }
    let v1 = json!({"version":1,"project":t.base,"timeline":good["timeline"]});
    fs::write(&path, serde_json::to_vec(&v1)?)?;
    assert!(format!("{:#}", Timeline::load(&path).unwrap_err())
        .contains("Impact chroma is not supported by timeline version 1"));
    let mut empty = good.clone();
    for explicit in [false, true] {
        let obj = empty["timeline"].as_object_mut().unwrap();
        if explicit {
            obj.insert("impact_chroma".into(), json!({}));
        } else {
            obj.remove("impact_chroma");
        }
        fs::write(&path, serde_json::to_vec(&empty)?)?;
        assert!(format!("{:#}", Timeline::load(&path).unwrap_err())
            .contains("Timeline version 25 requires Impact chroma"));
    }
    let valid = serde_json::to_string(&good)?;
    let entry = serde_json::to_string(&good["timeline"]["impact_chroma"]["7"])?;
    let original = format!("\"impact_chroma\":{{\"7\":{entry}}}");
    assert!(valid.contains(&original));
    for (new_body, diagnostic) in [
        (
            format!("\"7\":{entry},\"7\":{entry}"),
            "Duplicate or zero Impact chroma",
        ),
        (format!("\"0\":{entry}"), "Duplicate or zero Impact chroma"),
        (format!("\"71\":{entry}"), "missing Impact marker 71"),
        (
            format!("\"7\":{}", entry.replace("\"amount\":4", "\"amount\":0")),
            "chroma",
        ),
        (
            (1..=MAX_IMPACT_PULSES + 1)
                .map(|id| format!("\"{id}\":{entry}"))
                .collect::<Vec<_>>()
                .join(","),
            "Too many Impact chroma settings",
        ),
    ] {
        let wire = valid.replacen(&original, &format!("\"impact_chroma\":{{{new_body}}}"), 1);
        fs::write(&path, wire.as_bytes())?;
        let err = format!("{:#}", Timeline::load(&path).unwrap_err());
        assert!(err.contains(diagnostic), "{err}");
        assert_eq!(fs::read(&path)?, wire.as_bytes());
    }
    Ok(())
}

#[test]
fn selective_branch_compare_flags_chroma_even_when_pulses_and_counts_match() -> Result<()> {
    let mut base = timeline();
    let p = pulse(7, 23_777);
    base.set_impact_state(vec![p], BTreeMap::from([(7, fx())]))?;
    let mut incoming = base.clone();
    incoming.set_impact_state(
        vec![p],
        BTreeMap::from([(
            7,
            ImpactChroma {
                direction: ImpactChromaDirection::Right,
                ..fx()
            },
        )]),
    )?;
    assert_eq!(base.impact_pulses, incoming.impact_pulses);
    assert_eq!(base.impact_chroma.len(), incoming.impact_chroma.len());
    let plan = MergePlan::compare(Some(&base), &base, &incoming)?;
    assert_eq!(plan.rows().len(), 1);
    let row = &plan.rows()[0];
    assert_eq!(row.key, MergeKey::Other);
    assert_eq!(row.status, MergeStatus::Unsupported);
    assert!(row
        .note
        .as_deref()
        .unwrap_or_default()
        .contains("сдвиг цветности"));
    assert!(plan.apply(&base, &[MergeKey::Other]).is_err());
    assert_eq!(base.impact_chroma, BTreeMap::from([(7, fx())]));
    Ok(())
}

#[test]
fn v25_branch_recovery_portable_retain_chroma_and_nonmillisecond_guides() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("Impact V2.kadrs");
    let wav = dir.path().join("original.wav");
    write_pcm(&wav)?;
    let source = fs::read(&wav)?;
    let mut t = timeline();
    t.audio.push(AudioClip {
        id: 2,
        path: wav.clone(),
        source_duration_ms: 500,
        in_ms: 0,
        out_ms: 500,
        start_ms: 27,
        gain: 0.75,
        track: 0,
    });
    let marker = BeatMarker {
        id: 31,
        sample: 11_681,
    };
    t.set_beat_markers(vec![marker])?;
    let p = pulse(7, marker.sample);
    t.set_impact_pulses(vec![p])?;
    t.save(&path)?;
    let master = fs::read(&path)?;
    let before = t.clone();
    let branch = BranchStore::for_project(&path)?;
    let old = branch.snapshot("До сдвига", &before)?;
    t.set_impact_state(vec![p], BTreeMap::from([(7, fx())]))?;
    let new = branch.snapshot("После сдвига", &t)?;
    assert_eq!(branch.load(new.id)?.1, t);
    assert_eq!(branch.restore(old.id, &t)?.timeline, before);
    assert_eq!(branch.restore(new.id, &before)?.timeline, t);
    let recovery = RecoveryStore::for_project(&path)?;
    recovery.snapshot(&t)?;
    assert_eq!(recovery.load()?.unwrap(), t);
    let portable_path = dir.path().join("Переносимая копия");
    let cancel = AtomicBool::new(false);
    let portable = write_portable_copy(&t, &portable_path, &cancel)?;
    assert_eq!(portable.assets, 1);
    assert_eq!(verify_portable_copy(&portable_path, &cancel)?.assets, 1);
    assert_eq!(json_file(&portable.project_file)?["version"], 25);
    let relocated = Timeline::load(&portable.project_file)?;
    assert_eq!(relocated.impact_pulses, [p]);
    assert_eq!(relocated.beat_markers, [marker]);
    assert_eq!(relocated.impact_chroma, t.impact_chroma);
    assert_eq!(relocated.duration_ms(), before.duration_ms());
    assert_ne!(relocated.audio[0].path, wav);
    assert_eq!(fs::read(&relocated.audio[0].path)?, source);
    assert_eq!(fs::read(&wav)?, source);
    assert_eq!(fs::read(&path)?, master);

    let branch_file = branch
        .directory()
        .join(format!("revision-{:04}.kbranch", new.id.get()));
    let checkpoint = dir.path().join("Impact V2.kadrs.autosave/latest.json");
    for file in [&branch_file, &checkpoint] {
        let original = fs::read(file)?;
        let mut forged = json_file(file)?;
        assert_eq!(forged["timeline_version"], 25);
        forged["timeline_version"] = json!(24);
        let bytes = serde_json::to_vec(&forged)?;
        fs::write(file, &bytes)?;
        let err = if file == &branch_file {
            branch.load(new.id).unwrap_err()
        } else {
            recovery.load().unwrap_err()
        };
        assert!(format!("{err:#}").contains("Impact chroma requires timeline version 25"));
        assert_eq!(fs::read(file)?, bytes);
        fs::write(file, original)?;
    }
    Ok(())
}

fn write_pcm(path: &Path) -> Result<()> {
    let payload = 24_000u32 * 2;
    let mut bytes = b"RIFF".to_vec();
    bytes.extend((36 + payload).to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(16u32.to_le_bytes());
    bytes.extend(1u16.to_le_bytes());
    bytes.extend(1u16.to_le_bytes());
    bytes.extend(48_000u32.to_le_bytes());
    bytes.extend(96_000u32.to_le_bytes());
    bytes.extend(2u16.to_le_bytes());
    bytes.extend(16u16.to_le_bytes());
    bytes.extend(b"data");
    bytes.extend(payload.to_le_bytes());
    bytes.resize(44 + payload as usize, 0);
    fs::write(path, bytes)?;
    Ok(())
}
