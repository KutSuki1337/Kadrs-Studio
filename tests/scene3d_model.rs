use anyhow::Result;
use kadrs::branches::BranchStore;
use kadrs::model::Media;
use kadrs::recovery::RecoveryStore;
use kadrs::scene3d::{
    SceneClip, SceneDocument, SceneId, ScenePrimitive, MAX_SCENES_3D, MAX_SCENE_CLIPS,
    MAX_SCENE_DURATION_MS, MAX_SCENE_OBJECTS, MAX_SCENE_TIMELINE_MS,
};
use kadrs::timeline::Timeline;
use serde_json::{json, Value};
use std::fs;

fn refuses(cut: &mut Timeline, edit: impl FnOnce(&mut Timeline) -> Result<()>) {
    let before = cut.clone();
    assert!(edit(cut).is_err());
    assert_eq!(*cut, before);
}

#[test]
fn live_asset_edits_reach_all_instances_without_changing_ranges_or_audio_clock() -> Result<()> {
    let mut cut = Timeline::default();
    let scene = cut.new_scene_3d("  Сцена «Старт»  ".into())?;
    let initial = cut.scenes3d[&scene].clone();
    assert_eq!(initial.id, scene);
    assert_eq!(initial.name, "Сцена «Старт»");
    assert_eq!(initial.revision, 1);
    assert_eq!(initial.duration_ms, 4_000);
    assert_eq!(initial.camera.position, [4.0, 3.0, 7.0]);
    assert_eq!(
        initial
            .objects
            .iter()
            .map(|o| o.primitive)
            .collect::<Vec<_>>(),
        [
            ScenePrimitive::Plane,
            ScenePrimitive::Cube,
            ScenePrimitive::Sphere
        ]
    );
    assert_eq!(
        cut.duration_ms(),
        0,
        "an unplaced asset never lengthens the project"
    );

    let right = cut.add_scene_clip(scene, 2_000, 900, 2_100)?;
    let left = cut.add_scene_clip(scene, 1_000, 200, 1_200)?;
    assert_eq!(
        cut.scene_clips.iter().map(|c| c.id).collect::<Vec<_>>(),
        [left, right]
    );
    assert_eq!(cut.duration_ms(), 3_200);
    assert_eq!(cut.scene_clip_at(999), None);
    assert_eq!(
        cut.scene_clip_at(1_000).unwrap().source_ms_at(1_000),
        Some(200)
    );
    assert_eq!(
        cut.scene_clip_at(1_999).unwrap().source_ms_at(1_999),
        Some(1_199)
    );
    assert_eq!(
        cut.scene_clip_at(2_000).unwrap().source_ms_at(2_000),
        Some(900)
    );
    assert_eq!(cut.scene_clip_at(3_200), None);
    assert_eq!(cut.snap_start(993, 100, None, 50_000, 10), 1_000);
    assert_eq!(cut.snap_start(993, 100, Some(left), 50_000, 10), 993);

    let previous = cut.clone();
    let before_update = cut.scene_clips.clone();
    let mut next = initial.clone();
    next.camera.position = [0.0, 7.0, 0.0]; // useful overhead camera
    next.camera.target = [0.0, 0.0, 0.0];
    next.light.ambient = 0.4;
    next.objects[1].transform.rotation_deg = [0.0, 65.0, -21.0];
    next.objects[2].color = [220, 10, 170];
    cut.update_scene_3d(scene, next.clone())?;
    assert_eq!(cut.scenes3d[&scene].revision, 2);
    assert_eq!(cut.scene_clips, before_update);
    assert_eq!(cut.duration_ms(), 3_200);
    assert_eq!(cut.base, previous.base);
    assert_eq!(cut.audio, previous.audio);
    for instance in &cut.scene_clips {
        let doc = &cut.scenes3d[&instance.scene_id];
        assert_eq!(doc.objects[2].color, [220, 10, 170]);
    }
    let changed = cut.clone();
    cut.update_scene_3d(scene, next)?; // stale edit replay with identical content
    assert_eq!(cut, changed);
    refuses(&mut cut, |t| t.update_scene_3d(scene, initial));
    assert_eq!(previous.scenes3d[&scene].revision, 1); // undo snapshot stays intact
    Ok(())
}

#[test]
fn placement_and_asset_edits_rollback_without_wrapping_or_creating_orphans() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut cut = Timeline::default();
    let v1 = cut.append_video(Media {
        path: dir.path().join("some.mp4"),
        duration_ms: 500,
        has_audio: false,
    })?;
    let s = cut.new_scene_3d("Геометрия".into())?;
    let a = cut.add_scene_clip(s, 800, 100, 700)?;
    let b = cut.add_scene_clip(s, 1_400, 0, 500)?;
    assert_eq!(a, v1 + 1);
    assert_eq!(b, a + 1);
    assert_eq!(cut.fresh_id()?, b + 1);
    assert_eq!(cut.duration_ms(), 1_900);
    refuses(&mut cut, |t| t.add_scene_clip(s, 799, 0, 2).map(|_| ()));
    refuses(&mut cut, |t| {
        t.add_scene_clip(SceneId(99), 2_000, 0, 500).map(|_| ())
    });
    refuses(&mut cut, |t| {
        t.add_scene_clip(s, 2_000, 0, 4001).map(|_| ())
    });
    refuses(&mut cut, |t| {
        t.add_scene_clip(s, 2_000, 300, 300).map(|_| ())
    });
    refuses(&mut cut, |t| {
        t.add_scene_clip(s, u64::MAX, 0, 500).map(|_| ())
    });
    refuses(&mut cut, |t| {
        t.add_scene_clip(s, MAX_SCENE_TIMELINE_MS, 0, 1).map(|_| ())
    });
    refuses(&mut cut, |t| t.edit_scene_clip(b, 1_399, 0, 500));
    refuses(&mut cut, |t| t.remove_scene_3d(s));
    refuses(&mut cut, |t| t.edit_scene_clip(90, 0, 0, 1));
    refuses(&mut cut, |t| t.remove_scene_clip(90));

    let mut document = cut.scenes3d[&s].clone();
    document.duration_ms = 699;
    refuses(&mut cut, |t| t.update_scene_3d(s, document));
    let mut document = cut.scenes3d[&s].clone();
    document.id = SceneId(105);
    refuses(&mut cut, |t| t.update_scene_3d(s, document));

    cut.edit_scene_clip(b, 200, 0, 500)?;
    assert_eq!(cut.scene_clips[0].id, b);
    assert_eq!(cut.duration_ms(), 1_400);
    cut.edit_scene_clip(b, 200, 0, 500)?;
    cut.remove_scene_clip(b)?;
    cut.remove_scene_clip(a)?;
    cut.remove_scene_3d(s)?;
    assert_eq!(cut.duration_ms(), 500);
    assert_eq!(cut.base.clips[0].id, v1);
    Ok(())
}

#[test]
fn finite_geometry_and_revision_bounds_accept_editable_empty_scenes() -> Result<()> {
    let mut cut = Timeline::default();
    refuses(&mut cut, |t| t.new_scene_3d("  ".into()).map(|_| ()));
    refuses(&mut cut, |t| t.new_scene_3d("не\nимя".into()).map(|_| ()));
    let s = cut.new_scene_3d("Контроль".into())?;
    let individual = cut.scenes3d[&s].clone();
    assert_eq!(individual.fresh_object_id()?, 4);

    let faults: [fn(&mut SceneDocument); 13] = [
        |d| d.duration_ms = 0,
        |d| d.duration_ms = MAX_SCENE_DURATION_MS + 1,
        |d| d.light.direction = [0.0; 3],
        |d| d.light.direction[0] = f32::NAN,
        |d| d.light.ambient = 1.1,
        |d| d.light.intensity = f32::INFINITY,
        |d| d.camera.target = d.camera.position,
        |d| d.camera.fov_y_degrees = 14.999,
        |d| d.camera.position[2] = 100.1,
        |d| d.objects[0].transform.rotation_deg[1] = -360.01,
        |d| d.objects[1].transform.scale[0] = 0.0,
        |d| d.objects[0].transform.translation[2] = f32::NEG_INFINITY,
        |d| d.objects[0].id = d.objects[1].id,
    ];
    for fault in faults {
        let mut bad = individual.clone();
        fault(&mut bad);
        assert!(bad.validate().is_err());
        let before = cut.clone();
        assert!(cut.update_scene_3d(s, bad).is_err());
        assert_eq!(cut, before);
    }

    let mut empty = individual.clone();
    empty.objects.clear();
    empty.background = [0, 20, 255];
    cut.update_scene_3d(s, empty)?;
    assert_eq!(cut.scenes3d[&s].revision, 2);
    assert!(cut.scenes3d[&s].objects.is_empty());

    cut.scenes3d.get_mut(&s).unwrap().revision = u64::MAX;
    let saturated = cut.scenes3d[&s].clone();
    let mut stale_noop = saturated.clone();
    stale_noop.revision = 1;
    cut.update_scene_3d(s, stale_noop)?;
    let mut creative = saturated;
    creative.camera.fov_y_degrees = 65.0;
    refuses(&mut cut, |t| t.update_scene_3d(s, creative));
    Ok(())
}

#[test]
fn all_collection_limits_apply_both_in_memory_and_before_typed_deserialization() -> Result<()> {
    let mut cut = Timeline::default();
    let first = cut.new_scene_3d("Сцена 0".into())?;
    for index in 1..MAX_SCENES_3D {
        cut.new_scene_3d(format!("Сцена {index}"))?;
    }
    refuses(&mut cut, |t| t.new_scene_3d("лишняя".into()).map(|_| ()));
    for index in 0..MAX_SCENE_CLIPS {
        cut.add_scene_clip(first, index as u64 * 32, 0, 32)?;
    }
    refuses(&mut cut, |t| {
        t.add_scene_clip(first, 40_000, 0, 32).map(|_| ())
    });

    let mut document = cut.scenes3d[&first].clone();
    document.objects.clear();
    let mut object = SceneDocument::default().objects.remove(0);
    for i in 1..=MAX_SCENE_OBJECTS {
        object.id = i as u64;
        document.objects.push(object.clone());
    }
    cut.update_scene_3d(first, document.clone())?;
    document = cut.scenes3d[&first].clone();
    object.id += 1;
    document.objects.push(object);
    refuses(&mut cut, |t| t.update_scene_3d(first, document.clone()));
    assert!(serde_json::from_value::<SceneDocument>(serde_json::to_value(document)?).is_err());

    let mut raw = serde_json::to_value(&cut)?;
    let mut overflow = raw.clone();
    overflow["scene_clips"]
        .as_array_mut()
        .unwrap()
        .push(json!({"unexpected":"not a placement"}));
    assert!(serde_json::from_value::<Timeline>(overflow).is_err());
    let mut asset = raw["scenes3d"]["1"].clone();
    asset["id"] = json!(999);
    raw["scenes3d"]["999"] = asset;
    assert!(serde_json::from_value::<Timeline>(raw).is_err());

    let invalid = SceneClip {
        id: 1,
        scene_id: first,
        start_ms: u64::MAX,
        in_ms: 0,
        out_ms: 1,
    };
    assert!(invalid.checked_end_ms().is_err());
    let invalid = SceneClip {
        in_ms: 1,
        ..invalid
    };
    assert!(invalid.checked_duration_ms().is_err());
    Ok(())
}

#[test]
fn scene_only_v16_round_trips_with_portable_branches_and_recovery() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let origin = dir.path().join("Кадры.kadrs");
    let plain = Timeline::default();
    plain.save(&origin)?;
    let plain_bytes = fs::read(&origin)?;
    assert_eq!(
        serde_json::from_slice::<Value>(&plain_bytes)?["version"],
        10
    );
    let mut authored = plain.clone();
    let scene = authored.new_scene_3d("Редактируется после открытия".into())?;
    let only_asset = dir.path().join("asset.kadrs");
    authored.save(&only_asset)?;
    let doc: Value = serde_json::from_slice(&fs::read(&only_asset)?)?;
    assert_eq!(doc["version"], 16);
    assert!(doc["timeline"].get("scene_clips").is_none());
    assert!(doc["timeline"]["scenes3d"]["1"].get("path").is_none());
    assert_eq!(Timeline::load(&only_asset)?, authored);
    assert_eq!(authored.duration_ms(), 0);
    authored.add_scene_clip(scene, 300, 350, 2_650)?;
    authored.add_scene_clip(scene, 2_600, 50, 850)?;

    let checkpoint = RecoveryStore::for_project(&origin)?;
    checkpoint.snapshot(&authored)?;
    assert_eq!(checkpoint.load()?.unwrap(), authored);
    let branches = BranchStore::for_project(&origin)?;
    let branch = branches.snapshot("Сцена и две ссылки", &authored)?;
    assert_eq!(branches.load(branch.id)?.1, authored);
    assert_eq!(fs::read(&origin)?, plain_bytes);

    authored.save(&origin)?;
    let moved = tempfile::tempdir()?;
    let path = moved.path().join("Другая папка.kadrs");
    fs::copy(&origin, &path)?;
    assert_eq!(Timeline::load(&path)?, authored);
    let mut reopened = Timeline::load(&path)?;
    let mut next = reopened.scenes3d[&scene].clone();
    next.background = [255, 32, 8];
    reopened.update_scene_3d(scene, next)?;
    reopened.save(&path)?;
    assert_eq!(Timeline::load(&path)?, reopened);
    assert_eq!(Timeline::load(&origin)?, authored);
    Ok(())
}

#[test]
fn forged_old_blank_duplicate_or_path_bearing_scene_data_is_never_normalized_away() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("validation.kadrs");
    let mut timeline = Timeline::default();
    let s = timeline.new_scene_3d("Контроль".into())?;
    timeline.add_scene_clip(s, 0, 0, 400)?;
    timeline.save(&path)?;
    let good = fs::read_to_string(&path)?;
    let doc: Value = serde_json::from_str(&good)?;
    for v in [2, 10, 14, 15] {
        let mut bad = doc.clone();
        bad["version"] = json!(v);
        fs::write(&path, serde_json::to_vec(&bad)?)?;
        assert!(format!("{:#}", Timeline::load(&path).unwrap_err()).contains("3D scenes"));
    }
    let asset = &doc["timeline"]["scenes3d"]["1"];
    let dup = format!(r#""scenes3d": {{ "1": {asset},"#);
    let dup = good.replacen(r#""scenes3d": {"#, &dup, 1);
    assert_ne!(dup, good);
    fs::write(&path, dup)?;
    assert!(format!("{:#}", Timeline::load(&path).unwrap_err()).contains("Repeated 3D scene"));
    let hostile = good.replacen(
        r#""objects": ["#,
        r#""texture_path": "/unwanted", "objects": ["#,
        1,
    );
    assert_ne!(hostile, good);
    fs::write(&path, hostile)?;
    assert!(format!("{:#}", Timeline::load(&path).unwrap_err()).contains("unknown field"));
    for rule in [
        ("asset_key_mismatch", json!(5)),
        ("dangling_placement", json!(5)),
        ("missing_assets", json!({})),
    ] {
        let mut bad = doc.clone();
        match rule.0 {
            "asset_key_mismatch" => bad["timeline"]["scenes3d"]["1"]["id"] = rule.1,
            "dangling_placement" => bad["timeline"]["scene_clips"][0]["scene_id"] = rule.1,
            _ => bad["timeline"]["scenes3d"] = rule.1,
        }
        fs::write(&path, serde_json::to_vec(&bad)?)?;
        assert!(Timeline::load(&path).is_err());
    }
    let mut bad = timeline.clone();
    let mut same = bad.scene_clips[0];
    same.start_ms = 400;
    bad.scene_clips.push(same);
    assert!(bad.validate().is_err());
    Ok(())
}
