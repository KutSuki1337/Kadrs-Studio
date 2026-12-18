use kadrs::glb_import::{import_glb, MAX_GLB_BYTES};
use serde_json::{json, Value};
use std::{fs, sync::atomic::AtomicBool};
use tempfile::tempdir;

fn make_glb(json: &[u8], bin: &[u8]) -> Vec<u8> {
    let json_pad = (json.len() + 3) & !3;
    let bin_pad = (bin.len() + 3) & !3;
    let n = 12 + 8 + json_pad + 8 + bin_pad;
    let mut bytes = b"glTF".to_vec();
    bytes.extend(2u32.to_le_bytes());
    bytes.extend((n as u32).to_le_bytes());
    bytes.extend((json_pad as u32).to_le_bytes());
    bytes.extend(b"JSON");
    bytes.extend(json);
    bytes.resize(12 + 8 + json_pad, b' ');
    bytes.extend((bin_pad as u32).to_le_bytes());
    bytes.extend(b"BIN\0");
    bytes.extend(bin);
    bytes.resize(n, 0);
    bytes
}

fn fixture() -> (Value, Vec<u8>) {
    let mut bin = Vec::new();
    for p in [[0f32, 0., 0.], [1., 0., 0.], [0., 1., 0.], [1., 1., 0.]] {
        for v in p.into_iter().chain([0., 0., 1.]) {
            bin.extend(v.to_le_bytes());
        }
    }
    for i in [0u16, 1, 2] {
        bin.extend(i.to_le_bytes());
    }
    bin.extend([1, 3, 2]);
    let q = std::f64::consts::FRAC_1_SQRT_2;
    let doc = json!({
        "asset":{"version":"2.0","generator":"Independent Kadrs fixture"},
        "scene":1,
        "scenes":[{"nodes":[3]},{"nodes":[0]}],
        "nodes":[
            {"translation":[2,3,4],"rotation":[0,0,q,q],"children":[1,2]},
            {"mesh":0,"matrix":[-2,0,0,0, 0,1,0,0, 0,0,1,0, 1,0,0,1]},
            {"mesh":0,"translation":[0,0,-1]},
            {"mesh":0,"translation":[11,21,31]}
        ],
        "meshes":[{"primitives":[
            {"attributes":{"POSITION":0,"NORMAL":1},"indices":2,"material":0},
            {"attributes":{"POSITION":0,"NORMAL":1},"indices":3,"mode":4}
        ]}],
        "materials":[{"doubleSided":true,"alphaMode":"OPAQUE",
            "pbrMetallicRoughness":{"baseColorFactor":[0.25,0.003,1.0,0.2],"metallicFactor":0.0}}],
        "buffers":[{"byteLength":105}],
        "bufferViews":[
            {"buffer":0,"byteLength":96,"byteStride":24,"target":34962},
            {"buffer":0,"byteOffset":96,"byteLength":6,"target":34963},
            {"buffer":0,"byteOffset":102,"byteLength":3,"target":34963}
        ],
        "accessors":[
            {"bufferView":0,"componentType":5126,"count":4,"type":"VEC3","min":[0,0,0],"max":[1,1,0]},
            {"bufferView":0,"byteOffset":12,"componentType":5126,"count":4,"type":"VEC3"},
            {"bufferView":1,"componentType":5123,"count":3,"type":"SCALAR","min":[0],"max":[2]},
            {"bufferView":2,"componentType":5121,"count":3,"type":"SCALAR"}
        ]
    });
    (doc, bin)
}

fn raw(doc: &Value, bin: &[u8]) -> Vec<u8> {
    make_glb(&serde_json::to_vec(doc).unwrap(), bin)
}

fn reject(bytes: &[u8], needle: &str) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("bad.glb");
    fs::write(&path, bytes).unwrap();
    let error = import_glb(&path, &AtomicBool::new(false)).unwrap_err();
    let details = format!("{error:#}");
    assert!(
        details.contains(needle),
        "wanted {needle:?}, got {details:?}"
    );
    assert_eq!(fs::read(path).unwrap(), bytes);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

fn wrong(change: impl FnOnce(&mut Value), expected: &str) {
    let (mut doc, bin) = fixture();
    change(&mut doc);
    reject(&raw(&doc, &bin), expected);
}

#[test]
fn selects_and_flattens_nested_instances_affine_quaternion_and_winding() {
    let (doc, bin) = fixture();
    let bytes = raw(&doc, &bin);
    let dir = tempdir().unwrap();
    let file = dir.path().join("Модель с пробелами.GLB");
    fs::write(&file, &bytes).unwrap();
    let mesh = import_glb(&file, &AtomicBool::new(false)).unwrap();
    // Independently calculated: [-2*x+1,y,z], then Z+90°, then [+2,+3,+4].
    let expected = [
        [2., 4., 4.],
        [2., 2., 4.],
        [1., 4., 4.],
        [1., 2., 4.],
        [2., 3., 3.],
        [2., 4., 3.],
        [1., 3., 3.],
        [1., 4., 3.],
    ];
    assert_eq!(mesh.positions.len(), 8);
    for (got, expected) in mesh.positions.iter().zip(expected) {
        for (c, e) in got.iter().zip(expected) {
            assert!((*c - e).abs() < 1e-6, "got {got:?}, expected {expected:?}");
        }
    }
    let tris: Vec<_> = mesh
        .triangles
        .iter()
        .map(|t| (t.indices, t.color, t.double_sided))
        .collect();
    assert_eq!(
        tris,
        vec![
            ([0, 2, 1], [137, 10, 255], true),
            ([1, 2, 3], [255; 3], false),
            ([4, 5, 6], [137, 10, 255], true),
            ([5, 7, 6], [255; 3], false),
        ]
    );
    assert_eq!(fs::read(file).unwrap(), bytes);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn admits_single_scene_without_default_and_u32_or_sequential_indices() {
    let (mut doc, mut bin) = fixture();
    doc.as_object_mut().unwrap().remove("scene");
    doc["nodes"] = json!([{"mesh":0}]);
    doc["scenes"] = json!([{"nodes":[0]}]);
    doc["meshes"][0]["primitives"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    doc["meshes"][0]["primitives"][0]
        .as_object_mut()
        .unwrap()
        .remove("material");
    doc["accessors"][0]["count"] = json!(3);
    doc["accessors"][1]["count"] = json!(3);
    doc["accessors"][2]["componentType"] = json!(5125);
    doc["bufferViews"][1]["byteLength"] = json!(12);
    doc["bufferViews"].as_array_mut().unwrap().truncate(2);
    doc["accessors"].as_array_mut().unwrap().truncate(3);
    doc["buffers"][0]["byteLength"] = json!(108);
    bin.truncate(96);
    for i in [0u32, 1, 2] {
        bin.extend(i.to_le_bytes());
    }
    let dir = tempdir().unwrap();
    let path = dir.path().join("sequence.glb");
    fs::write(&path, raw(&doc, &bin)).unwrap();
    let indexed = import_glb(&path, &AtomicBool::new(false)).unwrap();
    doc["meshes"][0]["primitives"][0]
        .as_object_mut()
        .unwrap()
        .remove("indices");
    fs::write(&path, raw(&doc, &bin)).unwrap();
    let sequential = import_glb(&path, &AtomicBool::new(false)).unwrap();
    assert_eq!(indexed, sequential);
    assert_eq!(
        sequential.positions,
        [[0., 0., 0.], [1., 0., 0.], [0., 1., 0.]]
    );
    assert_eq!(sequential.triangles[0].indices, [0, 1, 2]);
    assert_eq!(sequential.triangles[0].color, [255; 3]);
}

#[test]
fn rejects_container_trailing_chunks_bad_padding_header_and_duplicate_json_fields() {
    let (doc, bin) = fixture();
    let bytes = raw(&doc, &bin);
    let mut altered = bytes.clone();
    altered[4] = 1;
    reject(&altered, "v2 header");
    altered = bytes.clone();
    altered.pop();
    reject(&altered, "byte length");
    altered = bytes.clone();
    altered[12] ^= 1;
    reject(&altered, "chunk length or alignment");
    altered = bytes.clone();
    altered[19] = 0xff;
    reject(&altered, "JSON chunk followed");
    altered = bytes.clone();
    *altered.last_mut().unwrap() = 0xff;
    reject(&altered, "zero padding");
    altered = bytes.clone();
    altered.extend([0; 12]);
    let len = altered.len() as u32;
    altered[8..12].copy_from_slice(&len.to_le_bytes());
    reject(&altered, "extra GLB chunk");
    let original = serde_json::to_string(&doc).unwrap();
    let duplicate = format!("{{\"scene\":0,{}", &original[1..]);
    reject(&make_glb(duplicate.as_bytes(), &bin), "duplicate field");
    let duplicate_attr = original.replacen("\"POSITION\":0", "\"POSITION\":0,\"POSITION\":0", 1);
    reject(
        &make_glb(duplicate_attr.as_bytes(), &bin),
        "duplicate glTF vertex attributes",
    );
}

#[test]
fn rejects_external_texture_animation_skin_morph_compression_and_explicit_null() {
    for uri in [
        "https://example.invalid/geometry.bin",
        "../geometry.bin",
        "data:application/octet-stream;base64,AAAA",
    ] {
        wrong(|d| d["buffers"][0]["uri"] = json!(uri), "unknown field");
    }
    wrong(
        |d| d["images"] = json!([{"uri":"https://example.invalid/a.png"}]),
        "unknown field",
    );
    wrong(
        |d| d["animations"] = json!([{"channels":[]}]),
        "unknown field",
    );
    wrong(|d| d["nodes"][1]["skin"] = json!(0), "unknown field");
    wrong(
        |d| d["meshes"][0]["weights"] = json!([0.0]),
        "unknown field",
    );
    wrong(
        |d| d["meshes"][0]["primitives"][0]["targets"] = json!([{"POSITION":0}]),
        "unknown field",
    );
    wrong(
        |d| d["accessors"][0]["sparse"] = json!({"count":1}),
        "unknown field",
    );
    wrong(
        |d| {
            d["meshes"][0]["primitives"][1]["extensions"] =
                json!({"KHR_draco_mesh_compression":{"bufferView":0}})
        },
        "unknown field",
    );
    wrong(
        |d| d["materials"][0]["pbrMetallicRoughness"]["baseColorTexture"] = json!({"index":0}),
        "unknown field",
    );
    wrong(
        |d| d["materials"][0]["alphaMode"] = json!("BLEND"),
        "must be OPAQUE",
    );
    wrong(
        |d| d["materials"][0]["emissiveFactor"] = json!([1., 0., 0.]),
        "emissive",
    );
    wrong(|d| d["scene"] = Value::Null, "invalid type: null");
    wrong(
        |d| d["meshes"][0]["primitives"][0]["mode"] = json!(5),
        "triangle lists",
    );
    wrong(
        |d| d["meshes"][0]["primitives"][0]["attributes"]["COLOR_0"] = json!(0),
        "vertex colors",
    );
}

#[test]
fn rejects_offsets_stride_bounds_nan_restart_over_index_and_degenerate_triangle() {
    wrong(
        |d| d["bufferViews"][0]["byteStride"] = json!(22),
        "byteStride",
    );
    wrong(
        |d| d["bufferViews"][0]["byteStride"] = json!(8),
        "alignment or stride",
    );
    wrong(
        |d| d["bufferViews"][0]["byteLength"] = json!(95),
        "outside its buffer view",
    );
    wrong(
        |d| d["bufferViews"][1]["byteOffset"] = json!(95),
        "invalid alignment",
    );
    wrong(
        |d| d["bufferViews"][1]["byteOffset"] = json!(usize::MAX),
        "outside the declared BIN",
    );
    wrong(
        |d| d["accessors"][2]["byteOffset"] = json!(usize::MAX),
        "offset overflow",
    );
    wrong(
        |d| d["accessors"][0]["count"] = json!(1_000_000_000u64),
        "accessor count",
    );
    wrong(
        |d| d["accessors"][0]["max"][0] = json!(2.0),
        "min/max does not match",
    );
    wrong(
        |d| {
            d["accessors"][0].as_object_mut().unwrap().remove("min");
        },
        "POSITION must have exact",
    );
    wrong(
        |d| d["accessors"][1]["count"] = json!(3),
        "inconsistent counts",
    );
    let (doc, mut bin) = fixture();
    bin[0..4].copy_from_slice(&f32::NAN.to_le_bytes());
    reject(&raw(&doc, &bin), "NaN or infinity");
    let (doc, mut bin) = fixture();
    bin[102] = 4;
    reject(&raw(&doc, &bin), "outside the POSITION");
    let (doc, mut bin) = fixture();
    bin[103] = 1;
    reject(&raw(&doc, &bin), "Invalid flattened GLB mesh");
    let (doc, bin) = fixture();
    let (mut doc, mut bin) = expanded_positions(doc, bin, 256);
    doc["scene"] = json!(0);
    doc["scenes"] = json!([{"nodes":[0]}]);
    doc["nodes"] = json!([{"mesh":0}]);
    bin[256 * 24 + 6] = 255;
    reject(&raw(&doc, &bin), "reserved restart marker");
}

#[test]
fn rejects_invalid_forest_and_world_transform_without_omitting_any_selected_nodes() {
    wrong(|d| d["nodes"][1]["children"] = json!([0]), "cycle");
    wrong(
        |d| d["nodes"][2]["children"] = json!([1]),
        "multiple parents",
    );
    wrong(
        |d| d["scenes"][1]["nodes"] = json!([0, 0]),
        "duplicate node",
    );
    wrong(|d| d["scenes"][1]["nodes"] = json!([1]), "non-root");
    wrong(|d| d["nodes"][1]["mesh"] = json!(5), "missing mesh");
    wrong(
        |d| d["nodes"][1]["translation"] = json!([0, 0, 0]),
        "both matrix and TRS",
    );
    wrong(
        |d| d["nodes"][1]["matrix"][3] = json!(0.1),
        "matrix must be affine",
    );
    wrong(|d| d["nodes"][1]["matrix"][4] = json!(0.25), "Skewed");
    wrong(|d| d["nodes"][1]["matrix"][0] = json!(0.0), "singular");
    wrong(
        |d| d["nodes"][2]["translation"] = json!([999, 0, 0]),
        "within ±100",
    );
    wrong(
        |d| d["nodes"][0]["rotation"] = json!([0, 0, 0, 0.5]),
        "unit length",
    );
    wrong(
        |d| {
            d.as_object_mut().unwrap().remove("scene");
        },
        "specify which scene",
    );
    wrong(
        |d| d["scenes"][1]["nodes"] = json!([]),
        "Invalid flattened GLB mesh",
    );
}

fn expanded_positions(mut doc: Value, bin: Vec<u8>, count: usize) -> (Value, Vec<u8>) {
    let mut expanded = bin[..96].to_vec();
    for _ in 4..count {
        for v in [0f32, 0., 0., 0., 0., 1.] {
            expanded.extend(v.to_le_bytes());
        }
    }
    expanded.extend(&bin[96..]);
    doc["accessors"][0]["count"] = json!(count);
    doc["accessors"][1]["count"] = json!(count);
    doc["bufferViews"][0]["byteLength"] = json!(count * 24);
    doc["bufferViews"][1]["byteOffset"] = json!(count * 24);
    doc["bufferViews"][2]["byteOffset"] = json!(count * 24 + 6);
    doc["buffers"][0]["byteLength"] = json!(expanded.len());
    (doc, expanded)
}

#[test]
fn caps_flattened_instances_and_validates_regular_local_input() {
    // 65 world instances of the shared 64-position primitive, each with
    // valid triangles. The BIN is tiny; flattened geometry is not.
    let (doc, bin) = fixture();
    let (mut doc, bin) = expanded_positions(doc, bin, 64);
    doc["scene"] = json!(0);
    doc["scenes"] = json!([{"nodes":(0..65).collect::<Vec<_>>()}]);
    doc["nodes"] = Value::Array((0..65).map(|_| json!({"mesh":0})).collect());
    reject(&raw(&doc, &bin), "exceeds 4096 vertices");

    let (mut doc, mut bin) = fixture();
    doc["scene"] = json!(0);
    doc["scenes"] = json!([{"nodes":[0,1]}]);
    doc["nodes"] = json!([{"mesh":0},{"mesh":0,"translation":[3,0,0]}]);
    doc["meshes"][0]["primitives"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    doc["accessors"].as_array_mut().unwrap().truncate(3);
    doc["bufferViews"].as_array_mut().unwrap().truncate(2);
    doc["accessors"][2]["count"] = json!(1025 * 3);
    doc["bufferViews"][1]["byteLength"] = json!(1025 * 6);
    bin.truncate(96);
    for _ in 0..1025 {
        for i in [0u16, 1, 2] {
            bin.extend(i.to_le_bytes());
        }
    }
    doc["buffers"][0]["byteLength"] = json!(bin.len());
    reject(&raw(&doc, &bin), "exceeds 2048 triangles");

    let dir = tempdir().unwrap();
    let file = dir.path().join("oversized.glb");
    fs::File::create(&file)
        .unwrap()
        .set_len(MAX_GLB_BYTES + 1)
        .unwrap();
    assert!(format!(
        "{:#}",
        import_glb(&file, &AtomicBool::new(false)).unwrap_err()
    )
    .contains("4 MiB"));
    let file = dir.path().join("source.glb");
    let (source, bin) = fixture();
    fs::write(&file, raw(&source, &bin)).unwrap();
    assert!(format!(
        "{:#}",
        import_glb(&file, &AtomicBool::new(true)).unwrap_err()
    )
    .contains("canceled"));
    assert!(import_glb(std::path::Path::new("source.glb"), &AtomicBool::new(false)).is_err());
    let json = file.with_extension("gltf");
    fs::copy(&file, &json).unwrap();
    assert!(import_glb(&json, &AtomicBool::new(false)).is_err());
    #[cfg(unix)]
    {
        let link = dir.path().join("link.glb");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(format!(
            "{:#}",
            import_glb(&link, &AtomicBool::new(false)).unwrap_err()
        )
        .contains("ordinary file"));
    }
}
