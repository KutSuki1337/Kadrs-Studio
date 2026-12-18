use kadrs::{
    scene3d::{SceneCamera, SceneDocument, SceneId, SceneLight},
    scene3d_motion::{evaluate_scene, render_scene_rgb_at, SceneTime},
    scene3d_render::render_scene_rgb,
    scene_material::{SceneBaseColor, SceneMaterial},
    scene_mesh::{MeshTriangle, SceneMesh},
    scene_rig::{
        RigChannel, RigInfluence, RigInterpolation, RigJoint, RigKey, RigLocal, RigNode,
        RigProperty, SceneRig,
    },
};
use std::sync::{atomic::AtomicBool, Arc};

const IDENTITY: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];
const VERTICES: [[f32; 3]; 3] = [[-1.35, -0.75, 0.2], [1.2, -0.65, -0.75], [-0.38, 1.15, 0.7]];
const UV: [[f32; 2]; 3] = [[0.07, 0.91], [0.92, 0.77], [0.36, 0.04]];
const FLAT: [u8; 3] = [43, 61, 105];
const PALETTE: [[u8; 3]; 12] = [
    [190, 33, 72],
    [24, 156, 58],
    [14, 53, 201],
    [208, 155, 24],
    [100, 19, 201],
    [24, 167, 193],
    [194, 77, 29],
    [80, 90, 214],
    [52, 179, 90],
    [211, 36, 145],
    [65, 92, 143],
    [64, 128, 192],
];

fn empty_scene() -> SceneDocument {
    let mut scene = SceneDocument::new(SceneId(1), "Original UV raster chart".into());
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
    scene.background = [8, 15, 22];
    scene
}

fn triangle(indices: [u32; 3], color: [u8; 3]) -> MeshTriangle {
    MeshTriangle {
        indices,
        color,
        double_sided: true,
    }
}

fn one_triangle() -> SceneMesh {
    SceneMesh {
        positions: VERTICES.to_vec(),
        triangles: vec![triangle([0, 1, 2], FLAT)],
    }
}

fn material(uv: Vec<[[f32; 2]; 3]>, percent: u16) -> SceneMaterial {
    SceneMaterial {
        base_color: Arc::new(SceneBaseColor {
            width: 4,
            height: 3,
            rgb: PALETTE.into_iter().flatten().collect(),
            triangle_uv: uv,
        }),
        gain_percent: percent,
    }
}

fn chart(near_winding: bool) -> (SceneMesh, SceneMaterial) {
    // Farther face projects onto the same rays but samples a solid corner.
    // Additional valid hidden faces force sorted BVH leaves: the closest
    // sampled UVs must follow original face index, not its BVH slot.
    let mut mesh = SceneMesh {
        positions: VERTICES
            .iter()
            .map(|&[x, y, z]| [x * 1.25, y * 1.25, (z - 4.0) * 1.25 + 4.0])
            .collect(),
        triangles: vec![triangle([0, 1, 2], [79, 6, 28])],
    };
    mesh.positions.extend(VERTICES);
    let mut uvs = vec![[[0.0, 0.0]; 3]];
    if near_winding {
        mesh.triangles.push(triangle([3, 5, 4], FLAT));
        uvs.push([UV[0], UV[2], UV[1]]);
    } else {
        mesh.triangles.push(triangle([3, 4, 5], FLAT));
        uvs.push(UV);
    }
    for k in 0..5 {
        let v = mesh.positions.len() as u32;
        let x = 20.0 + k as f32 * 2.0;
        mesh.positions
            .extend([[x, 0.0, 0.0], [x + 1.0, 0.0, 0.0], [x, 1.0, 0.0]]);
        mesh.triangles.push(triangle([v, v + 1, v + 2], [99, 8, 7]));
        uvs.push([[1.0, 1.0]; 3]);
    }
    (mesh, material(uvs, 100))
}

fn pixel(packed: &[u8], w: u32, x: u32, y: u32) -> [u8; 3] {
    let i = (3 * (y * w + x)) as usize;
    packed[i..i + 3].try_into().unwrap()
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a.into_iter().zip(b).map(|(x, y)| x * y).sum()
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|i| a[i] - b[i])
}

fn independent_uv(x: u32, y: u32, w: u32, h: u32) -> Option<([f64; 2], [f64; 2])> {
    let position = [0.0, 0.0, 4.0];
    let [a, b, c] = VERTICES.map(|p| p.map(f64::from));
    let ab = sub(b, a);
    let ac = sub(c, a);
    let normal = [
        ab[1] * ac[2] - ab[2] * ac[1],
        ab[2] * ac[0] - ab[0] * ac[2],
        ab[0] * ac[1] - ab[1] * ac[0],
    ];
    let half_h = 20.0_f64.to_radians().tan();
    let half_w = half_h * f64::from(w) / f64::from(h);
    let ray = [
        ((f64::from(x) + 0.5) / f64::from(w) * 2.0 - 1.0) * half_w,
        (1.0 - (f64::from(y) + 0.5) / f64::from(h) * 2.0) * half_h,
        -1.0,
    ];
    // Analytic ray/plane and a Gram solve in the actual 3D plane. Independent
    // from the production sheared-edge algorithm and 2D screen interpolation.
    let t = dot(sub(a, position), normal) / dot(ray, normal);
    if t <= 0.0 {
        return None;
    }
    let at = sub(std::array::from_fn(|i| position[i] + ray[i] * t), a);
    let aa = dot(ab, ab);
    let cc = dot(ac, ac);
    let ac2 = dot(ab, ac);
    let denominator = aa * cc - ac2 * ac2;
    let u = (cc * dot(at, ab) - ac2 * dot(at, ac)) / denominator;
    let v = (aa * dot(at, ac) - ac2 * dot(at, ab)) / denominator;
    let weights = [1.0 - u - v, u, v];
    if weights.iter().any(|&a| a < 0.025) {
        return None;
    }
    let coord: [f64; 2] = std::array::from_fn(|k| {
        weights
            .into_iter()
            .zip(UV)
            .map(|(weight, uv)| weight * f64::from(uv[k]))
            .sum()
    });

    // Also derive the known wrong affine texture sample for this pixel, so
    // the chart proves a meaningful number of perspective-sensitive sites.
    let screen = [a, b, c].map(|p| [p[0] / (4.0 - p[2]), p[1] / (4.0 - p[2])]);
    let dx = [screen[1][0] - screen[0][0], screen[2][0] - screen[0][0]];
    let dy = [screen[1][1] - screen[0][1], screen[2][1] - screen[0][1]];
    let delta = [ray[0] - screen[0][0], ray[1] - screen[0][1]];
    let det = dx[0] * dy[1] - dx[1] * dy[0];
    let u = (dy[1] * delta[0] - dx[1] * delta[1]) / det;
    let v = (dx[0] * delta[1] - dy[0] * delta[0]) / det;
    let affine = std::array::from_fn(|k| {
        (1.0 - u - v) * f64::from(UV[0][k]) + u * f64::from(UV[1][k]) + v * f64::from(UV[2][k])
    });
    Some((coord, affine))
}

fn texel([u, v]: [f64; 2]) -> (usize, [u8; 3]) {
    let i = ((v * 3.0).floor() as usize).min(2) * 4 + ((u * 4.0).floor() as usize).min(3);
    (i, PALETTE[i])
}

#[test]
fn slanted_nearest_lookup_is_perspective_correct_with_original_face_order_and_depth() {
    let (w, h) = (233, 151);
    let stop = AtomicBool::new(false);
    for winding in [false, true] {
        let mut scene = empty_scene();
        let (mesh, base) = chart(winding);
        let (id, _) = scene
            .insert_mesh_with_material(mesh, None, Some(base), "Perspective chart")
            .unwrap();
        let textured = render_scene_rgb(&scene, w, h, &stop).unwrap();
        assert_eq!(
            textured,
            render_scene_rgb_at(&scene, SceneTime::at_ms(100), w, h, &stop).unwrap()
        );
        scene.mesh_materials.remove(&id);
        let flat = render_scene_rgb(&scene, w, h, &stop).unwrap();
        let mut cells = [false; 12];
        let mut samples = 0;
        let mut nonaffine = 0;
        for y in 0..h {
            for x in 0..w {
                let Some((uv, wrong)) = independent_uv(x, y, w, h) else {
                    continue;
                };
                let (i, rgb) = texel(uv);
                assert_eq!(
                    pixel(&textured, w, x, y),
                    rgb,
                    "{x},{y} {uv:?}, reversed={winding}"
                );
                assert_eq!(pixel(&flat, w, x, y), FLAT, "original face RGB changed");
                cells[i] = true;
                samples += 1;
                nonaffine += usize::from(rgb != texel(wrong).1);
            }
        }
        assert!(
            samples > 2900 && nonaffine > 150 && cells.into_iter().filter(|v| *v).count() >= 6,
            "samples={samples} nonaffine={nonaffine} cells={cells:?}"
        );
        assert_eq!(pixel(&textured, w, 0, 0), scene.background);
        assert_eq!(pixel(&flat, w, 0, 0), scene.background);
    }
}

#[test]
fn nearest_exact_clamp_texel_boundaries_and_linear_channel_gain() {
    let mut scene = empty_scene();
    let mesh = one_triangle();
    let (id, _) = scene
        .insert_mesh_with_material(
            mesh,
            None,
            Some(material(vec![[[1.0, 1.0]; 3]], 100)),
            "Gain chart",
        )
        .unwrap();
    let original = scene.clone();
    let stop = AtomicBool::new(false);
    let draw = |doc: &SceneDocument| {
        let rgb = render_scene_rgb(doc, 101, 81, &stop).unwrap();
        let color = pixel(&rgb, 101, 50, 40);
        let found = rgb.chunks_exact(3).filter(|p| *p != doc.background).count();
        assert!(found > 500);
        assert!(rgb
            .chunks_exact(3)
            .all(|p| p == doc.background || p == color));
        color
    };
    assert_eq!(draw(&scene), [64, 128, 192]);
    for (percent, rgb) in [
        (50, [44, 92, 140]),
        (200, [90, 176, 255]),
        (0, [0, 0, 0]),
        (100, [64, 128, 192]),
    ] {
        assert!(scene.set_mesh_material_gain(id, percent).unwrap());
        assert_eq!(draw(&scene), rgb);
        assert!(Arc::ptr_eq(
            &original.mesh_materials[&id].base_color,
            &scene.mesh_materials[&id].base_color
        ));
    }
    assert!(!scene.set_mesh_material_gain(id, 100).unwrap());
    assert_eq!(draw(&original), [64, 128, 192]);
    for (exact, cell) in [
        ([0.0, 0.0], 0),
        ([0.5, 0.5], 6),
        ([1.0, 0.0], 3),
        ([0.0, 1.0], 8),
    ] {
        scene
            .mesh_materials
            .insert(id, Arc::new(material(vec![[exact; 3]], 100)));
        assert_eq!(draw(&scene), PALETTE[cell]);
    }
    scene.mesh_materials.remove(&id);
    assert_eq!(draw(&scene), FLAT);
}

#[test]
fn skin_keeps_face_uv_arc_and_dormant_source_is_not_rasterized() {
    let mut scene = empty_scene();
    let mesh = one_triangle();
    let rig = SceneRig {
        nodes: vec![RigNode {
            parent: None,
            bind: RigLocal::Matrix(IDENTITY),
        }],
        joints: vec![RigJoint {
            node: 0,
            inverse_bind: IDENTITY,
        }],
        influences: vec![
            RigInfluence {
                joints: [0; 4],
                weights: [1.0, 0.0, 0.0, 0.0]
            };
            3
        ],
        animation: vec![RigChannel {
            node: 0,
            target: RigProperty::Translation,
            interpolation: RigInterpolation::Linear,
            keys: vec![
                RigKey {
                    time_us: 0,
                    value: [0.0; 4],
                },
                RigKey {
                    time_us: 500_000,
                    value: [0.5, 0.0, 0.0, 0.0],
                },
            ],
        }],
        motion_amount: 1.0,
    };
    // Imported animation channels require TRS on the target.
    let mut rig = rig;
    rig.nodes[0].bind = RigLocal::Trs {
        translation: [0.0; 3],
        rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
        scale: [1.0; 3],
    };
    let (id, _) = scene
        .insert_mesh_with_material(
            mesh.clone(),
            Some(rig),
            Some(material(vec![UV], 135)),
            "Skinned chart",
        )
        .unwrap();
    assert!(scene.has_temporal_content());
    let time = SceneTime::at_ms(250);
    let stop = AtomicBool::new(false);
    let posed = evaluate_scene(&scene, time).unwrap();
    assert!(Arc::ptr_eq(
        &posed.mesh_materials[&id],
        &scene.mesh_materials[&id]
    ));
    let mut baked = scene.clone();
    baked.mesh_rigs.clear();
    Arc::make_mut(baked.mesh_assets.get_mut(&id).unwrap())
        .positions
        .iter_mut()
        .for_each(|p| p[0] += 0.25);
    let real = render_scene_rgb_at(&scene, time, 233, 151, &stop).unwrap();
    assert_eq!(real, render_scene_rgb(&baked, 233, 151, &stop).unwrap());
    assert_ne!(
        real,
        render_scene_rgb_at(&scene, SceneTime::at_ms(0), 233, 151, &stop).unwrap()
    );
    assert_eq!(posed.mesh_assets[&id].triangles, mesh.triangles);
    assert!(render_scene_rgb(&scene, 233, 151, &stop).is_err());
    scene.objects.clear();
    assert!(!scene.has_temporal_content());
    assert!(scene.mesh_materials.contains_key(&id));
    assert!(!evaluate_scene(&scene, time)
        .unwrap()
        .mesh_materials
        .contains_key(&id));
    let k = render_scene_rgb_at(&scene, time, 233, 151, &stop).unwrap();
    assert_eq!(k, render_scene_rgb(&scene, 233, 151, &stop).unwrap());
    assert!(k.chunks_exact(3).all(|p| p == scene.background));
    assert!(render_scene_rgb_at(&scene, time, 233, 151, &AtomicBool::new(true)).is_err());
}

#[test]
fn illegal_material_or_foreign_asset_never_renders_flat_as_fallback() {
    let mut scene = empty_scene();
    let (id, _) = scene.insert_mesh(one_triangle(), "Bad UV chart").unwrap();
    scene
        .mesh_materials
        .insert(id, Arc::new(material(vec![[[f32::NAN, 0.0]; 3]], 100)));
    let stop = AtomicBool::new(false);
    assert!(render_scene_rgb(&scene, 233, 151, &stop).is_err());
    scene.mesh_materials.clear();
    scene.mesh_materials.insert(
        kadrs::scene_mesh::SceneMeshId(id.0 + 1),
        Arc::new(material(vec![UV], 100)),
    );
    assert!(render_scene_rgb(&scene, 233, 151, &stop).is_err());
}

#[test]
#[ignore = "opt-in Linux CPU raster timing, no encoder, no GPU"]
fn interleaved_actual_material_raster_timing() {
    use std::{
        hint::black_box,
        time::{Duration, Instant},
    };
    let mut textured = empty_scene();
    let (mesh, mut base) = chart(false);
    base.gain_percent = 145;
    let (id, _) = textured
        .insert_mesh_with_material(mesh, None, Some(base), "Slanted timing chart")
        .unwrap();
    let mut flat = textured.clone();
    flat.mesh_materials.remove(&id);
    let stop = AtomicBool::new(false);
    let mut samples = [Vec::<Duration>::new(), Vec::new()];
    let resolution = (480, 270);
    for i in 0..29 {
        for j in [i % 2, (i + 1) % 2] {
            let scene = [&flat, &textured][j];
            let begin = Instant::now();
            let rendered = render_scene_rgb(scene, resolution.0, resolution.1, &stop).unwrap();
            let elapsed = begin.elapsed();
            black_box(rendered);
            if i >= 4 {
                samples[j].push(elapsed);
            }
        }
    }
    for (label, values) in ["flat", "textured+145%gain"].into_iter().zip(&mut samples) {
        values.sort_unstable();
        let n = values.len();
        eprintln!(
            "{label} {:?} n={n}: p50={:.3}ms p95={:.3}ms max={:.3}ms (actual CPU raster)",
            resolution,
            values[n.div_ceil(2) - 1].as_secs_f64() * 1000.0,
            values[(95 * n).div_ceil(100) - 1].as_secs_f64() * 1000.0,
            values[n - 1].as_secs_f64() * 1000.0
        );
    }
}
