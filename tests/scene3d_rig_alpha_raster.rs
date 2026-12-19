// Procedural GLB + embedded RGB8 chart. Expected pixels come from the
// authored joint weights and planar geometry, not an extracted matte.
use kadrs::{
    glb_import::{import_scene_glb, ImportedSceneGlb},
    scene3d::{SceneCamera, SceneClip, SceneDocument, SceneId, SceneLight},
    scene3d_motion::{render_scene_rgb_at, render_scene_rgba_at, SceneTime},
    scene3d_render::render_scene_rgba,
};
use serde_json::{json, Value};
use std::{fs, sync::atomic::AtomicBool};
use tempfile::tempdir;

const W: u32 = 137;
const H: u32 = 101;
const TEXELS: [[u8; 3]; 4] = [[230, 57, 38], [71, 209, 94], [33, 84, 219], [168, 95, 190]];
const UV: [[f32; 2]; 3] = [[0.10, 0.20], [0.92, 0.18], [0.39, 0.86]];

struct Glb {
    doc: Value,
    buffer: Vec<u8>,
}

impl Glb {
    fn new(alpha_mode: &str) -> Self {
        Self {
            doc: json!({
                "asset":{"version":"2.0"},"scene":0,"scenes":[{"nodes":[0,1]}],
                "nodes":[{"mesh":0,"skin":0},{"children":[2]},{}],
                "skins":[{"skeleton":1,"joints":[1,2]}],
                "buffers":[{"byteLength":0}],"bufferViews":[],"accessors":[],
                "materials":[{"alphaMode":alpha_mode,"doubleSided":true,
                    "pbrMetallicRoughness":{"baseColorFactor":[1,1,1,1],"baseColorTexture":{"index":0}}}],
                "textures":[{"source":0,"sampler":0}],
                "samplers":[{"magFilter":9728,"minFilter":9728,"wrapS":33071,"wrapT":33071}],
                "images":[{"mimeType":"image/png"}]
            }),
            buffer: Vec::new(),
        }
    }

    fn view(&mut self, data: &[u8], target: Option<u32>) -> usize {
        let offset = self.buffer.len().next_multiple_of(4);
        self.buffer.resize(offset, 0);
        self.buffer.extend(data);
        let views = self.doc["bufferViews"].as_array_mut().unwrap();
        let index = views.len();
        let mut view = json!({"buffer":0,"byteOffset":offset,"byteLength":data.len()});
        if let Some(target) = target {
            view["target"] = json!(target);
        }
        views.push(view);
        index
    }

    fn accessor(
        &mut self,
        data: &[u8],
        kind: &str,
        component: u32,
        count: usize,
        target: Option<u32>,
    ) -> usize {
        let view = self.view(data, target);
        let accessors = self.doc["accessors"].as_array_mut().unwrap();
        let index = accessors.len();
        accessors
            .push(json!({"bufferView":view,"type":kind,"componentType":component,"count":count}));
        index
    }

    fn floats<const N: usize>(
        &mut self,
        values: &[[f32; N]],
        kind: &str,
        target: Option<u32>,
    ) -> usize {
        self.accessor(
            &values
                .iter()
                .flatten()
                .flat_map(|x| x.to_le_bytes())
                .collect::<Vec<_>>(),
            kind,
            5126,
            values.len(),
            target,
        )
    }

    fn finish(mut self) -> Vec<u8> {
        self.buffer.resize(self.buffer.len().next_multiple_of(4), 0);
        self.doc["buffers"][0]["byteLength"] = json!(self.buffer.len());
        let mut json = serde_json::to_vec(&self.doc).unwrap();
        json.resize(json.len().next_multiple_of(4), b' ');
        let mut glb = Vec::new();
        glb.extend(b"glTF");
        glb.extend(2u32.to_le_bytes());
        glb.extend(((28 + json.len() + self.buffer.len()) as u32).to_le_bytes());
        glb.extend((json.len() as u32).to_le_bytes());
        glb.extend(b"JSON");
        glb.extend(json);
        glb.extend((self.buffer.len() as u32).to_le_bytes());
        glb.extend(b"BIN\0");
        glb.extend(self.buffer);
        glb
    }
}

fn original_glb(alpha_mode: &str) -> Vec<u8> {
    let mut f = Glb::new(alpha_mode);
    let pos = f.floats(
        &[[-1.0, -1.0, 0.0], [1.0, -1.0, 0.0], [0.0, 1.25, 0.0]],
        "VEC3",
        Some(34962),
    );
    f.doc["accessors"][pos]["min"] = json!([-1.0, -1.0, 0.0]);
    f.doc["accessors"][pos]["max"] = json!([1.0, 1.25, 0.0]);
    let uv = f.floats(&UV, "VEC2", Some(34962));
    let joints = f.accessor(
        &[0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0],
        "VEC4",
        5121,
        3,
        Some(34962),
    );
    let weights = f.floats(
        &[
            [1.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0],
            [0.25, 0.75, 0.0, 0.0],
        ],
        "VEC4",
        Some(34962),
    );
    let indices = f.accessor(&[0, 1, 2], "SCALAR", 5121, 3, Some(34963));
    f.doc["meshes"] = json!([{"primitives":[{"attributes":{
        "POSITION":pos, "TEXCOORD_0":uv, "JOINTS_0":joints, "WEIGHTS_0":weights
    },"indices":indices,"material":0}]}]);

    let times = f.floats(&[[0.0163], [0.0164]], "SCALAR", None);
    f.doc["accessors"][times]["min"] = json!([0.0163]);
    f.doc["accessors"][times]["max"] = json!([0.0164]);
    let translations = f.floats(&[[0.0, 0.0, 0.0], [3.0, 0.0, 0.0]], "VEC3", None);
    f.doc["animations"] = json!([{
        "channels":[{"sampler":0,"target":{"node":2,"path":"translation"}}],
        "samplers":[{"input":times,"output":translations,"interpolation":"LINEAR"}]
    }]);

    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, 2, 2);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    {
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&TEXELS.concat()).unwrap();
    }
    let png_view = f.view(&png, None);
    f.doc["images"][0]["bufferView"] = json!(png_view);
    f.finish()
}

fn imported(alpha_mode: &str, cancel: &AtomicBool) -> anyhow::Result<ImportedSceneGlb> {
    let dir = tempdir().unwrap();
    let path = dir.path().join("original-local-rig.glb");
    let bytes = original_glb(alpha_mode);
    fs::write(&path, &bytes).unwrap();
    let result = import_scene_glb(&path, cancel);
    assert_eq!(fs::read(path).unwrap(), bytes);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    result
}

fn check_pixels(rgba: &[u8], opaque: &[u8], tip_x: f64) {
    assert_eq!(rgba.len(), (W * H * 4) as usize);
    assert_eq!(opaque.len(), (W * H * 3) as usize);
    let mut visible = [0; 4];
    let mut misses = 0;
    let mut uncertain = 0;
    for y in 0..H {
        for x in 0..W {
            // Fixed-depth camera-facing plane, 90-degree vertical FoV.
            let wx = (f64::from(x) - 68.0) * (8.0 / 101.0);
            let wy = (50.0 - f64::from(y)) * (8.0 / 101.0);
            // Row first gives the tip barycentric weight. Solve right then
            // left from the independent linear system; only tip X moves.
            let c = (wy + 1.0) / 2.25;
            let b = (wx + 1.0 - (tip_x + 1.0) * c) * 0.5;
            let a = 1.0 - b - c;
            let at = (y * W + x) as usize;
            let p = &rgba[4 * at..][..4];
            let q = &opaque[3 * at..][..3];
            if [a, b, c].into_iter().any(|k| k.abs() < 1e-6) {
                uncertain += 1;
                continue;
            }
            if [a, b, c].into_iter().any(|k| k < 0.0) {
                assert_eq!(p, &[0; 4], "{x},{y}, tip={tip_x}");
                assert_eq!(q, &TEXELS[0], "{x},{y}, tip={tip_x}");
                misses += 1;
                continue;
            }
            let texel_axis = |i| {
                [a, b, c]
                    .into_iter()
                    .zip(UV)
                    .map(|(k, uv)| k * f64::from(uv[i]))
                    .sum::<f64>()
            };
            let u = texel_axis(0);
            let v = texel_axis(1);
            // Do not impose an arbitrary tie rule exactly on a texel seam.
            if (u - 0.5).abs() < 1e-6 || (v - 0.5).abs() < 1e-6 {
                uncertain += 1;
                continue;
            }
            let texel = usize::from(v >= 0.5) * 2 + usize::from(u >= 0.5);
            assert_eq!(p[..3], TEXELS[texel], "{x},{y}, tip={tip_x}");
            assert_eq!(p[3], 255, "{x},{y}, tip={tip_x}");
            assert_eq!(q, &TEXELS[texel], "{x},{y}, tip={tip_x}");
            visible[texel] += 1;
        }
    }
    assert!(
        visible.iter().all(|count| *count > 5),
        "tip={tip_x}, hits={visible:?}"
    );
    assert!(misses > 13_000);
    assert!(uncertain < 12);
}

#[test]
fn exact_submillisecond_weighted_glb_and_embedded_rgb8_reach_rgba() -> anyhow::Result<()> {
    let cancel = AtomicBool::new(false);
    let ImportedSceneGlb {
        mesh,
        rig,
        material,
    } = imported("OPAQUE", &cancel)?;
    let rig = rig.expect("physical fixture contains a skin");
    assert_eq!(rig.influences[2].weights, [0.25, 0.75, 0.0, 0.0]);
    assert_eq!(
        rig.animation[0]
            .keys
            .iter()
            .map(|key| key.time_us)
            .collect::<Vec<_>>(),
        [16_300, 16_400]
    );
    assert_eq!(material.as_ref().unwrap().base_color.rgb, TEXELS.concat());
    let mut doc = SceneDocument::new(SceneId(1), "Weighted RGB chart".into());
    doc.duration_ms = 300;
    doc.objects.clear();
    doc.background = TEXELS[0]; // One occupied texel exactly matches the opaque background.
    doc.camera = SceneCamera {
        position: [0.0, 0.0, 4.0],
        target: [0.0; 3],
        fov_y_degrees: 90.0,
    };
    doc.light = SceneLight {
        direction: [0.0, 0.0, 1.0],
        intensity: 0.0,
        ambient: 1.0,
    };
    let (mesh_id, object_id) =
        doc.insert_mesh_with_material(mesh, Some(rig), material, "Imported chart")?;
    let opaque = doc.clone();
    doc.transparent_background = true;
    doc.validate()?;
    assert!(doc.has_temporal_content());
    let a = SceneClip {
        id: 2,
        scene_id: doc.id,
        start_ms: 125,
        in_ms: 8,
        out_ms: 60,
    };
    let b = SceneClip {
        id: 3,
        scene_id: doc.id,
        start_ms: 250,
        in_ms: 15,
        out_ms: 100,
    };
    for (clip, ordinal, expected_tip) in [
        (a, 15, 0.0),
        (a, 16, 0.75),
        (a, 20, 2.25),
        (b, 30, 0.0),
        (b, 31, 2.25),
    ] {
        let phase = SceneTime::for_clip_frame(&clip, ordinal, 120)?;
        check_pixels(
            &render_scene_rgba_at(&doc, phase, W, H, &cancel)?,
            &render_scene_rgb_at(&opaque, phase, W, H, &cancel)?,
            expected_tip,
        );
    }
    let fractional = SceneTime::for_clip_frame(&a, 16, 120)?;
    assert_eq!(fractional.as_microseconds_f64(), 49_000.0 / 3.0);
    assert_eq!(fractional.rounded_ms(), 16);
    let rounded = SceneTime::at_ms(fractional.rounded_ms());
    let exact = render_scene_rgba_at(&doc, fractional, W, H, &cancel)?;
    let coarse = render_scene_rgba_at(&doc, rounded, W, H, &cancel)?;
    check_pixels(
        &coarse,
        &render_scene_rgb_at(&opaque, rounded, W, H, &cancel)?,
        0.0,
    );
    assert!(
        exact
            .chunks_exact(4)
            .zip(coarse.chunks_exact(4))
            .filter(|(a, b)| a[3] != b[3])
            .count()
            > 25
    );

    // Inactive still needs evaluated geometry before its private PAM
    // route; retained resource with no instance makes an empty raster.
    doc.set_rig_motion_amount(mesh_id, 0.0)?;
    assert!(!doc.has_temporal_content());
    assert!(render_scene_rgba(&doc, W, H, &cancel).is_err());
    let begin = render_scene_rgba_at(&doc, SceneTime::at_ms(0), W, H, &cancel)?;
    assert_eq!(begin, coarse);
    assert_eq!(
        begin,
        render_scene_rgba_at(&doc, SceneTime::at_ms(300), W, H, &cancel)?
    );
    doc.objects.retain(|object| object.id != object_id);
    doc.validate()?;
    assert_eq!(doc.mesh_rigs.len(), 1);
    assert!(
        render_scene_rgba_at(&doc, SceneTime::at_ms(0), W, H, &cancel)?
            .iter()
            .all(|byte| *byte == 0)
    );
    Ok(())
}

#[test]
fn original_glb_alpha_modes_are_still_unsupported() {
    let cancel = AtomicBool::new(false);
    for mode in ["BLEND", "MASK"] {
        let error = imported(mode, &cancel).unwrap_err();
        assert!(format!("{error:#}").contains("OPAQUE"), "{error:#}");
    }
}
