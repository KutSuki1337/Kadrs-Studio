use anyhow::Result;
use kadrs::{
    scene3d::{SceneId, ScenePrimitive},
    scene_mesh::{MeshTriangle, SceneMesh},
    timeline::Timeline,
    track_locks::Lane,
};
use serde_json::{json, Value};
use std::fs;

fn mesh(vertices: usize) -> SceneMesh {
    let mut positions = vec![[0.0, 0.0, 0.0]; vertices];
    positions[1] = [1.0, 0.0, 0.0];
    positions[2] = [0.0, 1.0, 0.0];
    SceneMesh {
        positions,
        triangles: vec![MeshTriangle {
            indices: [0, 1, 2],
            color: [231, 167, 63],
            double_sided: false,
        }],
    }
}

#[test]
fn v20_is_required_only_by_stored_mesh_and_reopen_keeps_stable_refs() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("Scene v20.kadrs");
    let mut cut = Timeline::default();
    let scene = cut.new_scene_3d("Static GLB".into())?;
    cut.set_edit_lock(Lane::V1, true)?;
    cut.save(&path)?;
    let legacy = fs::read(&path)?;
    let legacy_json: Value = serde_json::from_slice(&legacy)?;
    assert_eq!(legacy_json["version"], 19);
    assert!(!String::from_utf8_lossy(&legacy).contains("mesh_assets"));
    assert_eq!(cut, Timeline::load(&path)?);
    let mut candidate = cut.scenes3d[&scene].clone();
    let (mesh_id, object_id) = candidate.insert_mesh(mesh(3), "In-project asset")?;
    let rev = cut.scenes3d[&scene].revision;
    cut.update_scene_3d(scene, candidate)?;
    assert_eq!(cut.scenes3d[&scene].revision, rev + 1);
    let first = cut.add_scene_clip(scene, 250, 50, 350)?;
    let second = cut.add_scene_clip(scene, 900, 600, 1_300)?;
    assert_ne!(first, second);
    cut.save(&path)?;
    let bytes = fs::read(&path)?;
    let mut saved: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(saved["version"], 20);
    assert!(!String::from_utf8_lossy(&bytes).contains(".glb"));
    let reopened = Timeline::load(&path)?;
    assert_eq!(reopened, cut);
    assert!(reopened.track_locks.is_edit_locked(Lane::V1));
    assert!(reopened.has_imported_scene_meshes());
    assert_eq!(
        reopened.scenes3d[&scene].mesh_assets[&mesh_id]
            .triangles
            .len(),
        1
    );
    assert!(reopened.scenes3d[&scene]
        .objects
        .iter()
        .any(|o| o.id == object_id && o.primitive == ScenePrimitive::Mesh(mesh_id)));
    assert!(reopened.scene_clips.iter().all(|c| c.scene_id == scene));
    saved["version"] = json!(19);
    fs::write(&path, serde_json::to_vec(&saved)?)?;
    assert!(format!("{:#}", Timeline::load(&path).unwrap_err())
        .contains("Imported 3D mesh resources require version 20"));
    let mut missing = legacy_json;
    missing["version"] = json!(20);
    fs::write(&path, serde_json::to_vec(&missing)?)?;
    assert!(format!("{:#}", Timeline::load(&path).unwrap_err())
        .contains("requires an imported 3D mesh resource"));
    Ok(())
}

#[test]
fn project_mesh_limit_rejects_last_transaction_without_rewriting_any_resource() -> Result<()> {
    let mut cut = Timeline::default();
    for i in 0..4 {
        let id = cut.new_scene_3d(format!("Asset {}", i + 1))?;
        let mut candidate = cut.scenes3d[&id].clone();
        candidate.insert_mesh(mesh(4_096), "Full resource")?;
        cut.update_scene_3d(id, candidate)?;
    }
    let last = cut.new_scene_3d("Rejected addition".into())?;
    assert_eq!(last, SceneId(5));
    let before = cut.clone();
    let mut candidate = cut.scenes3d[&last].clone();
    candidate.insert_mesh(mesh(4_096), "Would exceed total")?;
    assert!(
        format!("{:#}", cut.update_scene_3d(last, candidate).unwrap_err())
            .contains("Лимит геометрии проекта")
    );
    assert_eq!(cut, before);
    Ok(())
}

/// Licensed, independent Khronos/Cesium sample. Not packaged as an original
/// Kadrs asset and not downloaded implicitly by an ordinary Cargo test.
#[test]
#[ignore = "requires the explicitly pinned Rigged Simple fixture for private QA"]
fn official_rigged_simple_is_refused_by_static_glb_profile() -> Result<()> {
    use kadrs::glb_import::import_glb;
    use std::{path::PathBuf, sync::atomic::AtomicBool};
    let path = PathBuf::from(
        std::env::var_os("KADRS_QA_RIGGED_SIMPLE").expect("absolute pinned RiggedSimple.glb"),
    );
    let metadata = fs::metadata(&path)?;
    assert_eq!(metadata.len(), 15_104);
    let error = import_glb(&path, &AtomicBool::new(false)).unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("анимац")
            || message.contains("Animation")
            || message.contains("skinning")
            || message.contains("скиннинг")
            || message.contains("skin"),
        "expected the genuine animation/skinning refusal: {message}"
    );
    println!("Actual independently licensed GLB rejected: {message}");
    Ok(())
}

#[test]
fn actual_animated_s1_mesh_uses_trimmed_local_poses_across_two_instances() -> Result<()> {
    use kadrs::{
        compose::render_with_settings,
        export_settings::{ExportSettings, VideoRate},
        media::MediaTools,
        scene3d::{SceneCamera, SceneTransform},
        scene3d_motion::{SceneObjectTrack, SceneTransformKey},
    };
    use std::process::Command;

    let tools = MediaTools::discover()?;
    let dir = tempfile::tempdir()?;
    let output = dir.path().join("Two transformed mesh clips.mp4");
    let mut cut = Timeline::default();
    cut.base.width = 128;
    cut.base.height = 72;
    cut.base.fps = 24;
    let id = cut.new_scene_3d("Shared imported triangle poses".into())?;
    let mut scene = cut.scenes3d[&id].clone();
    scene.objects.clear();
    scene.camera = SceneCamera {
        position: [0.0, 0.0, 5.0],
        target: [0.0; 3],
        fov_y_degrees: 40.0,
    };
    scene.background = [0; 3];
    scene.light.intensity = 0.0;
    scene.light.ambient = 1.0;
    let (_, object_id) = scene.insert_mesh(
        SceneMesh {
            positions: vec![[-0.48, -0.5, 0.0], [0.48, -0.5, 0.0], [0.0, 0.65, 0.0]],
            triangles: vec![MeshTriangle {
                indices: [0, 1, 2],
                color: [237, 16, 20],
                double_sided: false,
            }],
        },
        "Imported triangle",
    )?;
    let pose = |x| SceneTransform {
        translation: [x, 0.0, 0.0],
        ..SceneTransform::default()
    };
    scene.objects[0].transform = pose(-1.3);
    scene.animation.objects.push(SceneObjectTrack {
        object_id,
        keys: vec![
            SceneTransformKey {
                ms: 0,
                value: pose(-1.3),
            },
            SceneTransformKey {
                ms: 1_000,
                value: pose(1.3),
            },
        ],
    });
    cut.update_scene_3d(id, scene)?;
    cut.add_scene_clip(id, 0, 0, 250)?;
    cut.add_scene_clip(id, 500, 750, 1_000)?;
    let mut settings = ExportSettings::from_timeline(&cut);
    settings.video_rate = VideoRate::Crf(0);
    render_with_settings(&tools, &cut, &output, &settings, |_| {})?;
    let decoded = Command::new(tools.ffmpeg())
        .args(["-nostdin", "-v", "error", "-filter_threads", "1", "-i"])
        .arg(&output)
        .args([
            "-map",
            "0:v:0",
            "-an",
            "-pix_fmt",
            "rgb24",
            "-threads:v",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .output()?;
    assert!(
        decoded.status.success(),
        "{}",
        String::from_utf8_lossy(&decoded.stderr)
    );
    let frames: Vec<_> = decoded.stdout.chunks_exact(128 * 72 * 3).collect();
    assert_eq!(frames.len(), 18);
    let centroid = |at: usize| {
        let hit: Vec<_> = frames[at]
            .chunks_exact(3)
            .enumerate()
            .filter_map(|(i, rgb)| (rgb[0] > 170 && rgb[1] < 80 && rgb[2] < 80).then_some(i % 128))
            .collect();
        (!hit.is_empty()).then(|| hit.iter().sum::<usize>() as f64 / hit.len() as f64)
    };
    let a = centroid(0).expect("left mesh asset visible");
    let b = centroid(4).expect("first placement evaluates local animation during output");
    let c = centroid(12).expect("trimmed-in mesh is visible on the right");
    assert!(
        a < 51.0 && b > a + 5.0 && b < 61.0 && c > 72.0,
        "{a} {b} {c}"
    );
    assert!((6..12).all(|n| centroid(n).is_none()));
    println!("Actual 24 fps prepared-mesh pipe: x-centroids {a:.2} -> {b:.2}, trimmed second {c:.2}; 6 gap frames remain black");
    Ok(())
}
