use kadrs::{
    scene3d::{
        SceneCamera, SceneDocument, SceneId, SceneLight, SceneObject, ScenePrimitive,
        SceneTransform,
    },
    scene3d_render::render_scene_rgb,
    scene_mesh::{MeshTriangle, SceneMesh, SceneMeshId},
};
use std::sync::{atomic::AtomicBool, Arc};
use std::time::Instant;

fn scene() -> SceneDocument {
    let mut scene = SceneDocument::new(SceneId(1), "Mesh oracle".into());
    scene.objects.clear();
    scene.background = [8, 9, 11];
    scene.camera = SceneCamera {
        position: [0.0, 0.0, 4.0],
        target: [0.0, 0.0, 0.0],
        fov_y_degrees: 40.0,
    };
    scene.light = SceneLight {
        direction: [0.0, 0.0, 1.0],
        intensity: 0.0,
        ambient: 1.0,
    };
    scene
}

fn insert(scene: &mut SceneDocument, id: u64, mesh: SceneMesh) {
    scene.mesh_assets.insert(SceneMeshId(id), Arc::new(mesh));
    scene.objects.push(SceneObject {
        id,
        name: format!("Mesh {id}"),
        primitive: ScenePrimitive::Mesh(SceneMeshId(id)),
        transform: SceneTransform::default(),
        color: [255; 3],
    });
}

fn triangle(z: f32, color: [u8; 3], front: bool, both: bool) -> SceneMesh {
    SceneMesh {
        positions: vec![[-1.0, -0.8, z], [1.0, -0.8, z], [0.0, 1.1, z]],
        triangles: vec![MeshTriangle {
            indices: if front { [0, 1, 2] } else { [0, 2, 1] },
            color,
            double_sided: both,
        }],
    }
}

fn pixel(data: &[u8], width: usize, x: usize, y: usize) -> [u8; 3] {
    data[(y * width + x) * 3..][..3].try_into().unwrap()
}

fn middle(scene: &SceneDocument) -> [u8; 3] {
    let rgb = render_scene_rgb(scene, 101, 101, &AtomicBool::new(false)).unwrap();
    pixel(&rgb, 101, 50, 50)
}

#[test]
fn winding_double_sided_light_mesh_tint_and_cross_object_depth_are_real() {
    let mut doc = scene();
    insert(&mut doc, 1, triangle(0.0, [0, 209, 80], true, false));
    insert(&mut doc, 2, triangle(0.7, [200, 80, 40], false, false));
    doc.objects[1].color = [128, 255, 255];
    // Single-sided back face is hidden even though it is closer.
    assert_eq!(middle(&doc), [0, 209, 80]);

    Arc::make_mut(doc.mesh_assets.get_mut(&SceneMeshId(2)).unwrap()).triangles[0].double_sided =
        true;
    doc.light.ambient = 0.1;
    doc.light.intensity = 0.5;
    // The visible side faces the light; using the unflipped back normal
    // would result in ambient-only [10, 8, 4].
    assert_eq!(middle(&doc), [60, 48, 24]);

    doc.objects.push(SceneObject {
        id: 3,
        name: "Analytic occluder".into(),
        primitive: ScenePrimitive::Sphere,
        transform: SceneTransform {
            translation: [0.0, 0.0, 1.4],
            ..SceneTransform::default()
        },
        color: [12, 16, 128],
    });
    doc.light.ambient = 1.0;
    doc.light.intensity = 0.0;
    assert_eq!(middle(&doc), [12, 16, 128]);
    doc.objects[2].transform.translation[2] = -1.4;
    assert_eq!(middle(&doc), [100, 80, 40]);

    // A red triangle less than the existing near distance from the
    // camera is not an opaque fallback in front of the visible mesh.
    insert(
        &mut doc,
        4,
        triangle(3.999_999_5, [255, 10, 10], true, false),
    );
    assert_eq!(middle(&doc), [100, 80, 40]);
}

#[test]
fn lighting_uses_the_inverse_transpose_for_nonuniform_rotated_mesh() {
    let mut doc = scene();
    insert(
        &mut doc,
        1,
        SceneMesh {
            positions: vec![[-1.0, -1.0, -1.0], [1.0, -1.0, 1.0], [0.0, 1.0, 0.0]],
            triangles: vec![MeshTriangle {
                indices: [0, 1, 2],
                color: [255, 180, 100],
                double_sided: false,
            }],
        },
    );
    doc.objects[0].transform = SceneTransform {
        translation: [0.0; 3],
        rotation_deg: [0.0, 0.0, 90.0],
        scale: [0.5, 1.4, 2.0],
    };
    // Local (-1,0,1), inverse scale gives (-2,0,0.5), then
    // active Z90° gives (0,-2,0.5): exactly parallel to the light.
    doc.light.direction = [0.0, -4.0, 1.0];
    doc.light.intensity = 0.7;
    doc.light.ambient = 0.1;
    assert_eq!(middle(&doc), [204, 144, 80]);
}

#[test]
fn shared_edges_have_no_cracks_and_equal_depth_uses_source_face_order() {
    let mut doc = scene();
    insert(
        &mut doc,
        1,
        SceneMesh {
            positions: vec![
                [-1.0, -1.0, 0.0],
                [1.0, -1.0, 0.0],
                [1.0, 1.0, 0.0],
                [-1.0, 1.0, 0.0],
            ],
            triangles: vec![
                MeshTriangle {
                    indices: [0, 1, 2],
                    color: [240, 40, 35],
                    double_sided: false,
                },
                MeshTriangle {
                    indices: [0, 2, 3],
                    color: [39, 170, 45],
                    double_sided: false,
                },
            ],
        },
    );
    let rgb = render_scene_rgb(&doc, 121, 121, &AtomicBool::new(false)).unwrap();
    for x in 31..90 {
        assert_ne!(
            pixel(&rgb, 121, x, 120 - x),
            doc.background,
            "crack at x={x}"
        );
    }
    assert_eq!(pixel(&rgb, 121, 60, 60), [240, 40, 35]);

    // More than one leaf. All triangles physically overlap at equal depth
    // while their centres choose different BVH branches. Keep source #0.
    let mut mesh = SceneMesh {
        positions: vec![],
        triangles: vec![],
    };
    for i in 0..16 {
        let start = mesh.positions.len() as u32;
        let x = (7 - i) as f32 * 0.013;
        mesh.positions
            .extend([[x - 1.0, -0.8, 0.0], [x + 1.0, -0.8, 0.0], [x, 1.1, 0.0]]);
        mesh.triangles.push(MeshTriangle {
            indices: [start, start + 1, start + 2],
            color: if i == 0 {
                [225, 21, 37]
            } else {
                [16, 200, i as u8]
            },
            double_sided: false,
        });
    }
    // Use identical rational origin-to-plane depth for all ray hits.
    doc.mesh_assets.insert(SceneMeshId(1), Arc::new(mesh));
    no_cracks_and_deterministic(&doc);
}

fn no_cracks_and_deterministic(doc: &SceneDocument) {
    let cancel = AtomicBool::new(false);
    let initial = render_scene_rgb(doc, 101, 101, &cancel).unwrap();
    assert_eq!(pixel(&initial, 101, 50, 50), [225, 21, 37]);
    // The true constant-plane depth tie is resolved by source face #0
    // across different median leaves, not traversal order.
    assert_eq!(render_scene_rgb(doc, 101, 101, &cancel).unwrap(), initial);
}

fn grid(side: u32) -> SceneMesh {
    let mut positions = Vec::new();
    for y in 0..=side {
        for x in 0..=side {
            positions.push([
                x as f32 / side as f32 * 2.0 - 1.0,
                y as f32 / side as f32 * 2.0 - 1.0,
                0.02 * ((x + 3 * y) % 4) as f32,
            ]);
        }
    }
    let mut triangles = Vec::new();
    for y in 0..side {
        for x in 0..side {
            let a = y * (side + 1) + x;
            let b = a + 1;
            let c = a + side + 1;
            let d = c + 1;
            triangles.push(MeshTriangle {
                indices: [a, b, d],
                color: [207, 109, 48],
                double_sided: false,
            });
            triangles.push(MeshTriangle {
                indices: [a, d, c],
                color: [195, 98, 39],
                double_sided: false,
            });
        }
    }
    SceneMesh {
        positions,
        triangles,
    }
}

#[test]
fn wide_instance_work_and_preset_cancellation_fail_before_raster() {
    let mut doc = scene();
    insert(&mut doc, 1, grid(32)); // 1089 points, 2048 triangles.
    for id in 2..=16 {
        let mut object = doc.objects[0].clone();
        object.id = id;
        object.name = format!("Instance {id}");
        doc.objects.push(object);
    }
    doc.validate().unwrap();
    let error = render_scene_rgb(&doc, 1920, 1080, &AtomicBool::new(false)).unwrap_err();
    assert!(error.to_string().contains("weighted visits"), "{error:#}");
    let error = render_scene_rgb(&doc, 101, 101, &AtomicBool::new(true)).unwrap_err();
    assert!(error.to_string().contains("canceled"), "{error:#}");
}

#[test]
#[ignore = "opt-in CPU mesh frame profiling, not an absolute CI timing gate"]
fn bench_one_2048_triangle_mesh_at_consumer_canvas_sizes() {
    let mut doc = scene();
    insert(&mut doc, 1, grid(32));
    let cancel = AtomicBool::new(false);
    for (width, height) in [(384, 216), (960, 540), (2560, 1440)] {
        let mut times = Vec::new();
        let mut byte_count = 0;
        for _ in 0..5 {
            let start = Instant::now();
            let rgb = render_scene_rgb(&doc, width, height, &cancel).unwrap();
            times.push(start.elapsed());
            byte_count = rgb.len();
        }
        times.sort();
        eprintln!(
            "{width}x{height}: median {:?}, max {:?}, {} RGB bytes",
            times[2], times[4], byte_count
        );
    }
}
