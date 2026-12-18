//! Optional measured baseline with original fixture; offline, not a timing gate.
use anyhow::{Context, Result};
use kadrs::{
    glb_import::import_scene_glb,
    scene3d::{SceneCamera, SceneDocument, SceneId, SceneLight},
    scene3d_motion::{render_scene_rgb_at, SceneTime},
    scene_rig_offsets::RigOffsetKey,
    scene_rig_rotations::RigRotationKey,
};
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

fn percentile(s: &[Duration], fraction: f64) -> f64 {
    let n = ((s.len() as f64 * fraction).ceil() as usize).clamp(1, s.len());
    s[n - 1].as_secs_f64() * 1_000.0
}

fn peak_rss_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

#[test]
#[ignore = "opt-in Linux CPU benchmark; provide the original bounded rig fixture"]
fn fixed_original_rig_pose_raster_and_rss() -> Result<()> {
    let input = PathBuf::from(
        std::env::var_os("KADRS_QA_ORIGINAL_RIG_GLB")
            .context("Set KADRS_QA_ORIGINAL_RIG_GLB to the known hand-authored GLB fixture")?,
    );
    let cancel = AtomicBool::new(false);
    let imported = import_scene_glb(&input, &cancel)?;
    let rig = imported
        .rig
        .context("CPU benchmark requires real skinning")?;
    let vertices = imported.mesh.positions.len();
    let triangles = imported.mesh.triangles.len();
    let mut scene = SceneDocument::new(SceneId(65), "Original CPU acceptance rig".into());
    scene.objects.clear();
    scene.background = [8, 13, 30];
    scene.camera = SceneCamera {
        position: [0., 0., 6.],
        target: [0.; 3],
        fov_y_degrees: 42.,
    };
    scene.light = SceneLight {
        direction: [0., 0., 1.],
        intensity: 0.0,
        ambient: 1.0,
    };
    let (id, _) = scene.insert_skin(imported.mesh, rig, "Original movable layer")?;
    let rig = &scene.mesh_rigs[&id];
    let input = &scene.mesh_assets[&id];
    let length = scene
        .duration_ms
        .min((u64::from(rig.duration_us()) + 999) / 1_000);
    assert!(length > 100 && rig.has_motion());
    let linear_times: Vec<_> = (0..20).map(|t| length * t / 19).collect();
    let mut solver = Vec::new();
    for &ms in &linear_times {
        let start = Instant::now();
        let pose = rig.skin_mesh(input, ms as f64 * 1_000.0, &cancel)?;
        solver.push(start.elapsed());
        black_box(pose);
    }
    solver.sort();
    println!(
        "real original rig: {vertices} vertices, {triangles} triangles; n={} solver-only p50/p95 {:.3}/{:.3} ms",
        solver.len(),
        percentile(&solver, 0.5),
        percentile(&solver, 0.95),
    );
    for (width, height) in [(384, 216), (960, 540)] {
        for &warm in &linear_times[..2] {
            black_box(render_scene_rgb_at(
                &scene,
                SceneTime::at_ms(warm),
                width,
                height,
                &cancel,
            )?);
        }
        let mut raster = Vec::new();
        let mut first: Option<Vec<u8>> = None;
        let mut changed = 0usize;
        for &ms in &linear_times {
            let start = Instant::now();
            let rgb = render_scene_rgb_at(&scene, SceneTime::at_ms(ms), width, height, &cancel)?;
            raster.push(start.elapsed());
            assert_eq!(rgb.len(), (width * height * 3) as usize);
            if let Some(first) = &first {
                changed += usize::from(first != &rgb);
            } else {
                first = Some(rgb);
            }
        }
        assert!(changed > 0, "measured raster must actually animate");
        raster.sort();
        println!(
            "{width}×{height} n={} moved_frames={changed} solver+BVH+raster p50/p95/max {:.3}/{:.3}/{:.3} ms; process peak RSS {:?} KiB",
            raster.len(),
            percentile(&raster, 0.5),
            percentile(&raster, 0.95),
            percentile(&raster, 1.0),
            peak_rss_kib(),
        );
    }
    let node = rig
        .joints
        .last()
        .context("test fixture has no child joint")?
        .node;
    let mut edited = scene.clone();
    edited.set_rig_joint_offset_key(
        id,
        node,
        RigOffsetKey {
            time_us: (length * 500) as u32,
            delta: [0.5, -0.25, 0.0],
        },
    )?;
    assert_eq!(edited.mesh_rigs, scene.mesh_rigs);
    for (width, height) in [(384, 216), (960, 540)] {
        let run = |project, ms| {
            let start = Instant::now();
            let picture =
                render_scene_rgb_at(project, SceneTime::at_ms(ms), width, height, &cancel)?;
            Ok::<_, anyhow::Error>((start.elapsed(), picture))
        };
        for project in [&scene, &edited] {
            black_box(run(project, length / 2)?);
            black_box(run(project, length)?);
        }
        let mut baseline = Vec::new();
        let mut after = Vec::new();
        let mut changed = 0;
        for (i, &ms) in linear_times.iter().enumerate() {
            let ((a, before), (b, picture)) = if i % 2 == 0 {
                (run(&scene, ms)?, run(&edited, ms)?)
            } else {
                let b = run(&edited, ms)?;
                (run(&scene, ms)?, b)
            };
            baseline.push(a);
            after.push(b);
            changed += usize::from(before != picture);
        }
        assert!(
            changed >= 10,
            "the measured manual local key must visibly deform the fixture"
        );
        baseline.sort();
        after.sort();
        println!(
            "{width}×{height} n={} edited_frames={changed} interleaved p50/p95 before {:.3}/{:.3} ms after {:.3}/{:.3} ms; process peak RSS {:?} KiB",
            after.len(),
            percentile(&baseline, 0.5),
            percentile(&baseline, 0.95),
            percentile(&after, 0.5),
            percentile(&after, 0.95),
            peak_rss_kib()
        );
    }
    let mut turned = edited.clone();
    turned.set_rig_joint_rotation_key(
        id,
        node,
        RigRotationKey::from_axis_angle((length * 500) as u32, [1., 0., 0.], 60.)?,
    )?;
    assert_eq!(turned.mesh_rigs, edited.mesh_rigs);
    assert_eq!(turned.mesh_rig_offsets, edited.mesh_rig_offsets);
    for (width, height) in [(384, 216), (960, 540)] {
        let run = |project, ms| {
            let start = Instant::now();
            let picture =
                render_scene_rgb_at(project, SceneTime::at_ms(ms), width, height, &cancel)?;
            Ok::<_, anyhow::Error>((start.elapsed(), picture))
        };
        for project in [&edited, &turned] {
            black_box(run(project, length / 2)?);
            black_box(run(project, length)?);
        }
        let mut baseline = Vec::new();
        let mut after = Vec::new();
        let mut changed = 0;
        for (i, &ms) in linear_times.iter().enumerate() {
            let ((a, before), (b, picture)) = if i % 2 == 0 {
                (run(&edited, ms)?, run(&turned, ms)?)
            } else {
                let b = run(&turned, ms)?;
                (run(&edited, ms)?, b)
            };
            baseline.push(a);
            after.push(b);
            changed += usize::from(before != picture);
        }
        assert!(
            changed >= 10,
            "a real quaternion key must visibly rotate the measured fixture"
        );
        baseline.sort();
        after.sort();
        println!(
            "{width}×{height} n={} rotated_frames={changed} interleaved p50/p95 before {:.3}/{:.3} ms after {:.3}/{:.3} ms; process peak RSS {:?} KiB",
            after.len(),
            percentile(&baseline, 0.5),
            percentile(&baseline, 0.95),
            percentile(&after, 0.5),
            percentile(&after, 0.95),
            peak_rss_kib()
        );
    }
    Ok(())
}
