//! Independent scene animation clock, path and geometry tests.

use kadrs::{
    scene3d::{
        SceneCamera, SceneClip, SceneDocument, SceneId, SceneLight, SceneObject, ScenePrimitive,
        SceneTransform,
    },
    scene3d_motion::{
        evaluate_scene, render_scene_rgb_at, SceneAnimation, SceneCameraKey, SceneObjectTrack,
        SceneTime, SceneTransformKey, MAX_SCENE_KEYS, MAX_SCENE_OBJECT_TRACKS,
    },
    scene3d_render::render_scene_rgb,
};
use serde_json::json;
use std::sync::atomic::AtomicBool;

fn transform(x: f32, y_angle: f32, s: f32) -> SceneTransform {
    SceneTransform {
        translation: [x, 0.0, 0.0],
        rotation_deg: [0.0, y_angle, 0.0],
        scale: [s, 1.0, 1.0],
    }
}

fn object(id: u64) -> SceneObject {
    SceneObject {
        id,
        name: format!("Object {id}"),
        primitive: ScenePrimitive::Cube,
        transform: transform(0.0, 0.0, 1.0),
        color: [231, 72, 39],
    }
}

fn camera(position: [f32; 3], target: [f32; 3], fov_y_degrees: f32) -> SceneCamera {
    SceneCamera {
        position,
        target,
        fov_y_degrees,
    }
}

fn fixed() -> SceneDocument {
    SceneDocument {
        mesh_assets: Default::default(),
        mesh_rigs: Default::default(),
        mesh_rig_offsets: Default::default(),
        mesh_rig_rotations: Default::default(),
        mesh_materials: Default::default(),
        id: SceneId(3),
        name: "Measured animation".into(),
        revision: 6,
        duration_ms: 2_000,
        camera: camera([0.0, 0.0, 4.0], [0.0; 3], 90.0),
        light: SceneLight {
            direction: [0.0, 0.0, 1.0],
            intensity: 0.0,
            ambient: 1.0,
        },
        background: [9, 17, 25],
        objects: vec![object(20), object(3)],
        animation: SceneAnimation::default(),
        transparent_background: false,
    }
}

fn key(ms: u64, value: SceneTransform) -> SceneTransformKey {
    SceneTransformKey { ms, value }
}

fn camera_key(ms: u64, value: SceneCamera) -> SceneCameraKey {
    SceneCameraKey { ms, value }
}

fn close(got: f32, expected: f64, tolerance: f64) {
    assert!(
        (f64::from(got) - expected).abs() <= tolerance,
        "{got} vs {expected}"
    );
}

#[test]
fn linear_pose_uses_unwrapped_euler_initial_anchor_exact_keys_and_hold() {
    let mut scene = fixed();
    let camera_start = camera([0.0, 0.0, 6.0], [0.0; 3], 82.0);
    let camera_end = camera([1.0, 0.5, 6.0], [1.0, 0.5, 0.0], 54.0);
    scene.animation.camera = vec![camera_key(0, camera_start), camera_key(800, camera_end)];
    // The animation list is intentionally not in SceneDocument object order.
    scene.animation.objects = vec![
        SceneObjectTrack {
            object_id: 3,
            keys: vec![
                key(0, transform(-1.0, 350.0, 1.0)),
                key(800, transform(3.0, 10.0, 2.0)),
            ],
        },
        SceneObjectTrack {
            object_id: 20,
            keys: vec![
                key(500, transform(2.0, 90.0, 2.0)),
                key(2_000, transform(4.0, 120.0, 3.0)),
            ],
        },
    ];
    scene.validate().unwrap();
    let before = scene.clone();
    let zero = evaluate_scene(&scene, SceneTime::at_ms(0)).unwrap();
    assert_eq!(zero.camera, camera_start);
    assert_eq!(zero.objects[0].transform, scene.objects[0].transform);
    assert_eq!(zero.objects[1].transform, transform(-1.0, 350.0, 1.0));
    assert!(zero.animation.is_empty());
    assert_eq!(
        (zero.name, zero.id, zero.revision, zero.duration_ms),
        (
            scene.name.clone(),
            scene.id,
            scene.revision,
            scene.duration_ms
        )
    );

    let initial = evaluate_scene(&scene, SceneTime::at_ms(250)).unwrap();
    assert_eq!(initial.objects[0].transform, transform(1.0, 45.0, 1.5));
    let middle = evaluate_scene(&scene, SceneTime::at_ms(400)).unwrap();
    assert_eq!(
        middle.objects[1].transform,
        transform(1.0, 180.0, 1.5),
        "not shortest-angle interpolation"
    );
    assert_eq!(
        middle.camera,
        camera([0.5, 0.25, 6.0], [0.5, 0.25, 0.0], 68.0)
    );
    assert_eq!(
        evaluate_scene(&scene, SceneTime::at_ms(500))
            .unwrap()
            .objects[0]
            .transform,
        transform(2.0, 90.0, 2.0)
    );
    let end = evaluate_scene(&scene, SceneTime::at_ms(2_000)).unwrap();
    assert_eq!(end.objects[0].transform, transform(4.0, 120.0, 3.0));
    assert_eq!(end.objects[1].transform, transform(3.0, 10.0, 2.0));
    assert_eq!(end.camera, camera_end);
    assert_eq!(end.light, before.light);
    assert_eq!(end.background, before.background);
    assert!(evaluate_scene(&scene, SceneTime::at_ms(2_001)).is_err());
    assert_eq!(scene, before);
}

#[test]
fn frame_time_preserves_fractional_source_phase_at_24_60_120_and_half_open_placement() {
    let clip = SceneClip {
        id: 12,
        scene_id: SceneId(3),
        start_ms: 517,
        in_ms: 211,
        out_ms: 1_261,
    };
    let mut scene = fixed();
    scene.animation.objects = vec![SceneObjectTrack {
        object_id: 20,
        keys: vec![key(1_000, transform(80.0, 0.0, 1.0))],
    }];
    scene.validate().unwrap();
    for (fps, first, exclusive) in [(24, 12, 38), (60, 31, 94), (120, 62, 188)] {
        assert!(SceneTime::for_clip_frame(&clip, first - 1, fps).is_err());
        assert_eq!(
            SceneTime::for_clip_frame(&clip, first, fps).unwrap(),
            SceneTime::at_ms(211)
        );
        let next = SceneTime::for_clip_frame(&clip, first + 1, fps).unwrap();
        let exact_ms = 211.0 + 1_000.0 / f64::from(fps);
        assert_eq!(next.rounded_ms(), exact_ms.round() as u64);
        let x = evaluate_scene(&scene, next).unwrap().objects[0]
            .transform
            .translation[0];
        close(x, 0.08 * exact_ms, 2e-6);
        let coarse = evaluate_scene(&scene, SceneTime::at_ms(next.rounded_ms()))
            .unwrap()
            .objects[0]
            .transform
            .translation[0];
        assert!(
            (x - coarse).abs() > 0.02,
            "preview value used rounded rather than rational clock"
        );
        assert!(SceneTime::for_clip_frame(&clip, exclusive, fps).is_err());
        assert!(
            SceneTime::for_clip_frame(&clip, exclusive - 1, fps)
                .unwrap()
                .rounded_ms()
                < clip.out_ms
        );
    }
    assert_eq!(
        SceneTime::for_clip_frame(&clip, 34, 60).unwrap(),
        SceneTime::at_ms(261)
    );
    assert_eq!(
        SceneTime::for_clip_frame(&clip, 68, 120).unwrap(),
        SceneTime::at_ms(261)
    );
    let micro = SceneClip {
        start_ms: 1,
        in_ms: 700,
        out_ms: 701,
        ..clip
    };
    assert!(SceneTime::for_clip_frame(&micro, 0, 240).is_err());
    let one_frame = SceneClip {
        start_ms: 2,
        ..micro
    };
    assert_eq!(
        SceneTime::for_clip_frame(&one_frame, 0, 240).unwrap(),
        SceneTime::at_ms(700)
    );
    assert!(SceneTime::for_clip_frame(&one_frame, 1, 240).is_err());
    assert!(SceneTime::for_clip_frame(&clip, 12, 0).is_err());
    assert!(SceneTime::for_clip_frame(&clip, 12, 241).is_err());
    assert!(SceneTime::for_clip_frame(
        &SceneClip {
            start_ms: u64::MAX,
            ..clip
        },
        12,
        24
    )
    .is_err());
    assert_eq!(SceneTime::at_ms(u64::MAX).rounded_ms(), u64::MAX);
}

#[test]
fn camera_path_minimum_is_continuous_including_static_to_first_key_and_precision() {
    let mut scene = fixed();
    scene.camera = camera([0.0; 3], [1.0, 0.049, 0.0], 55.0);
    // Endpoints are both valid, but the path passes 0.049 from the eye.
    let across = camera([0.0; 3], [-2.7, 0.049, 0.0], 75.0);
    scene.animation.camera = vec![camera_key(1_000, across)];
    assert!(scene.camera.validate().is_ok() && across.validate().is_ok());
    let failure = scene.validate().unwrap_err();
    assert!(failure
        .chain()
        .any(|e| e.to_string().contains("passes within 0.05")));

    // Exact documented boundary remains valid when the 0.05 Y coordinate
    // is constant. The X direction changes sign between the authored keys.
    scene.camera.target[1] = 0.05;
    let boundary = camera([0.0; 3], [-1.0, 0.05, 0.0], 75.0);
    scene.animation.camera = vec![camera_key(1_000, boundary)];
    scene.validate().unwrap();
    let sample = evaluate_scene(&scene, SceneTime::at_ms(500))
        .unwrap()
        .camera;
    assert_eq!(sample.target, [0.0, 0.05, 0.0]);
    assert_eq!(sample.fov_y_degrees, 65.0);

    // Time-0 keys override the static pose; there is no phantom move
    // through the unsafe target orientation.
    scene.camera.target = [1.0, 0.0, 0.0];
    scene.animation.camera = vec![
        camera_key(0, camera([0.0; 3], [-1.0, 0.0, 0.0], 60.0)),
        camera_key(1_000, camera([0.0; 3], [-3.0, 0.0, 0.0], 60.0)),
    ];
    scene.validate().unwrap();
    assert_eq!(
        evaluate_scene(&scene, SceneTime::at_ms(500))
            .unwrap()
            .camera
            .target,
        [-2.0, 0.0, 0.0]
    );

    // At large coordinates a nominal 0.05 separation with varying
    // eye/target can be inside the representable error envelope.
    let y0 = 80.0_f32;
    let y1 = 81.0_f32;
    let offset = |y: f32| f32::from_bits(y.to_bits() + 6_554);
    let a = camera([0.0, y0, 0.0], [1.0, offset(y0), 0.0], 60.0);
    let b = camera([0.0, y1, 0.0], [-1.0, offset(y1), 0.0], 60.0);
    scene.animation.camera = vec![camera_key(0, a), camera_key(1_000, b)];
    assert!(scene
        .animation
        .validate(&scene)
        .unwrap_err()
        .chain()
        .any(|e| e.to_string().contains("precision")));
}

#[test]
fn key_order_ids_invalid_values_and_bounded_strict_json_are_rejected() {
    let scene = fixed();
    let transform_key = key(100, transform(0.0, 0.0, 1.0));
    for keys in [
        vec![],
        vec![transform_key.clone(), transform_key.clone()],
        vec![key(101, transform(0.0, 0.0, 1.0)), transform_key.clone()],
        vec![key(2_001, transform(0.0, 0.0, 1.0))],
        vec![key(11, transform(f32::NAN, 1.0, 1.0))],
        vec![key(11, transform(1.0, 1.0, f32::INFINITY))],
    ] {
        let animation = SceneAnimation {
            camera: vec![],
            objects: vec![SceneObjectTrack {
                object_id: 20,
                keys,
            }],
        };
        assert!(animation.validate(&scene).is_err());
    }
    let track = SceneObjectTrack {
        object_id: 20,
        keys: vec![transform_key.clone()],
    };
    assert!(SceneAnimation {
        camera: vec![],
        objects: vec![track.clone(), track.clone()]
    }
    .validate(&scene)
    .is_err());
    assert!(SceneAnimation {
        camera: vec![],
        objects: vec![SceneObjectTrack {
            object_id: 404,
            ..track.clone()
        }]
    }
    .validate(&scene)
    .is_err());
    assert!(SceneAnimation {
        camera: vec![camera_key(0, scene.camera), camera_key(0, scene.camera)],
        objects: vec![]
    }
    .validate(&scene)
    .is_err());
    let valid_key = serde_json::to_value(transform_key).unwrap();
    let valid_track = serde_json::to_value(track).unwrap();
    let valid_camera = serde_json::to_value(camera_key(0, scene.camera)).unwrap();
    for bad in [
        json!({"camera":vec![valid_camera; MAX_SCENE_KEYS + 1],"objects":[]}),
        json!({"camera":[],"objects":vec![valid_track; MAX_SCENE_OBJECT_TRACKS + 1]}),
        json!({"camera":[],"objects":[{"object_id":20,"keys":vec![valid_key; MAX_SCENE_KEYS + 1]}]}),
        json!({"camera":[],"objects":[],"sound":"outside scope"}),
        json!({"objects":[{"object_id":20,"keys":[],"action":"outside scope"}]}),
    ] {
        assert!(serde_json::from_value::<SceneAnimation>(bad).is_err());
    }
    assert!(serde_json::from_str::<SceneAnimation>(r#"{"camera":[],"camera":[]}"#).is_err());
    let legal = SceneAnimation {
        camera: vec![camera_key(2_000, scene.camera)],
        objects: vec![],
    };
    legal.validate(&scene).unwrap();
    let bytes = serde_json::to_vec(&legal).unwrap();
    assert_eq!(
        serde_json::from_slice::<SceneAnimation>(&bytes).unwrap(),
        legal
    );
}

#[test]
fn real_cpu_picture_tracks_animated_geometry_and_matches_static_api() {
    let mut doc = fixed();
    doc.objects.truncate(1);
    let cancel = AtomicBool::new(false);
    let static_pixels = render_scene_rgb(&doc, 81, 81, &cancel).unwrap();
    assert_eq!(
        static_pixels,
        render_scene_rgb_at(&doc, SceneTime::at_ms(750), 81, 81, &cancel).unwrap()
    );
    doc.animation.objects = vec![SceneObjectTrack {
        object_id: 20,
        keys: vec![
            key(0, transform(-0.9, 0.0, 1.0)),
            key(1_000, transform(0.9, 0.0, 1.0)),
        ],
    }];
    doc.validate().unwrap();
    let before = doc.clone();
    let x_coverage = |pixels: &[u8]| {
        let mut sum = 0;
        let mut n = 0;
        for (i, p) in pixels.chunks_exact(3).enumerate() {
            if p != doc.background {
                sum += i % 81;
                n += 1;
            }
        }
        assert!(n > 30);
        sum as f64 / n as f64
    };
    let a = render_scene_rgb_at(&doc, SceneTime::at_ms(0), 81, 81, &cancel).unwrap();
    let b = render_scene_rgb_at(&doc, SceneTime::at_ms(500), 81, 81, &cancel).unwrap();
    let c = render_scene_rgb_at(&doc, SceneTime::at_ms(1_000), 81, 81, &cancel).unwrap();
    assert!(x_coverage(&a) < 33.0 && x_coverage(&c) > 47.0);
    assert_eq!(
        b, static_pixels,
        "midline is the analytically identical static pose"
    );
    assert_eq!(
        c,
        render_scene_rgb_at(&doc, SceneTime::at_ms(2_000), 81, 81, &cancel).unwrap()
    );
    assert_ne!(a, c);
    assert_eq!(doc, before);
    assert!(
        render_scene_rgb_at(&doc, SceneTime::at_ms(400), 81, 81, &AtomicBool::new(true)).is_err()
    );
}
