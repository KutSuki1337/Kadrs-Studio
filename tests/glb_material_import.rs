use flate2::{write::ZlibEncoder, Compression};
use kadrs::glb_import::{import_glb, import_scene_glb, ImportedSceneGlb};
use serde_json::{json, Value};
use std::{fs, io::Write, sync::atomic::AtomicBool};
use tempfile::tempdir;

// Independently authored RGB chart, top row first. No decoded or generated
// production texture data is used as the expected result.
const RGB: [u8; 18] = [
    241, 11, 33, 22, 195, 86, 42, 63, 225, 238, 203, 54, 83, 27, 159, 247, 247, 231,
];
const UV_A: [[f32; 2]; 4] = [[0.0, 0.1], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
const UV_B: [[f32; 2]; 4] = [[0.1, 0.2], [0.2, 0.3], [0.7, 0.25], [0.0, 0.9]];
const POSITION: [[f32; 3]; 4] = [
    [0.0, 0.0, 0.0],
    [1.0, 0.0, 0.0],
    [1.0, 1.0, 0.0],
    [0.0, 1.0, 0.0],
];

fn chunk_crc(data: &[u8]) -> u32 {
    // ISO 3309 reflected CRC; the fixture avoids using the png crate for
    // chunk construction, so malformed combinations are not normalized away.
    let mut crc = u32::MAX;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

fn write_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], bytes: &[u8]) {
    out.extend((bytes.len() as u32).to_be_bytes());
    let crc_from = out.len();
    out.extend(kind);
    out.extend(bytes);
    out.extend(chunk_crc(&out[crc_from..]).to_be_bytes());
}

fn header(w: u32, h: u32, layout: [u8; 5]) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend(w.to_be_bytes());
    ihdr.extend(h.to_be_bytes());
    ihdr.extend(layout);
    write_png_chunk(&mut out, b"IHDR", &ihdr);
    out
}

fn filtered(rgb: &[u8], w: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for row in rgb.chunks_exact(w * 3) {
        out.push(0); // independent fixture uses the None filter
        out.extend(row);
    }
    out
}

fn zlib(bytes: &[u8]) -> Vec<u8> {
    let mut zlib = ZlibEncoder::new(Vec::new(), Compression::fast());
    zlib.write_all(bytes).unwrap();
    zlib.finish().unwrap()
}

fn chart_png() -> Vec<u8> {
    let mut out = header(2, 3, [8, 2, 0, 0, 0]);
    let compressed = zlib(&filtered(&RGB, 2));
    let middle = compressed.len() / 2;
    write_png_chunk(&mut out, b"IDAT", &compressed[..middle]);
    write_png_chunk(&mut out, b"IDAT", &compressed[middle..]);
    write_png_chunk(&mut out, b"IEND", &[]);
    out
}

fn png_with_stream(stream: &[u8]) -> Vec<u8> {
    let mut out = header(2, 3, [8, 2, 0, 0, 0]);
    write_png_chunk(&mut out, b"IDAT", stream);
    write_png_chunk(&mut out, b"IEND", &[]);
    out
}

struct Fixture {
    doc: Value,
    buffer: Vec<u8>,
    png_view: usize,
}

impl Fixture {
    fn new(rigged: bool, mirrored: bool) -> Self {
        let mut f = Self {
            doc: json!({
                "asset":{"version":"2.0"},"scene":0,"scenes":[{"nodes":[0]}],
                "nodes":[{"mesh":0}],"meshes":[],
                "buffers":[{"byteLength":0}],"bufferViews":[],"accessors":[],
                "materials":[{"alphaMode":"OPAQUE","doubleSided":true,
                    "pbrMetallicRoughness":{"baseColorFactor":[1,1,1,1],"baseColorTexture":{"index":0}}
                }],
                "textures":[{"source":0,"sampler":0}],
                "samplers":[{"magFilter":9728,"minFilter":9728,"wrapS":33071,"wrapT":33071}],
                "images":[{"mimeType":"image/png"}]
            }),
            buffer: Vec::new(),
            png_view: 0,
        };
        let p = f.floats(&POSITION, "VEC3", Some(34962));
        f.doc["accessors"][p]["min"] = json!([0, 0, 0]);
        f.doc["accessors"][p]["max"] = json!([1, 1, 0]);
        let uv_a = f.floats(&UV_A, "VEC2", Some(34962));
        let uv_b = f.floats(&UV_B, "VEC2", Some(34962));
        let upper = f.accessor(&[0, 1, 2], "SCALAR", 5121, 3, Some(34963));
        let lower = f.accessor(&[0, 2, 3], "SCALAR", 5121, 3, Some(34963));
        f.doc["meshes"] = json!([{"primitives":[
            {"attributes":{"POSITION":p,"TEXCOORD_0":uv_a},"indices":upper,"material":0},
            {"attributes":{"POSITION":p,"TEXCOORD_0":uv_b},"indices":lower,"material":0}
        ]}]);
        if mirrored {
            f.doc["nodes"][0]["scale"] = json!([-1, 1, 1]);
        }
        if rigged {
            f.doc["nodes"][0]["skin"] = json!(0);
            f.doc["nodes"]
                .as_array_mut()
                .unwrap()
                .push(json!({"translation":[0,0,0]}));
            f.doc["scenes"][0]["nodes"] = json!([1, 0]);
            f.doc["skins"] = json!([{"joints":[1],"skeleton":1}]);
            let j = f.accessor(&[0; 16], "VEC4", 5121, 4, Some(34962));
            let w = f.floats(&[[1.0, 0.0, 0.0, 0.0]; 4], "VEC4", Some(34962));
            for prim in f.doc["meshes"][0]["primitives"].as_array_mut().unwrap() {
                prim["attributes"]["JOINTS_0"] = json!(j);
                prim["attributes"]["WEIGHTS_0"] = json!(w);
            }
            let t = f.floats(&[[0.0], [1.0]], "SCALAR", None);
            f.doc["accessors"][t]["min"] = json!([0]);
            f.doc["accessors"][t]["max"] = json!([1]);
            let xyz = f.floats(&[[0.0, 0.0, 0.0], [0.5, 0.25, 0.0]], "VEC3", None);
            f.doc["animations"] = json!([{
                "channels":[{"sampler":0,"target":{"node":1,"path":"translation"}}],
                "samplers":[{"input":t,"output":xyz}]
            }]);
        }
        f.png_view = f.view(&chart_png(), None);
        f.doc["images"][0]["bufferView"] = json!(f.png_view);
        f
    }

    fn view(&mut self, data: &[u8], target: Option<u32>) -> usize {
        let start = (self.buffer.len() + 3) & !3;
        self.buffer.resize(start, 0);
        self.buffer.extend(data);
        let views = self.doc["bufferViews"].as_array_mut().unwrap();
        let id = views.len();
        let mut view = json!({"buffer":0, "byteOffset":start, "byteLength":data.len()});
        if let Some(target) = target {
            view["target"] = json!(target);
        }
        views.push(view);
        id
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
        let id = accessors.len();
        accessors.push(json!({
            "bufferView":view,"type":kind,"componentType":component,"count":count
        }));
        id
    }

    fn floats<const N: usize>(
        &mut self,
        values: &[[f32; N]],
        kind: &str,
        target: Option<u32>,
    ) -> usize {
        let data: Vec<_> = values
            .iter()
            .flatten()
            .flat_map(|x| x.to_le_bytes())
            .collect();
        self.accessor(&data, kind, 5126, values.len(), target)
    }

    fn png_offset(&self) -> usize {
        self.doc["bufferViews"][self.png_view]["byteOffset"]
            .as_u64()
            .unwrap() as usize
    }

    fn replace_png(&mut self, png: &[u8]) {
        self.buffer.truncate(self.png_offset());
        self.buffer.extend(png);
        self.doc["bufferViews"][self.png_view]["byteLength"] = json!(png.len());
    }

    fn set_first_u(&mut self, value: f32) {
        let index = self.doc["meshes"][0]["primitives"][0]["attributes"]["TEXCOORD_0"]
            .as_u64()
            .unwrap() as usize;
        let view = self.doc["accessors"][index]["bufferView"].as_u64().unwrap() as usize;
        let from = self.doc["bufferViews"][view]["byteOffset"]
            .as_u64()
            .unwrap() as usize;
        self.buffer[from..from + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn bytes(mut self) -> Vec<u8> {
        self.doc["buffers"][0]["byteLength"] = json!(self.buffer.len());
        let json = serde_json::to_vec(&self.doc).unwrap();
        let json_size = (json.len() + 3) & !3;
        let bin_size = (self.buffer.len() + 3) & !3;
        let mut out = b"glTF".to_vec();
        out.extend(2u32.to_le_bytes());
        out.extend(((28 + json_size + bin_size) as u32).to_le_bytes());
        out.extend((json_size as u32).to_le_bytes());
        out.extend(b"JSON");
        out.extend(json);
        out.resize(20 + json_size, b' ');
        out.extend((bin_size as u32).to_le_bytes());
        out.extend(b"BIN\0");
        out.extend(self.buffer);
        out.resize(28 + json_size + bin_size, 0);
        out
    }
}

fn inspect(f: Fixture, check: impl FnOnce(&std::path::Path, &AtomicBool)) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("authored.glb");
    let bytes = f.bytes();
    fs::write(&path, &bytes).unwrap();
    check(&path, &AtomicBool::new(false));
    assert_eq!(fs::read(path).unwrap(), bytes);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

fn load(f: Fixture) -> ImportedSceneGlb {
    let mut imported = None;
    inspect(f, |path, cancel| {
        imported = Some(import_scene_glb(path, cancel).unwrap());
    });
    imported.unwrap()
}

fn reject(f: Fixture, message: &str) {
    inspect(f, |path, cancel| {
        let error = format!("{:#}", import_scene_glb(path, cancel).unwrap_err());
        assert!(
            error.contains(message),
            "expected {message:?}, got {error:?}"
        );
    });
}

fn bad(change: impl FnOnce(&mut Fixture), message: &str) {
    let mut f = Fixture::new(false, false);
    change(&mut f);
    reject(f, message);
}

#[test]
fn same_top_down_png_and_distinct_corner_uvs_survive_mirror_and_shared_positions() {
    let a = load(Fixture::new(false, false));
    let m = load(Fixture::new(false, true));
    assert!(a.rig.is_none() && m.rig.is_none());
    assert_eq!(a.mesh.positions, POSITION);
    assert_eq!(m.mesh.positions[1], [-1.0, 0.0, 0.0]);
    assert_eq!(m.mesh.positions[2], [-1.0, 1.0, 0.0]);
    assert_eq!(a.mesh.triangles[0].indices, [0, 1, 2]);
    assert_eq!(a.mesh.triangles[1].indices, [0, 2, 3]);
    assert_eq!(m.mesh.triangles[0].indices, [0, 2, 1]);
    assert_eq!(m.mesh.triangles[1].indices, [0, 3, 2]);
    assert!(a
        .mesh
        .triangles
        .iter()
        .all(|t| t.double_sided && t.color == [255; 3]));
    let p = a.material.unwrap();
    let q = m.material.unwrap();
    assert_eq!(p.gain_percent, 100);
    assert_eq!((p.base_color.width, p.base_color.height), (2, 3));
    assert_eq!(p.base_color.rgb, RGB);
    assert_eq!(q.base_color.rgb, RGB);
    assert_eq!(
        p.base_color.triangle_uv,
        [[UV_A[0], UV_A[1], UV_A[2]], [UV_B[0], UV_B[2], UV_B[3]]]
    );
    assert_eq!(
        q.base_color.triangle_uv,
        [[UV_A[0], UV_A[2], UV_A[1]], [UV_B[0], UV_B[3], UV_B[2]]]
    );
}

#[test]
fn true_skin_animation_retains_the_same_texture_corners_and_mesh_local_bind_data() {
    let a = load(Fixture::new(true, false));
    let rig = a.rig.unwrap();
    let material = a.material.unwrap();
    assert_eq!(a.mesh.positions, POSITION);
    assert_eq!(material.base_color.rgb, RGB);
    assert_eq!(
        material.base_color.triangle_uv,
        [[UV_A[0], UV_A[1], UV_A[2]], [UV_B[0], UV_B[2], UV_B[3]]]
    );
    let pose = rig
        .skin_mesh(&a.mesh, 500_000.0, &AtomicBool::new(false))
        .unwrap();
    let expected = POSITION.map(|p| [p[0] + 0.25, p[1] + 0.125, p[2]]);
    assert_eq!(pose.positions, expected);
    assert_eq!(pose.triangles, a.mesh.triangles);
    material.validate_for(&pose).unwrap();
}

#[test]
fn legacy_import_never_discards_material_and_flat_input_is_still_flat() {
    inspect(Fixture::new(false, false), |path, cancel| {
        let error = format!("{:#}", import_glb(path, cancel).unwrap_err());
        assert!(error.contains("embedded textures"), "{error}");
    });
    let mut flat = Fixture::new(false, false);
    let obj = flat.doc.as_object_mut().unwrap();
    for key in ["textures", "images", "samplers"] {
        obj.remove(key);
    }
    flat.doc["bufferViews"].as_array_mut().unwrap().pop();
    flat.buffer.truncate(flat.buffer.len() - chart_png().len());
    flat.doc["materials"][0]["pbrMetallicRoughness"] =
        json!({"baseColorFactor":[0.25, 0.25, 0.25, 1.0]});
    inspect(flat, |path, cancel| {
        let legacy = import_glb(path, cancel).unwrap();
        let whole = import_scene_glb(path, cancel).unwrap();
        assert_eq!(whole.mesh, legacy);
        assert!(whole.rig.is_none() && whole.material.is_none());
        assert_eq!(legacy.triangles[0].color, [137; 3]);
    });
}

#[test]
fn refuses_unsupported_slots_sampler_external_aliases_and_bad_uvs() {
    bad(
        |f| f.doc["images"][0]["uri"] = json!("local.png"),
        "unknown field",
    );
    bad(
        |f| f.doc["images"][0]["mimeType"] = json!("image/jpeg"),
        "image/png",
    );
    bad(
        |f| f.doc["textures"][0]["source"] = json!(1),
        "sampler 0 and image 0",
    );
    bad(
        |f| f.doc["samplers"][0]["magFilter"] = json!(9729),
        "requires NEAREST",
    );
    bad(
        |f| f.doc["samplers"][0]["wrapT"] = json!(10497),
        "CLAMP_TO_EDGE",
    );
    bad(
        |f| {
            f.doc["images"]
                .as_array_mut()
                .unwrap()
                .push(json!({"bufferView":0,"mimeType":"image/png"}))
        },
        "trailing",
    );
    bad(
        |f| {
            f.doc["materials"][0]["pbrMetallicRoughness"]["baseColorTexture"]["texCoord"] = json!(1)
        },
        "TEXCOORD_0",
    );
    bad(
        |f| {
            f.doc["materials"][0]["pbrMetallicRoughness"]["baseColorFactor"] = json!([1, 0.9, 1, 1])
        },
        "unity",
    );
    bad(
        |f| f.doc["materials"][0]["alphaMode"] = json!("MASK"),
        "OPAQUE",
    );
    bad(
        |f| {
            f.doc["meshes"][0]["primitives"][1]
                .as_object_mut()
                .unwrap()
                .remove("material");
        },
        "must use material 0",
    );
    bad(
        |f| {
            f.doc["meshes"][0]["primitives"][0]["attributes"]
                .as_object_mut()
                .unwrap()
                .remove("TEXCOORD_0");
        },
        "missing TEXCOORD_0",
    );
    bad(
        |f| f.doc["accessors"][1]["componentType"] = json!(5123),
        "FLOAT VEC2",
    );
    bad(|f| f.set_first_u(1.001), "within [0,1]");
    bad(|f| f.set_first_u(f32::NAN), "NaN");
    bad(
        |f| f.doc["bufferViews"][f.png_view]["target"] = json!(34962),
        "target or byteStride",
    );
    bad(
        |f| f.doc["bufferViews"][f.png_view]["byteStride"] = json!(4),
        "target or byteStride",
    );
    bad(
        |f| {
            let png = f.png_offset();
            f.doc["bufferViews"]
                .as_array_mut()
                .unwrap()
                .push(json!({"buffer":0,"byteOffset":png+4,"byteLength":10}));
        },
        "overlaps another bufferView",
    );
    bad(
        |f| {
            let view = f.png_view;
            f.doc["accessors"]
                .as_array_mut()
                .unwrap()
                .push(json!({"bufferView":view,"componentType":5121,"count":1,"type":"SCALAR"}));
        },
        "used by any accessor",
    );
}

#[test]
fn png_requires_exact_bounded_dimensions_chunks_crc_and_filtered_rows() {
    let mut cases: Vec<(&str, Vec<u8>)> = Vec::new();
    for size in [(257, 3), (0, 3), (2, 1_000_000)] {
        cases.push(("dimensions", header(size.0, size.1, [8, 2, 0, 0, 0])));
    }
    for layout in [[8, 6, 0, 0, 0], [16, 2, 0, 0, 0], [8, 2, 0, 0, 1]] {
        cases.push(("noninterlaced RGB8", header(2, 3, layout)));
    }
    for kind in [b"tEXt", b"tRNS", b"acTL", b"sRGB"] {
        let mut png = header(2, 3, [8, 2, 0, 0, 0]);
        write_png_chunk(&mut png, kind, &[]);
        png.extend(&chart_png()[33..]);
        cases.push(("only IHDR, IDAT and IEND", png));
    }
    let mut bad_crc = chart_png();
    bad_crc[32] ^= 0x80; // IHDR CRC, not data
    cases.push(("CRC", bad_crc));
    let mut trailing = chart_png();
    trailing.push(0);
    cases.push(("bytes after IEND", trailing));
    let mut truncated = chart_png();
    truncated.pop();
    cases.push(("Truncated", truncated));

    let raw = filtered(&RGB, 2);
    for wrong_size in [raw.len() - 1, raw.len() + 1, 300_000] {
        let mut extra = raw.clone();
        extra.resize(wrong_size, 0x42);
        cases.push(("exact filtered row size", png_with_stream(&zlib(&extra))));
    }
    let mut compressed_tail = zlib(&raw);
    compressed_tail.extend([1, 2, 3, 4]);
    cases.push(("exact filtered row size", png_with_stream(&compressed_tail)));
    let mut bad_adler = zlib(&raw);
    *bad_adler.last_mut().unwrap() ^= 1;
    cases.push((
        "Invalid embedded PNG zlib stream",
        png_with_stream(&bad_adler),
    ));
    let mut bad_filter = raw.clone();
    bad_filter[0] = 5;
    cases.push(("filter", png_with_stream(&zlib(&bad_filter))));
    cases.push(("512 KiB", vec![0; 512 * 1024 + 1]));
    for (message, png) in cases {
        bad(|f| f.replace_png(&png), message);
    }
}

#[test]
fn maximum_texture_grid_decodes_and_pre_canceled_import_does_not_read() {
    let rgb: Vec<_> = (0..256 * 256 * 3)
        .map(|i| ((i * 13 + (i / 91) * 51) % 253) as u8)
        .collect();
    let mut png = header(256, 256, [8, 2, 0, 0, 0]);
    write_png_chunk(&mut png, b"IDAT", &zlib(&filtered(&rgb, 256)));
    write_png_chunk(&mut png, b"IEND", &[]);
    let mut f = Fixture::new(false, false);
    f.replace_png(&png);
    let imported = load(f);
    let p = imported.material.unwrap();
    assert_eq!((p.base_color.width, p.base_color.height), (256, 256));
    assert_eq!(p.base_color.rgb, rgb);

    let invalid = std::path::Path::new("absence-is-not-relevant.glb");
    let err = import_scene_glb(invalid, &AtomicBool::new(true)).unwrap_err();
    assert!(err.to_string().contains("canceled"));
}
