//! Independent analytic geometry checks for the real CPU image API. Pixel
//! expectations are computed from camera/primitive math, not from internal
//! ray, bounds or transform functions.

use kadrs::{
    scene3d::{
        SceneCamera, SceneDocument, SceneId, SceneLight, SceneObject, ScenePrimitive,
        SceneTransform,
    },
    scene3d_render::render_scene_rgb,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const SIDE: u32 = 81;
const M: usize = SIDE as usize / 2;
const BG: [u8; 3] = [12, 22, 38];
const WARM: [u8; 3] = [218, 66, 27];
const COOL: [u8; 3] = [42, 155, 204];

fn object(id: u64, primitive: ScenePrimitive, color: [u8; 3]) -> SceneObject {
    SceneObject {
        id,
        name: format!("Object {id}"),
        primitive,
        transform: SceneTransform::default(),
        color,
    }
}

fn scene(objects: Vec<SceneObject>) -> SceneDocument {
    SceneDocument {
        mesh_assets: Default::default(),
        mesh_rigs: Default::default(),
        mesh_rig_offsets: Default::default(),
        mesh_rig_rotations: Default::default(),
        mesh_materials: Default::default(),
        id: SceneId(17),
        name: "Analytic scene probe".into(),
        revision: 1,
        duration_ms: 1_000,
        camera: SceneCamera {
            position: [0.0, 0.0, 4.0],
            target: [0.0; 3],
            fov_y_degrees: 90.0,
        },
        light: SceneLight {
            direction: [0.0, 0.0, 1.0],
            intensity: 0.0,
            ambient: 1.0,
        },
        background: BG,
        objects,
        animation: Default::default(),
        transparent_background: false,
    }
}

fn render(doc: &SceneDocument, w: u32, h: u32) -> Vec<u8> {
    let rgb = render_scene_rgb(doc, w, h, &AtomicBool::new(false)).unwrap();
    assert_eq!(rgb.len(), w as usize * h as usize * 3);
    rgb
}

fn at(rgb: &[u8], w: u32, x: usize, y: usize) -> [u8; 3] {
    let off = (y * w as usize + x) * 3;
    rgb[off..off + 3].try_into().unwrap()
}

fn color_scaled(color: [u8; 3], mult: f64) -> [u8; 3] {
    color.map(|c| (f64::from(c) * mult).round().clamp(0.0, 255.0) as u8)
}

#[test]
fn cube_silhouette_has_exact_perspective_in_pixels_and_no_aspect_stretch() {
    let mut doc = scene(vec![object(1, ScenePrimitive::Cube, WARM)]);
    // Looking along -Z at a centered unit cube, its visible front face
    // limits ray slopes to ±0.5/(camera_z−0.5). At vertical FOV 90,
    // horizontal ray slope is pixel distance from center / (height/2),
    // regardless of the viewport width.
    for width in [SIDE, 121] {
        let center_x = width as usize / 2;
        let output = render(&doc, width, SIDE);
        for x in 0..width as usize {
            let slope = x.abs_diff(center_x) as f64 / (f64::from(SIDE) * 0.5);
            let expected = if slope <= 0.5 / 3.5 { WARM } else { BG };
            assert_eq!(
                at(&output, width, x, M),
                expected,
                "square-pixel field at x={x}"
            );
        }
    }

    doc.objects[0].transform.translation[2] = 1.5;
    let near = render(&doc, SIDE, SIDE);
    for x in 0..SIDE as usize {
        let slope = x.abs_diff(M) as f64 / (f64::from(SIDE) * 0.5);
        assert_eq!(at(&near, SIDE, x, M), if slope <= 0.25 { WARM } else { BG });
    }

    // Near clipping cannot reject an object enclosing the camera or
    // crossing the camera plane; rays should hit the actual exit face.
    doc.objects[0].transform.translation = [0.0; 3];
    doc.camera.position = [0.0, 0.0, 0.25];
    doc.camera.target = [0.0, 0.0, -1.0];
    assert!(render(&doc, SIDE, SIDE).chunks_exact(3).all(|p| p == WARM));
}

#[test]
fn nearest_world_depth_wins_except_document_order_for_exact_ties() {
    let mut far = object(1, ScenePrimitive::Cube, COOL);
    far.transform.translation[2] = -1.0;
    far.transform.scale = [2.6, 2.6, 1.0];
    let mut near = object(2, ScenePrimitive::Sphere, WARM);
    near.transform.translation[2] = 0.75;
    near.transform.scale = [1.3; 3];
    let mut doc = scene(vec![far, near]);
    let first = render(&doc, SIDE, SIDE);
    assert_eq!(at(&first, SIDE, M, M), WARM);
    // Axis offset 10/40.5 is outside the foreground sphere's tangent
    // slope r/sqrt(d²−r²)≈.204, but inside the farther cube's .289.
    assert_eq!(at(&first, SIDE, M + 10, M), COOL);
    assert_eq!(at(&first, SIDE, M + 16, M), BG);
    doc.objects.reverse();
    assert_eq!(render(&doc, SIDE, SIDE), first);

    let mut doc = scene(vec![
        object(101, ScenePrimitive::Sphere, WARM),
        object(3, ScenePrimitive::Sphere, COOL),
    ]);
    let first = render(&doc, SIDE, SIDE);
    assert_eq!(at(&first, SIDE, M, M), WARM);
    assert_eq!(render(&doc, SIDE, SIDE), first, "repeat-render determinism");
    doc.objects.reverse();
    assert_eq!(at(&render(&doc, SIDE, SIDE), SIDE, M, M), COOL);
}

#[test]
fn ellipsoid_shades_using_the_implicit_world_gradient_not_forward_scaled_normals() {
    let mut stretched = object(1, ScenePrimitive::Sphere, [160, 110, 63]);
    stretched.transform.scale = [2.0, 1.0, 1.0];
    let mut doc = scene(vec![stretched]);
    doc.light = SceneLight {
        direction: [1.0, 0.0, 1.0],
        ambient: 0.15,
        intensity: 0.70,
    };
    let rgb = render(&doc, SIDE, SIDE);
    let x = M + 8;
    let u = (x - M) as f64 / (f64::from(SIDE) * 0.5);
    // Independent world-space ellipsoid implicit surface:
    // X² + 4Y² + 4Z² = 1. At row center the ray is (u*t,0,4−t).
    let a = u * u + 4.0;
    let t = (32.0 - (32.0_f64.powi(2) - 4.0 * a * 63.0).sqrt()) / (2.0 * a);
    let (gx, gz) = (u * t, 4.0 * (4.0 - t));
    let lambert = (gx + gz) / (2.0_f64.sqrt() * gx.hypot(gz));
    let color = doc.objects[0].color;
    let luma = f64::from(doc.light.ambient) + f64::from(doc.light.intensity) * lambert;
    let expected = color_scaled(color, luma);
    assert_eq!(at(&rgb, SIDE, x, M), expected);
    // This would be measurably wrong if stretching used the forward
    // transformation on normals, which gives a much flatter highlight.
    let bad_x = gx * 4.0;
    let wrong = (bad_x + gz) / (2.0_f64.sqrt() * bad_x.hypot(gz));
    assert_ne!(
        expected,
        color_scaled(
            color,
            f64::from(doc.light.ambient) + f64::from(doc.light.intensity) * wrong
        )
    );

    doc.objects[0].transform.rotation_deg[2] = 90.0;
    let turned = render(&doc, SIDE, SIDE);
    assert_eq!(
        at(&turned, SIDE, x, M),
        BG,
        "rotating ellipsoid moves the narrow axis horizontally"
    );
    assert_ne!(at(&turned, SIDE, M, x), BG, "long axis now lies vertically");
}

#[test]
fn finite_plane_keeps_world_orientation_two_sides_and_xyz_rotation_order() {
    let mut floor = object(5, ScenePrimitive::Plane, [160, 112, 80]);
    floor.transform.scale = [2.0, 5.0, 1.0];
    let mut doc = scene(vec![floor]);
    doc.camera.position = [0.0, 3.0, 0.0];
    doc.light = SceneLight {
        direction: [0.0, 1.0, 0.0],
        intensity: 0.75,
        ambient: 0.25,
    };
    let color = doc.objects[0].color;
    let floor = render(&doc, SIDE, SIDE);
    assert_eq!(at(&floor, SIDE, M, M), color);
    assert_eq!(at(&floor, SIDE, M + 12, M), color);
    assert_eq!(at(&floor, SIDE, M + 15, M), BG);
    assert_eq!(at(&floor, SIDE, M, M + 6), color);
    assert_eq!(at(&floor, SIDE, M, M + 8), BG);
    doc.objects[0].transform.rotation_deg[1] = 90.0;
    let rotated = render(&doc, SIDE, SIDE);
    assert_eq!(at(&rotated, SIDE, M + 12, M), BG);
    assert_eq!(at(&rotated, SIDE, M, M + 12), color);

    doc.light.direction = [0.0, -1.0, 0.0];
    assert_eq!(
        at(&render(&doc, SIDE, SIDE), SIDE, M, M),
        color_scaled(color, 0.25)
    );
    doc.camera.position = [0.0, -3.0, 0.0];
    assert_eq!(at(&render(&doc, SIDE, SIDE), SIDE, M, M), color);

    let mut vertical = object(1, ScenePrimitive::Plane, WARM);
    vertical.transform.scale = [1.6, 1.0, 0.6];
    vertical.transform.rotation_deg = [90.0, 0.0, 90.0];
    let mut doc = scene(vec![vertical]);
    doc.light = SceneLight {
        direction: [0.0, 0.0, 1.0],
        intensity: 0.75,
        ambient: 0.25,
    };
    let picture = render(&doc, SIDE, SIDE);
    // X first sends +Y→+Z; the later Z rotation exchanges the pictured
    // horizontal/vertical widths. Reversing the rotation order makes an
    // edge-on, dark +X/-X oriented plane instead of this rectangle.
    assert_eq!(at(&picture, SIDE, M, M), WARM);
    assert_eq!(at(&picture, SIDE, M, M + 7), WARM);
    assert_eq!(at(&picture, SIDE, M + 5, M), BG);
}

#[test]
fn default_asset_renders_editable_geometry_and_checked_limits_cancel() {
    let mut doc = SceneDocument::default();
    let first = render(&doc, 320, 180);
    let before = doc.clone();
    assert_eq!(render(&doc, 320, 180), first);
    assert_eq!(doc, before);
    let colors: std::collections::BTreeSet<_> =
        first.chunks_exact(3).map(|p| [p[0], p[1], p[2]]).collect();
    assert!(
        colors.contains(&doc.background) && colors.len() > 25,
        "default camera/light should expose multiple shaded faces"
    );
    let cube = doc
        .objects
        .iter_mut()
        .find(|object| object.primitive == ScenePrimitive::Cube)
        .unwrap();
    cube.transform.translation[0] += 1.25;
    cube.transform.rotation_deg[1] += 30.0;
    let changed = render(&doc, 320, 180);
    let changed_px = first
        .chunks_exact(3)
        .zip(changed.chunks_exact(3))
        .filter(|(a, b)| a != b)
        .count();
    assert!(
        changed_px > 750,
        "default object edit must affect actual geometry"
    );

    let cancel = AtomicBool::new(false);
    assert!(render_scene_rgb(&doc, 0, 1, &cancel).is_err());
    assert!(render_scene_rgb(&doc, u32::MAX, u32::MAX, &cancel).is_err());
    assert!(render_scene_rgb(&doc, 3_841, 1, &cancel).is_err());
    assert!(render_scene_rgb(&doc, 3_000, 3_000, &cancel).is_err());
    assert_eq!(render(&scene(vec![]), 1, 1), BG);
    doc.objects[0].transform.scale[0] = 0.0;
    assert!(render_scene_rgb(&doc, SIDE, SIDE, &cancel).is_err());
    doc = before;
    doc.camera.target = doc.camera.position;
    assert!(render_scene_rgb(&doc, SIDE, SIDE, &cancel).is_err());

    let doc = SceneDocument::default();
    let canceled = AtomicBool::new(true);
    assert!(render_scene_rgb(&doc, 320, 180, &canceled)
        .unwrap_err()
        .to_string()
        .contains("canceled"));

    let during = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(3));
            during.store(true, Ordering::Relaxed);
        });
        let result = render_scene_rgb(&doc, 3_840, 2_160, &during);
        assert!(result.unwrap_err().to_string().contains("canceled"));
    });
}
