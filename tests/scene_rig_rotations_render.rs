use kadrs::{
    scene3d::{SceneCamera, SceneClip, SceneDocument, SceneId, SceneLight, SceneTransform},
    scene3d_motion::{
        evaluate_scene, project_rig_joint, project_rig_joint_axes, render_scene_rgb_at,
        SceneCameraKey, SceneObjectTrack, SceneTime, SceneTransformKey,
    },
    scene3d_render::render_scene_rgb,
    scene_mesh::{MeshTriangle, SceneMesh, SceneMeshId},
    scene_rig::{
        RigChannel, RigInfluence, RigInterpolation, RigJoint, RigKey, RigLocal, RigNode,
        RigProperty, SceneRig,
    },
    scene_rig_offsets::RigOffsetKey,
    scene_rig_rotations::RigRotationKey,
};
use std::sync::{atomic::AtomicBool, Arc};

const IDENTITY: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];
const ID_Q: [f32; 4] = [0.0, 0.0, 0.0, 1.0];
const TIP: [f32; 3] = [-0.31, 0.68, 0.36];
const JOINT_T: [f32; 3] = [0.2, 0.1, 0.0];
const MANUAL_T: [f32; 3] = [0.11, 0.02, 0.04];
const JOINT_S: [f32; 3] = [1.25, 0.75, 1.0];

fn fixture() -> (SceneDocument, SceneMeshId, u64) {
    let mut scene = SceneDocument::new(SceneId(1), "Original quaternion raster oracle".into());
    scene.objects.clear();
    scene.camera = SceneCamera {
        position: [0.0, 0.0, 3.8],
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
        positions: vec![[-0.43, -0.36, -0.42], [0.57, -0.21, 0.12], TIP],
        triangles: vec![MeshTriangle {
            indices: [0, 1, 2],
            color: [218, 91, 42],
            double_sided: true,
        }],
    };
    let q = std::f32::consts::FRAC_1_SQRT_2;
    let mut affine = IDENTITY;
    affine[4] = 0.25; // x' = x + y/4 - .1, y' = y + .05.
    affine[12] = -0.1;
    affine[13] = 0.05;
    let rig = SceneRig {
        nodes: vec![
            RigNode {
                parent: None,
                bind: RigLocal::Matrix(affine),
            },
            RigNode {
                parent: Some(0),
                bind: RigLocal::Trs {
                    translation: JOINT_T,
                    rotation_xyzw: ID_Q,
                    scale: JOINT_S,
                },
            },
        ],
        joints: vec![RigJoint {
            node: 1,
            inverse_bind: IDENTITY,
        }],
        influences: vec![
            RigInfluence {
                joints: [0; 4],
                weights: [1.0, 0.0, 0.0, 0.0],
            };
            3
        ],
        animation: vec![RigChannel {
            node: 1,
            target: RigProperty::Rotation,
            interpolation: RigInterpolation::Linear,
            keys: vec![
                RigKey {
                    time_us: 0,
                    value: [q, 0.0, 0.0, q],
                },
                RigKey {
                    time_us: 12_000,
                    value: [q, 0.0, 0.0, q],
                },
            ],
        }],
        motion_amount: 1.0,
    };
    let (mesh_id, object_id) = scene
        .insert_skin(mesh, rig, "Original affine hinge")
        .unwrap();
    (scene, mesh_id, object_id)
}

fn set(scene: &mut SceneDocument, id: SceneMeshId, us: u32, rotation_xyzw: [f32; 4]) {
    scene
        .set_rig_joint_rotation_key(
            id,
            1,
            RigRotationKey {
                time_us: us,
                rotation_xyzw,
            },
        )
        .unwrap();
}

fn about_z(degrees: f32, us: u32) -> RigRotationKey {
    RigRotationKey::from_axis_angle(us, [0.0, 0.0, 1.0], degrees).unwrap()
}

fn offsets(scene: &mut SceneDocument, id: SceneMeshId) {
    scene
        .set_rig_joint_offset_key(
            id,
            1,
            RigOffsetKey {
                time_us: 0,
                delta: MANUAL_T,
            },
        )
        .unwrap();
}

fn baked_xy(p: [f32; 3], manual_deg: f64, source_is_x90: bool) -> [f32; 3] {
    // Independent hand-composed right-handed rotation matrices at the sampled
    // phase. Imported Rx acts on the result of manual Rz, not vice versa.
    let [x, y, z] = std::array::from_fn(|i| f64::from(p[i]) * f64::from(JOINT_S[i]));
    let (s, c) = manual_deg.to_radians().sin_cos();
    let (a, b) = (c * x - s * y, s * x + c * y);
    let r = if source_is_x90 { [a, -z, b] } else { [a, b, z] };
    let [a, b, c] = std::array::from_fn(|i| r[i] + f64::from(JOINT_T[i]) + f64::from(MANUAL_T[i]));
    [(a + 0.25 * b - 0.1) as f32, (b + 0.05) as f32, c as f32]
}

fn close<const N: usize>(actual: [f32; N], expected: [f32; N]) {
    for k in 0..N {
        assert!(
            (actual[k] - expected[k]).abs() < 3e-6,
            "{actual:?} != {expected:?}"
        );
    }
}

#[test]
fn actual_sub_millisecond_raster_is_imported_x_after_manual_z_with_unchanged_pivot() {
    let (mut doc, id, object) = fixture();
    let stop = AtomicBool::new(false);
    offsets(&mut doc, id);
    let raw = Arc::clone(&doc.mesh_assets[&id]);
    let rig = Arc::clone(&doc.mesh_rigs[&id]);
    let plain_pivot = project_rig_joint(&doc, SceneTime::at_us(8300), object, 1, 173, 101, &stop)
        .unwrap()
        .unwrap();
    set(&mut doc, id, 8300, ID_Q);
    doc.set_rig_joint_rotation_key(id, 1, about_z(90.0, 8400))
        .unwrap();
    let at = SceneTime::for_clip_frame(
        &SceneClip {
            id: 2,
            scene_id: doc.id,
            start_ms: 0,
            in_ms: 0,
            out_ms: 1000,
        },
        1,
        120,
    )
    .unwrap();
    assert_eq!(at.rounded_ms(), 8);
    assert!((at.as_microseconds_f64() - 25_000.0 / 3.0).abs() < 1e-8);
    assert!(Arc::ptr_eq(&raw, &doc.mesh_assets[&id]));
    assert!(Arc::ptr_eq(&rig, &doc.mesh_rigs[&id]));

    let evaluated = evaluate_scene(&doc, at).unwrap();
    assert!(evaluated.mesh_rigs.is_empty());
    assert!(evaluated.mesh_rig_offsets.is_empty());
    assert!(evaluated.mesh_rig_rotations.is_empty());
    for (p, source) in evaluated.mesh_assets[&id]
        .positions
        .iter()
        .zip(&raw.positions)
    {
        close(*p, baked_xy(*source, 30.0, true));
    }
    let mut baked = doc.clone();
    baked.mesh_rigs.clear();
    baked.mesh_rig_offsets.clear();
    baked.mesh_rig_rotations.clear();
    Arc::make_mut(baked.mesh_assets.get_mut(&id).unwrap()).positions = raw
        .positions
        .iter()
        .map(|p| baked_xy(*p, 30.0, true))
        .collect();

    let actual = render_scene_rgb_at(&doc, at, 173, 101, &stop).unwrap();
    assert_eq!(actual, render_scene_rgb(&baked, 173, 101, &stop).unwrap());
    assert_ne!(
        actual,
        render_scene_rgb_at(&doc, SceneTime::at_ms(8), 173, 101, &stop).unwrap()
    );
    assert_eq!(
        project_rig_joint(&doc, at, object, 1, 173, 101, &stop)
            .unwrap()
            .unwrap(),
        plain_pivot
    );
    assert!(render_scene_rgb(&doc, 173, 101, &stop).is_err());
    let canceled = AtomicBool::new(true);
    assert!(render_scene_rgb_at(&doc, at, 173, 101, &canceled).is_err());
}

#[test]
fn joint_axes_use_layered_hierarchy_interpolated_instance_and_camera() {
    let (mut doc, id, object) = fixture();
    offsets(&mut doc, id);
    doc.set_rig_joint_rotation_key(id, 1, about_z(60.0, 0))
        .unwrap();
    doc.objects[0].transform = SceneTransform {
        translation: [0.0, 0.02, 0.0],
        rotation_deg: [0.0, 0.0, 90.0],
        scale: [1.15, 0.7, 0.8],
    };
    doc.animation.objects.push(SceneObjectTrack {
        object_id: object,
        keys: vec![SceneTransformKey {
            ms: 10,
            value: SceneTransform {
                translation: [0.2, 0.06, 0.0],
                ..doc.objects[0].transform
            },
        }],
    });
    doc.animation.camera.push(SceneCameraKey {
        ms: 10,
        value: SceneCamera {
            position: [0.0, 0.08, 3.8],
            target: [0.0, 0.08, 0.0],
            ..doc.camera
        },
    });
    doc.validate().unwrap();
    let (w, h) = (181, 111);
    let time = SceneTime::at_ms(5);
    let stop = AtomicBool::new(false);
    let before = render_scene_rgb_at(&doc, time, w, h, &stop).unwrap();
    let (origin, endpoints) = project_rig_joint_axes(&doc, time, object, 1, w, h, &stop)
        .unwrap()
        .unwrap();
    let expected = |point| {
        let [world_x, world_y, z] = baked_xy(point, 60.0, true).map(f64::from);
        let x = 0.1 - 0.7 * world_y;
        let y = 0.04 + 1.15 * world_x;
        let depth = 3.8 - 0.8 * z;
        let half_h = 20.0_f64.to_radians().tan();
        let half_w = half_h * f64::from(w) / f64::from(h);
        [
            (0.5 + x / (2.0 * depth * half_w)) as f32,
            (0.5 - (y - 0.04) / (2.0 * depth * half_h)) as f32,
        ]
    };
    close(origin, expected([0.0; 3]));
    for (k, endpoint) in endpoints.into_iter().enumerate() {
        let mut unit = [0.0; 3];
        unit[k] = 1.0;
        close(endpoint.expect("axis is not edge-on"), expected(unit));
    }
    assert_eq!(
        origin,
        project_rig_joint(&doc, time, object, 1, w, h, &stop)
            .unwrap()
            .unwrap()
    );
    assert!(project_rig_joint_axes(&doc, time, object, 0, w, h, &stop).is_err());
    assert_eq!(
        before,
        render_scene_rgb_at(&doc, time, w, h, &stop).unwrap()
    );
}

#[test]
fn axis_crossing_the_eye_clips_forward_to_the_viewport_edge() {
    let (mut doc, id, object) = fixture();
    let rig = Arc::make_mut(doc.mesh_rigs.get_mut(&id).unwrap());
    rig.nodes[0].bind = RigLocal::Matrix(IDENTITY);
    rig.nodes[1].bind = RigLocal::Trs {
        translation: [0.2, 0.1, 0.0],
        rotation_xyzw: ID_Q,
        scale: [1.0, 1.0, 1.0],
    };
    rig.motion_amount = 0.0;
    doc.camera.position = [0.0, 0.0, 2.0];
    doc.objects[0].transform.scale = [1.0, 1.0, 4.0];
    let time = SceneTime::at_us(0);
    let stop = AtomicBool::new(false);
    let (_, axes) = project_rig_joint_axes(&doc, time, object, 1, 100, 100, &stop)
        .unwrap()
        .unwrap();
    close(axes[2].unwrap(), [1.0, 0.25]);
    doc.objects[0].transform.translation[2] = 3.0;
    assert!(
        project_rig_joint_axes(&doc, time, object, 1, 100, 100, &stop)
            .unwrap()
            .is_none()
    );
    assert!(
        project_rig_joint_axes(&doc, time, object, 1, 100, 100, &AtomicBool::new(true)).is_err()
    );
}

#[test]
fn exact_static_classification_distinguishes_antipodes_tiny_real_motion_and_dormant_rigs() {
    let (mut doc, id, _) = fixture();
    doc.set_rig_motion_amount(id, 0.0).unwrap();
    offsets(&mut doc, id);
    set(&mut doc, id, 500, ID_Q.map(|v| -v));
    assert!(!doc.has_temporal_content());

    let q = about_z(45.0, 0).rotation_xyzw;
    set(&mut doc, id, 0, q);
    set(&mut doc, id, 500, q.map(|v| -v));
    assert!(!doc.has_temporal_content());
    let time = SceneTime::at_us(400);
    let stop = AtomicBool::new(false);
    let actual = render_scene_rgb_at(&doc, time, 151, 93, &stop).unwrap();
    assert_eq!(
        actual,
        render_scene_rgb_at(&doc, SceneTime::at_ms(1), 151, 93, &stop).unwrap()
    );
    close(
        evaluate_scene(&doc, time).unwrap().mesh_assets[&id].positions[2],
        baked_xy(TIP, 45.0, false),
    );

    let mut real = q;
    real[0] = 1.0e-8; // No angle/dot tolerance may erase real motion.
    set(&mut doc, id, 500, real);
    assert!(doc.has_temporal_content());
    doc.remove_rig_joint_rotation_key(id, 1, 0).unwrap();
    assert!(doc.has_temporal_content()); // Implicit ramp from identity.
    assert_ne!(
        actual,
        render_scene_rgb_at(&doc, SceneTime::at_us(0), 151, 93, &stop).unwrap()
    );

    doc.objects.clear();
    assert!(!doc.has_temporal_content());
    assert!(doc.mesh_rig_rotations.contains_key(&id));
    let unrigged = render_scene_rgb(&doc, 151, 93, &stop).unwrap();
    assert!(unrigged.chunks_exact(3).all(|p| p == doc.background));
    assert!(!evaluate_scene(&doc, time)
        .unwrap()
        .mesh_assets
        .contains_key(&id));
}

#[test]
fn actual_export_preflight_charges_rotation_ramp_but_not_static_antipodes_or_dormant_rigs() {
    let (mut doc, id, _) = fixture();
    doc.duration_ms = 40_000;
    doc.set_rig_motion_amount(id, 0.0).unwrap();
    let q = about_z(60.0, 1000).rotation_xyzw;
    set(&mut doc, id, 1000, q);
    let mut timeline = kadrs::timeline::Timeline::default();
    timeline.base.width = 2;
    timeline.base.height = 2;
    timeline.base.fps = 120;
    timeline.scenes3d.insert(doc.id, doc);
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
    set(doc, id, 0, q.map(|v| -v));
    assert!(error(&timeline).contains("already exists"));
    let doc = timeline.scenes3d.get_mut(&SceneId(1)).unwrap();
    doc.remove_rig_joint_rotation_key(id, 1, 0).unwrap();
    doc.objects.clear();
    assert!(error(&timeline).contains("already exists"));
    assert_eq!(std::fs::read(&path).unwrap(), b"unchanged");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}
