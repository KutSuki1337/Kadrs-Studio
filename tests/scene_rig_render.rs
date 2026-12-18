use kadrs::{
    scene3d::{SceneCamera, SceneClip, SceneDocument, SceneId, SceneLight},
    scene3d_motion::{evaluate_scene, render_scene_rgb_at, SceneTime},
    scene3d_render::render_scene_rgb,
    scene_mesh::{MeshTriangle, SceneMesh, SceneMeshId},
    scene_rig::{
        RigChannel, RigInfluence, RigInterpolation, RigJoint, RigKey, RigLocal, RigNode,
        RigProperty, SceneRig,
    },
};
use std::sync::{atomic::AtomicBool, Arc};

const IDENTITY: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];

fn fixture() -> (SceneDocument, SceneMeshId) {
    let mut doc = SceneDocument::new(SceneId(1), "Rig render oracle".into());
    doc.objects.clear();
    doc.camera = SceneCamera {
        position: [0.0, 0.0, 4.0],
        target: [0.0; 3],
        fov_y_degrees: 40.0,
    };
    doc.background = [15, 22, 30];
    doc.light = SceneLight {
        direction: [0.0, 0.0, 1.0],
        intensity: 0.0,
        ambient: 1.0,
    };
    let mesh = SceneMesh {
        positions: vec![[-0.5, -0.4, 0.0], [0.5, -0.4, 0.0], [0.0, 0.6, 0.0]],
        triangles: vec![MeshTriangle {
            indices: [0, 1, 2],
            color: [218, 91, 42],
            double_sided: false,
        }],
    };
    let local = |translation| RigLocal::Trs {
        translation,
        rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
        scale: [1.0; 3],
    };
    let follow_parent = RigInfluence {
        joints: [0, 0, 0, 0],
        weights: [1.0, 0.0, 0.0, 0.0],
    };
    let rig = SceneRig {
        nodes: vec![
            RigNode {
                parent: None,
                bind: local([0.25, 0.0, 0.0]),
            },
            RigNode {
                parent: Some(0),
                bind: local([0.0, 0.0, 0.0]),
            },
        ],
        joints: vec![
            RigJoint {
                node: 0,
                inverse_bind: IDENTITY,
            },
            RigJoint {
                node: 1,
                inverse_bind: IDENTITY,
            },
        ],
        influences: vec![
            follow_parent,
            follow_parent,
            RigInfluence {
                joints: [0, 1, 0, 0],
                weights: [0.25, 0.75, 0.0, 0.0],
            },
        ],
        animation: vec![RigChannel {
            node: 1,
            target: RigProperty::Translation,
            interpolation: RigInterpolation::Linear,
            keys: vec![
                RigKey {
                    time_us: 8300,
                    value: [0.0; 4],
                },
                RigKey {
                    time_us: 8400,
                    value: [1.0, 0.0, 0.0, 0.0],
                },
            ],
        }],
        motion_amount: 1.0,
    };
    let (id, _) = doc.insert_skin(mesh, rig, "Two-joint triangle").unwrap();
    (doc, id)
}

fn x_top(doc: &SceneDocument, id: SceneMeshId) -> f32 {
    doc.mesh_assets[&id].positions[2][0]
}

#[test]
fn sampled_native_submillisecond_phase_reaches_real_deformed_rgb() {
    let (doc, id) = fixture();
    let cancel = AtomicBool::new(false);
    let clip = SceneClip {
        id: 2,
        scene_id: doc.id,
        start_ms: 0,
        in_ms: 0,
        out_ms: 1000,
    };
    let time = SceneTime::for_clip_frame(&clip, 1, 120).unwrap();
    assert_eq!(time.rounded_ms(), 8);
    assert!((time.as_microseconds_f64() - 25_000.0 / 3.0).abs() < 1e-9);
    assert!(doc.has_temporal_content());
    let original = Arc::clone(&doc.mesh_assets[&id]);
    let pose = evaluate_scene(&doc, time).unwrap();
    let rounded = evaluate_scene(&doc, SceneTime::at_ms(8)).unwrap();
    assert!(pose.mesh_rigs.is_empty());
    assert!(pose.animation.is_empty());
    // Parent bind translation = 1/4, child local sampled translation
    // at (8.333...ms - 8.3ms) / 0.1ms = 1/3; top weight = 3/4.
    assert!((x_top(&pose, id) - 0.5).abs() < 1e-6);
    assert!((x_top(&rounded, id) - 0.25).abs() < 1e-6);
    assert_eq!(x_top(&doc, id), 0.0);
    assert!(Arc::ptr_eq(&doc.mesh_assets[&id], &original));
    assert_eq!(pose.mesh_assets[&id].triangles, original.triangles);

    let mut expected = doc.clone();
    expected.mesh_rigs.clear();
    let mesh = Arc::make_mut(expected.mesh_assets.get_mut(&id).unwrap());
    mesh.positions[0][0] += 0.25;
    mesh.positions[1][0] += 0.25;
    mesh.positions[2][0] = 0.5;
    let rgb = render_scene_rgb_at(&doc, time, 153, 103, &cancel).unwrap();
    assert_eq!(rgb, render_scene_rgb(&expected, 153, 103, &cancel).unwrap());
    assert_ne!(
        rgb,
        render_scene_rgb_at(&doc, SceneTime::at_ms(8), 153, 103, &cancel).unwrap()
    );
}

#[test]
fn bind_is_evaluated_even_without_motion_and_raw_renderer_refuses_source() {
    let (mut doc, id) = fixture();
    let cancel = AtomicBool::new(false);
    doc.set_rig_motion_amount(id, 0.0).unwrap();
    assert!(!doc.has_temporal_content());
    let raw = render_scene_rgb(&doc, 102, 76, &cancel).unwrap_err();
    assert!(raw.to_string().contains("evaluated"), "{raw:#}");
    let still = render_scene_rgb_at(&doc, SceneTime::at_ms(0), 102, 76, &cancel).unwrap();
    assert_eq!(
        still,
        render_scene_rgb_at(&doc, SceneTime::at_ms(1000), 102, 76, &cancel).unwrap()
    );
    let mut stripped = doc.clone();
    stripped.mesh_rigs.clear();
    assert_ne!(
        still,
        render_scene_rgb(&stripped, 102, 76, &cancel).unwrap(),
        "raw local positions shown"
    );
    assert!(
        render_scene_rgb_at(&doc, SceneTime::at_ms(0), 102, 76, &AtomicBool::new(true))
            .unwrap_err()
            .to_string()
            .contains("canceled")
    );
}

#[test]
fn a_collapsed_sample_fails_instead_of_showing_an_unskinned_triangle() {
    let (mut doc, id) = fixture();
    collapse_animation(&mut doc, id);
    doc.validate().unwrap();
    let cancel = AtomicBool::new(false);
    assert!(render_scene_rgb_at(&doc, SceneTime::at_ms(1), 96, 56, &cancel).is_ok());
    let failed = render_scene_rgb_at(&doc, SceneTime::at_ms(10), 96, 56, &cancel).unwrap_err();
    assert!(
        format!("{failed:#}").contains("Cannot evaluate skinned 3D mesh"),
        "{failed:#}"
    );
}

fn collapse_animation(doc: &mut SceneDocument, id: SceneMeshId) {
    let mesh = Arc::make_mut(doc.mesh_assets.get_mut(&id).unwrap());
    mesh.positions = [[-0.5, 0.0, 0.0], [0.5, 0.0, 0.0], [0.0, 1.0, 0.0]].to_vec();
    let rig = Arc::make_mut(doc.mesh_rigs.get_mut(&id).unwrap());
    rig.influences[2] = RigInfluence {
        joints: [1, 0, 0, 0],
        weights: [1.0, 0.0, 0.0, 0.0],
    };
    rig.animation[0].keys[1].value = [0.5, -1.0, 0.0, 0.0];
}

#[test]
fn uninstanced_retained_rig_does_not_change_or_block_rendering() {
    let (mut doc, id) = fixture();
    collapse_animation(&mut doc, id);
    let saved_geometry = Arc::clone(&doc.mesh_assets[&id]);
    doc.objects.clear();
    assert!(!doc.has_temporal_content());
    doc.validate().unwrap();
    let stop = AtomicBool::new(false);
    let pose = evaluate_scene(&doc, SceneTime::at_ms(10)).unwrap();
    assert!(pose.mesh_rigs.is_empty() && !pose.mesh_assets.contains_key(&id));
    let rgb = render_scene_rgb_at(&doc, SceneTime::at_ms(10), 94, 54, &stop).unwrap();
    assert!(rgb.chunks_exact(3).all(|pixel| pixel == doc.background));
    assert_eq!(rgb, render_scene_rgb(&doc, 94, 54, &stop).unwrap());
    assert!(Arc::ptr_eq(&saved_geometry, &doc.mesh_assets[&id]));
    assert!(doc.mesh_rigs[&id].has_motion());
}

fn small_canvas_timeline(
    length_ms: u64,
    rig_count: usize,
    vertex_count: usize,
) -> kadrs::timeline::Timeline {
    let (mut doc, id) = fixture();
    let mut mesh = (*doc.mesh_assets[&id]).clone();
    let mut rig = (*doc.mesh_rigs[&id]).clone();
    mesh.positions.resize(vertex_count, [0.0; 3]);
    let extra_influence = rig.influences[0];
    rig.influences.resize(vertex_count, extra_influence);
    doc.objects.clear();
    doc.mesh_assets.clear();
    doc.mesh_rigs.clear();
    doc.duration_ms = length_ms;
    for i in 0..rig_count {
        doc.insert_skin(mesh.clone(), rig.clone(), &format!("Rig {i}"))
            .unwrap();
    }
    let mut timeline = kadrs::timeline::Timeline::default();
    timeline.base.width = 2;
    timeline.base.height = 2;
    timeline.base.fps = 120;
    timeline.scenes3d.insert(doc.id, doc);
    timeline
        .add_scene_clip(SceneId(1), 0, 0, length_ms)
        .unwrap();
    timeline.validate().unwrap();
    timeline
}

#[test]
fn public_export_preflights_skin_frame_and_weight_budgets_before_output() {
    let tools = kadrs::media::MediaTools::discover().expect("FFmpeg and FFprobe");
    let folder = tempfile::tempdir().unwrap();
    let output = folder.path().join("existing.mp4");
    let sentinel = b"leave the original output untouched";
    std::fs::write(&output, sentinel).unwrap();
    for mut timeline in [
        small_canvas_timeline(40_000, 1, 3),
        small_canvas_timeline(25_000, 2, 1_024),
    ] {
        let error = kadrs::compose::render(&tools, &timeline, &output, |_| {}).unwrap_err();
        assert!(
            error.to_string().contains("16,777,216 weight slots"),
            "{error:#}"
        );
        {
            let doc = timeline.scenes3d.values_mut().next().unwrap();
            // Keep the rig resources in the project but remove every instance.
            doc.objects.clear();
        }
        // The same long interval now makes it past the skin work check.
        let error = kadrs::compose::render(&tools, &timeline, &output, |_| {}).unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error:#}");
        assert_eq!(std::fs::read(&output).unwrap(), sentinel);
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
    }
}
