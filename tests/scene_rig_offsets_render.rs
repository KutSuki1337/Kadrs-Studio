use kadrs::{
    scene3d::{SceneCamera, SceneClip, SceneDocument, SceneId, SceneLight, SceneTransform},
    scene3d_motion::{
        evaluate_scene, project_rig_joint, render_scene_rgb_at, SceneCameraKey, SceneObjectTrack,
        SceneTime, SceneTransformKey,
    },
    scene3d_render::render_scene_rgb,
    scene_mesh::{MeshTriangle, SceneMesh, SceneMeshId},
    scene_rig::{
        RigChannel, RigInfluence, RigInterpolation, RigJoint, RigKey, RigLocal, RigNode,
        RigProperty, SceneRig,
    },
    scene_rig_offsets::RigOffsetKey,
};
use std::sync::{atomic::AtomicBool, Arc};

const IDENTITY: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];

fn scene() -> (SceneDocument, SceneMeshId, u64) {
    let mut scene = SceneDocument::new(SceneId(1), "Offset raster oracle".into());
    scene.objects.clear();
    scene.camera = SceneCamera {
        position: [0.0, 0.0, 4.0],
        target: [0.0; 3],
        fov_y_degrees: 40.0,
    };
    scene.light = SceneLight {
        direction: [0.0, 0.0, 1.0],
        intensity: 0.0,
        ambient: 1.0,
    };
    scene.background = [19, 28, 47];
    let mesh = SceneMesh {
        positions: vec![[-0.5, -0.4, 0.0], [0.5, -0.4, 0.0], [0.0, 0.6, 0.0]],
        triangles: vec![MeshTriangle {
            indices: [0, 1, 2],
            color: [218, 91, 42],
            double_sided: false,
        }],
    };
    let q = std::f32::consts::FRAC_1_SQRT_2;
    let follow_parent = RigInfluence {
        joints: [0; 4],
        weights: [1.0, 0.0, 0.0, 0.0],
    };
    let rig = SceneRig {
        nodes: vec![
            RigNode {
                parent: None,
                bind: RigLocal::Trs {
                    translation: [0.25, 0.0, 0.0],
                    rotation_xyzw: [0.0, 0.0, q, q],
                    scale: [1.0; 3],
                },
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
        motion_amount: 0.0,
    };
    let (mesh_id, object_id) = scene
        .insert_skin(mesh, rig, "Original two-joint triangle")
        .unwrap();
    (scene, mesh_id, object_id)
}

fn key(scene: &mut SceneDocument, id: SceneMeshId, us: u32, x: f32) {
    scene
        .set_rig_joint_offset_key(
            id,
            1,
            RigOffsetKey {
                time_us: us,
                delta: [x, 0.0, 0.0],
            },
        )
        .unwrap();
}

fn sample_time(doc: &SceneDocument, fps: u32) -> SceneTime {
    SceneTime::for_clip_frame(
        &SceneClip {
            id: 2,
            scene_id: doc.id,
            start_ms: 0,
            in_ms: 0,
            out_ms: 1_000,
        },
        1,
        fps,
    )
    .unwrap()
}

fn test_pose_y(scene: &SceneDocument, id: SceneMeshId, t: SceneTime, expected: f32) {
    let sampled = evaluate_scene(scene, t).unwrap();
    assert!(sampled.mesh_rigs.is_empty() && sampled.mesh_rig_offsets.is_empty());
    let point = sampled.mesh_assets[&id].positions[2];
    assert!(
        (point[0] + 0.35).abs() < 2e-6 && (point[1] - expected).abs() < 2e-6,
        "{point:?}"
    );
}

#[test]
fn parent_axis_additive_and_fractional_time_drive_actual_raster() {
    let (mut doc, id, _) = scene();
    let raw = Arc::clone(&doc.mesh_assets[&id]);
    let original_rig = Arc::clone(&doc.mesh_rigs[&id]);
    key(&mut doc, id, 8300, 0.0);
    key(&mut doc, id, 8400, 0.6);
    let at = sample_time(&doc, 120);
    assert_eq!(at.rounded_ms(), 8);
    assert!((at.as_microseconds_f64() - 25_000.0 / 3.0).abs() < 1e-8);
    assert_eq!(SceneTime::at_us(8300).as_microseconds_f64(), 8300.0);
    assert!(doc.has_temporal_content());
    assert!(Arc::ptr_eq(&original_rig, &doc.mesh_rigs[&id]));
    assert!(Arc::ptr_eq(&raw, &doc.mesh_assets[&id]));

    // The parent rotates joint-local X onto +Y. 1/3 of the authored
    // 0.6 delta reaches the joint; 3/4 of that reaches only the tip.
    test_pose_y(&doc, id, at, 0.15);
    test_pose_y(&doc, id, SceneTime::at_ms(8), 0.0);
    test_pose_y(&doc, id, SceneTime::at_ms(1000), 0.45);

    // Independent baked geometry; not a call to the production rig solver.
    let mut baked = doc.clone();
    baked.mesh_rigs.clear();
    baked.mesh_rig_offsets.clear();
    Arc::make_mut(baked.mesh_assets.get_mut(&id).unwrap()).positions =
        [[0.65, -0.5, 0.0], [0.65, 0.5, 0.0], [-0.35, 0.15, 0.0]].to_vec();
    let stop = AtomicBool::new(false);
    let actual = render_scene_rgb_at(&doc, at, 153, 103, &stop).unwrap();
    assert_eq!(actual, render_scene_rgb(&baked, 153, 103, &stop).unwrap());
    assert_ne!(
        actual,
        render_scene_rgb_at(&doc, SceneTime::at_ms(8), 153, 103, &stop).unwrap()
    );

    doc.set_rig_motion_amount(id, 0.5).unwrap();
    // Imported local X is 1/3 * .5 before adding the independent .2.
    test_pose_y(&doc, id, at, 0.275);
    assert_eq!(doc.mesh_rigs[&id].animation, original_rig.animation);
}

#[test]
fn real_joint_marker_uses_sampled_camera_and_instance_not_raw_skin_origin() {
    let (mut doc, id, instance) = scene();
    key(&mut doc, id, 8300, 0.0);
    key(&mut doc, id, 8400, 0.6);
    let at = sample_time(&doc, 120);
    doc.objects[0].transform = SceneTransform {
        translation: [0.12, 0.02, 0.0],
        scale: [2.0, 1.5, 1.0],
        rotation_deg: [0.0, 0.0, 90.0],
    };
    doc.animation.objects.push(SceneObjectTrack {
        object_id: instance,
        keys: vec![SceneTransformKey {
            ms: 10,
            value: SceneTransform {
                translation: [0.24, 0.14, 0.0],
                ..doc.objects[0].transform
            },
        }],
    });
    doc.animation.camera.push(SceneCameraKey {
        ms: 10,
        value: SceneCamera {
            position: [0.0, 0.025, 4.0],
            target: [0.0, 0.025, 0.0],
            ..doc.camera
        },
    });
    doc.validate().unwrap();
    let stop = AtomicBool::new(false);

    let raster_before = render_scene_rgb_at(&doc, at, 153, 103, &stop).unwrap();
    let p = project_rig_joint(&doc, at, instance, 1, 153, 103, &stop)
        .unwrap()
        .unwrap();
    // Actual joint = (.25,.2,0) in rig world; scaled (.5,.3,0)
    // rotated (-.3,.5,0) then translated (.22,.12,0). Joint depth=4.
    let h = 20.0_f64.to_radians().tan();
    let center_offset_y = 0.025 * 5.0 / 6.0;
    let expected = [
        0.5 * (1.0 - 0.08 / (4.0 * h * (153.0 / 103.0))),
        0.5 * (1.0 - (0.62 - center_offset_y) / (4.0 * h)),
    ];
    for axis in 0..2 {
        assert!(
            (f64::from(p[axis]) - expected[axis]).abs() < 2e-6,
            "{p:?} vs {expected:?}"
        );
    }
    assert_eq!(
        raster_before,
        render_scene_rgb_at(&doc, at, 153, 103, &stop).unwrap()
    );
    assert!(project_rig_joint(&doc, at, instance, 99, 153, 103, &stop).is_err());
    doc.animation.objects.clear();
    doc.objects[0].transform.translation[2] = 8.0;
    assert!(project_rig_joint(&doc, at, instance, 1, 153, 103, &stop)
        .unwrap()
        .is_none());
    doc.objects[0].transform.translation = [30.0, 0.0, 0.0];
    assert!(project_rig_joint(&doc, at, instance, 1, 153, 103, &stop)
        .unwrap()
        .is_none());
}

#[test]
fn static_zero_and_fixed_t0_offsets_hold_but_delayed_nonzero_ramps() {
    let (mut doc, id, _) = scene();
    key(&mut doc, id, 5000, 0.0);
    assert!(!doc.has_temporal_content());
    assert!(doc.remove_rig_joint_offset_key(id, 1, 5000).unwrap());
    key(&mut doc, id, 0, 0.6);
    key(&mut doc, id, 1000, 0.6);
    assert!(!doc.has_temporal_content());
    let stop = AtomicBool::new(false);
    let still = render_scene_rgb_at(&doc, SceneTime::at_ms(0), 133, 83, &stop).unwrap();
    assert_eq!(
        still,
        render_scene_rgb_at(&doc, SceneTime::at_ms(900), 133, 83, &stop).unwrap()
    );
    test_pose_y(&doc, id, SceneTime::at_ms(0), 0.45);
    assert!(doc.remove_rig_joint_offset_key(id, 1, 0).unwrap());
    assert!(doc.has_temporal_content());
    test_pose_y(&doc, id, SceneTime::at_us(500), 0.225);
    doc.objects.clear();
    assert!(!doc.has_temporal_content());
    assert!(doc.mesh_rig_offsets.contains_key(&id));
    let rgb = render_scene_rgb(&doc, 133, 83, &stop).unwrap();
    assert!(rgb.chunks_exact(3).all(|p| p == doc.background));
}

#[test]
fn actual_export_preflight_charges_manual_motion_but_not_held_or_dormant_rigs() {
    let (mut scene, id, _) = scene();
    scene.duration_ms = 40_000;
    key(&mut scene, id, 1000, 0.6);
    let mut timeline = kadrs::timeline::Timeline::default();
    timeline.base.width = 2;
    timeline.base.height = 2;
    timeline.base.fps = 120;
    timeline.scenes3d.insert(scene.id, scene);
    timeline.add_scene_clip(SceneId(1), 0, 0, 40_000).unwrap();
    let tools = kadrs::media::MediaTools::discover().expect("FFmpeg/FFprobe");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("existing.mp4");
    std::fs::write(&path, b"unchanged").unwrap();
    let error = |t: &kadrs::timeline::Timeline| {
        kadrs::compose::render(&tools, t, &path, |_| {})
            .unwrap_err()
            .to_string()
    };
    assert!(error(&timeline).contains("3,600 evaluated frames"));
    let doc = timeline.scenes3d.get_mut(&SceneId(1)).unwrap();
    key(doc, id, 0, 0.6);
    assert!(error(&timeline).contains("already exists"));
    let doc = timeline.scenes3d.get_mut(&SceneId(1)).unwrap();
    doc.remove_rig_joint_offset_key(id, 1, 0).unwrap();
    doc.objects.clear();
    assert!(error(&timeline).contains("already exists"));
    assert_eq!(std::fs::read(&path).unwrap(), b"unchanged");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}
