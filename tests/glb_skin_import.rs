use kadrs::{
    glb_import::{import_glb, import_scene_glb},
    scene_rig::{RigInterpolation, RigProperty},
};
use serde_json::{json, Value};
use std::{fs, path::PathBuf, sync::atomic::AtomicBool};
use tempfile::tempdir;

struct Fixture {
    doc: Value,
    buffer: Vec<u8>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            doc: json!({
                "asset":{"version":"2.0"},
                "scene":0, "scenes":[{"nodes":[2,0]}],
                "nodes":[
                    {"mesh":0,"skin":0,"translation":[25,0,0]},
                    {"translation":[1,0,0]},
                    {"children":[1],"translation":[2,0,0]}
                ],
                "buffers":[{"byteLength":0}], "bufferViews":[], "accessors":[],
                "meshes":[],
            }),
            buffer: Vec::new(),
        }
    }

    fn accessor(
        &mut self,
        raw: &[u8],
        kind: &str,
        component: u32,
        count: usize,
        target: Option<u32>,
    ) -> usize {
        let start = (self.buffer.len() + 3) & !3;
        self.buffer.resize(start, 0);
        self.buffer.extend(raw);
        let views = self.doc["bufferViews"].as_array_mut().unwrap();
        let id = views.len();
        let mut view = json!({"buffer":0, "byteOffset":start, "byteLength":raw.len()});
        if let Some(target) = target {
            view["target"] = json!(target);
        }
        views.push(view);
        let accessors = self.doc["accessors"].as_array_mut().unwrap();
        let index = accessors.len();
        accessors
            .push(json!({"bufferView":id,"type":kind,"componentType":component,"count":count}));
        index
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
            .flat_map(|v| v.to_le_bytes())
            .collect();
        self.accessor(&data, kind, 5126, values.len(), target)
    }

    fn where_accessor(&self, id: usize) -> usize {
        let view = self.doc["accessors"][id]["bufferView"].as_u64().unwrap() as usize;
        self.doc["bufferViews"][view]["byteOffset"]
            .as_u64()
            .unwrap() as usize
    }

    fn bytes(mut self) -> Vec<u8> {
        self.doc["buffers"][0]["byteLength"] = json!(self.buffer.len());
        let json = serde_json::to_vec(&self.doc).unwrap();
        let aligned_json = (json.len() + 3) & !3;
        let aligned_buf = (self.buffer.len() + 3) & !3;
        let mut data = b"glTF".to_vec();
        data.extend(2u32.to_le_bytes());
        data.extend(((28 + aligned_json + aligned_buf) as u32).to_le_bytes());
        data.extend((aligned_json as u32).to_le_bytes());
        data.extend(b"JSON");
        data.extend(json);
        data.resize(20 + aligned_json, b' ');
        data.extend((aligned_buf as u32).to_le_bytes());
        data.extend(b"BIN\0");
        data.extend(self.buffer);
        data.resize(28 + aligned_json + aligned_buf, 0);
        data
    }
}

fn skew_free_fixture() -> Fixture {
    let mut f = Fixture::new();
    let positions = f.floats(
        &[[1., 0., 0.], [2., 0., 0.], [1., 1., 0.]],
        "VEC3",
        Some(34962),
    );
    f.doc["accessors"][positions]["min"] = json!([1, 0, 0]);
    f.doc["accessors"][positions]["max"] = json!([2, 1, 0]);
    let joint = f.accessor(
        &[1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0],
        "VEC4",
        5121,
        3,
        Some(34962),
    );
    let weights = f.floats(
        &[[1.0, 0., 0., 0.], [0.5, 0.5, 0., 0.], [1.0, 0., 0., 0.]],
        "VEC4",
        Some(34962),
    );
    let triangles = f.accessor(&[0, 1, 2], "SCALAR", 5121, 3, Some(34963));
    f.doc["meshes"] = json!([{"primitives":[{"attributes":{
        "POSITION":positions,"JOINTS_0":joint,"WEIGHTS_0":weights
    },"indices":triangles}]}]);
    let matrix = |x: f32| {
        [
            1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., x, 0., 0., 1.,
        ]
    };
    let inverse = f.floats(&[matrix(-2.0), matrix(-3.0)], "MAT4", None);
    f.doc["skins"] = json!([{"joints":[2,1],"skeleton":2,"inverseBindMatrices":inverse}]);

    let times = f.floats(&[[0.0], [1.0]], "SCALAR", None);
    f.doc["accessors"][times]["min"] = json!([0.0]);
    f.doc["accessors"][times]["max"] = json!([1.0]);
    let child_translation = f.floats(&[[1., 0., 0.], [1., 1., 0.]], "VEC3", None);
    let q = std::f32::consts::FRAC_1_SQRT_2;
    let child_rotation = f.floats(&[[0., 0., 0., 1.], [0., 0., q, q]], "VEC4", None);
    let root_translation = f.floats(&[[2., 0., 0.], [3., 0., 0.]], "VEC3", None);
    f.doc["animations"] = json!([{
        "channels":[
            {"sampler":0,"target":{"node":1,"path":"translation"}},
            {"sampler":1,"target":{"node":1,"path":"rotation"}},
            {"sampler":2,"target":{"node":2,"path":"translation"}}
        ],
        "samplers":[
            {"input":times,"output":child_translation},
            {"input":times,"output":child_rotation,"interpolation":"LINEAR"},
            {"input":times,"output":root_translation,"interpolation":"STEP"}
        ],
    }]);
    f
}

fn read(f: Fixture) -> kadrs::glb_import::ImportedSceneGlb {
    let dir = tempdir().unwrap();
    let path = dir.path().join("model.glb");
    let bytes = f.bytes();
    fs::write(&path, &bytes).unwrap();
    let actual = import_scene_glb(&path, &AtomicBool::new(false)).unwrap();
    assert_eq!(fs::read(path).unwrap(), bytes);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    actual
}

fn reject(change: impl FnOnce(&mut Fixture), needle: &str) {
    let mut f = skew_free_fixture();
    change(&mut f);
    let dir = tempdir().unwrap();
    let path = dir.path().join("invalid.glb");
    let before = f.bytes();
    fs::write(&path, &before).unwrap();
    let err = format!(
        "{:#}",
        import_scene_glb(&path, &AtomicBool::new(false)).unwrap_err()
    );
    assert!(err.contains(needle), "expected {needle:?}, got {err:?}");
    assert_eq!(fs::read(path).unwrap(), before);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

fn close(got: &[[f32; 3]], expected: &[[f32; 3]]) {
    assert_eq!(got.len(), expected.len());
    for (a, b) in got.iter().zip(expected) {
        for (x, y) in a.iter().zip(b) {
            assert!((x - y).abs() < 3e-5, "got {a:?}, expected {b:?}");
        }
    }
}

#[test]
fn raw_mesh_inverse_binds_and_real_linear_and_step_joint_animation() {
    let result = read(skew_free_fixture());
    let mut rig = result.rig.unwrap();
    let original = [[1., 0., 0.], [2., 0., 0.], [1., 1., 0.]];
    assert_eq!(result.mesh.positions, original);
    assert_eq!(result.mesh.triangles[0].indices, [0, 1, 2]);
    assert_eq!(rig.nodes.len(), 3);
    assert_eq!(rig.nodes[1].parent, Some(0));
    assert_eq!(
        rig.joints.iter().map(|j| j.node).collect::<Vec<_>>(),
        [0, 1]
    );
    assert_eq!(rig.joints[1].inverse_bind[12], -3.0);
    assert_eq!(rig.animation[1].target, RigProperty::Rotation);
    assert_eq!(rig.animation[2].interpolation, RigInterpolation::Step);
    assert_eq!(rig.animation[1].keys[1].time_us, 1_000_000);
    assert_eq!(rig.influences[1].weights, [0.5, 0.5, 0., 0.]);
    let cancel = AtomicBool::new(false);
    let begin = rig.skin_mesh(&result.mesh, 0.0, &cancel).unwrap();
    close(&begin.positions, &original);

    // Independent analytic transform for the half-time pose, no exporter.
    let a = std::f32::consts::FRAC_1_SQRT_2;
    let middle = rig.skin_mesh(&result.mesh, 500_000.0, &cancel).unwrap();
    close(
        &middle.positions,
        &[
            [3.0 - 2.0 * a, 0.5 - 2.0 * a, 0.],
            [(5.0 - a) * 0.5, (0.5 - a) * 0.5, 0.],
            [1., 1., 0.],
        ],
    );
    let end = rig.skin_mesh(&result.mesh, 1_000_000.0, &cancel).unwrap();
    close(
        &end.positions,
        &[[4., -1., 0.], [3.5, 0., 0.], [2., 1., 0.]],
    );

    rig.motion_amount = 0.0;
    let bound = rig.skin_mesh(&result.mesh, 1_000_000.0, &cancel).unwrap();
    close(&bound.positions, &original);
    assert_eq!(result.mesh.positions, original);
}

#[test]
fn static_only_entry_unchanged_and_skin_without_animation_or_inverse_bind() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("model.glb");
    fs::write(&path, skew_free_fixture().bytes()).unwrap();
    let cancel = AtomicBool::new(false);
    assert!(format!("{:#}", import_glb(&path, &cancel).unwrap_err()).contains("static importer"));
    assert!(format!(
        "{:#}",
        import_scene_glb(&path, &AtomicBool::new(true)).unwrap_err()
    )
    .contains("canceled"));

    let mut f = skew_free_fixture();
    f.doc.as_object_mut().unwrap().remove("animations");
    f.doc["skins"][0]
        .as_object_mut()
        .unwrap()
        .remove("inverseBindMatrices");
    let result = read(f);
    let rig = result.rig.unwrap();
    assert!(!rig.has_motion());
    let bound = rig.skin_mesh(&result.mesh, 1_000_000.0, &cancel).unwrap();
    close(
        &bound.positions,
        &[[4., 0., 0.], [4.5, 0., 0.], [3., 1., 0.]],
    );

    let mut f = skew_free_fixture();
    f.doc.as_object_mut().unwrap().remove("animations");
    f.doc.as_object_mut().unwrap().remove("skins");
    f.doc["nodes"][0].as_object_mut().unwrap().remove("skin");
    let p = f.doc["meshes"][0]["primitives"][0]["attributes"]
        .as_object_mut()
        .unwrap();
    p.remove("JOINTS_0");
    p.remove("WEIGHTS_0");
    f.doc["accessors"].as_array_mut().unwrap().truncate(4);
    fs::write(&path, f.bytes()).unwrap();
    let old = import_glb(&path, &cancel).unwrap();
    let unified = import_scene_glb(&path, &cancel).unwrap();
    assert!(unified.rig.is_none());
    assert_eq!(old, unified.mesh);
    assert_eq!(old.positions, [[26., 0., 0.], [27., 0., 0.], [26., 1., 0.]]);
}

#[test]
fn normalized_unsigned_weights_and_shared_position_influences() {
    for component in [5121, 5123] {
        let mut f = skew_free_fixture();
        let data: Vec<u8> = if component == 5121 {
            vec![255, 0, 0, 0, 191, 64, 0, 0, 255, 0, 0, 0]
        } else {
            [65535u16, 0, 0, 0, 49151, 16384, 0, 0, 65535, 0, 0, 0]
                .into_iter()
                .flat_map(u16::to_le_bytes)
                .collect()
        };
        let w = f.accessor(&data, "VEC4", component, 3, Some(34962));
        f.doc["accessors"][w]["normalized"] = json!(true);
        f.doc["meshes"][0]["primitives"][0]["attributes"]["WEIGHTS_0"] = json!(w);
        let mut second_material = f.doc["meshes"][0]["primitives"][0].clone();
        second_material["material"] = json!(0);
        f.doc["materials"] =
            json!([{"doubleSided":true,"pbrMetallicRoughness":{"baseColorFactor":[1,0,0,1]}}]);
        f.doc["meshes"][0]["primitives"]
            .as_array_mut()
            .unwrap()
            .push(second_material);
        let result = read(f);
        let rig = result.rig.unwrap();
        assert_eq!(result.mesh.positions.len(), 3);
        assert_eq!(rig.influences.len(), 3);
        assert_eq!(result.mesh.triangles.len(), 2);
        assert_eq!(result.mesh.triangles[1].color, [255, 0, 0]);
        assert!(result.mesh.triangles[1].double_sided);
        let expected = if component == 5121 {
            64.0 / 255.0
        } else {
            16384.0 / 65535.0
        };
        assert_eq!(rig.influences[1].weights[1], expected as f32);
    }
}

#[test]
fn refuses_missing_skin_relationships_nonjoint_or_matrix_animation_and_bad_weights() {
    reject(
        |f| {
            f.doc["nodes"][0].as_object_mut().unwrap().remove("skin");
        },
        "one selected mesh node",
    );
    reject(
        |f| f.doc["skins"][0]["joints"] = json!([1, 1]),
        "duplicate joints",
    );
    reject(
        |f| f.doc["skins"][0]["joints"] = json!([0, 1]),
        "share the selected skeleton root",
    );
    reject(
        |f| f.doc["skins"][0]["joints"] = json!([2, 99]),
        "not in the selected scene",
    );
    reject(
        |f| {
            let a = f.doc["skins"][0]["inverseBindMatrices"].as_u64().unwrap() as usize;
            f.doc["accessors"][a]["count"] = json!(1);
        },
        "must equal the skin joint count",
    );
    reject(
        |f| {
            let a = f.doc["skins"][0]["inverseBindMatrices"].as_u64().unwrap() as usize;
            let off = f.where_accessor(a);
            f.buffer[off + 12..off + 16].copy_from_slice(&0.25f32.to_le_bytes());
        },
        "inverse-bind matrix must be affine",
    );
    reject(
        |f| {
            f.doc["meshes"][0]["primitives"][0]["attributes"]
                .as_object_mut()
                .unwrap()
                .remove("WEIGHTS_0");
        },
        "JOINTS_0 and WEIGHTS_0 on every primitive",
    );
    reject(
        |f| f.doc["meshes"][0]["primitives"][0]["attributes"]["JOINTS_1"] = json!(1),
        "only JOINTS_0",
    );
    reject(
        |f| {
            let off = f.where_accessor(1);
            f.buffer[off + 3] = 2; // An out-of-range slot is invalid even at zero weight.
        },
        "index is outside the skin joint array",
    );
    reject(
        |f| {
            let off = f.where_accessor(1);
            f.buffer[off + 5] = 0; // Vertex 1 now repeats the same positive-weight joint.
        },
        "repeats a positive-weight joint",
    );
    reject(
        |f| {
            let off = f.where_accessor(2);
            f.buffer[off..off + 4].copy_from_slice(&(-0.2f32).to_le_bytes());
        },
        "negative weight",
    );
    reject(
        |f| {
            let off = f.where_accessor(2);
            f.buffer[off..off + 4].copy_from_slice(&0.2f32.to_le_bytes());
        },
        "weights must sum",
    );
    reject(
        |f| {
            let w = f.accessor(
                &[254, 0, 0, 0, 191, 64, 0, 0, 255, 0, 0, 0],
                "VEC4",
                5121,
                3,
                Some(34962),
            );
            f.doc["accessors"][w]["normalized"] = json!(true);
            f.doc["meshes"][0]["primitives"][0]["attributes"]["WEIGHTS_0"] = json!(w);
        },
        "exactly 255/65535",
    );
    reject(
        |f| f.doc["animations"][0]["channels"][0]["target"]["node"] = json!(0),
        "only actual skin joints",
    );
    reject(
        |f| f.doc["nodes"][1] = json!({"matrix":[1,0,0,0, 0,1,0,0, 0,0,1,0, 1,0,0,1]}),
        "matrix-authored joint",
    );
    reject(
        |f| f.doc["nodes"][2]["scale"] = json!([-1, 1, 1]),
        "Reflected GLB rig nodes",
    );
}

#[test]
fn refuses_unsupported_animation_and_microsecond_collisions() {
    reject(
        |f| f.doc["animations"][0]["samplers"][0]["interpolation"] = json!("CUBICSPLINE"),
        "unknown variant",
    );
    reject(
        |f| f.doc["animations"][0]["channels"][0]["target"]["path"] = json!("weights"),
        "unknown variant",
    );
    reject(
        |f| {
            let second = f.doc["animations"][0].clone();
            f.doc["animations"].as_array_mut().unwrap().push(second);
        },
        "at most one nonempty animation",
    );
    reject(
        |f| f.doc["animations"][0]["channels"][1]["target"]["path"] = json!("translation"),
        "same joint property twice",
    );
    reject(
        |f| {
            let a = f.doc["animations"][0]["samplers"][0]["input"]
                .as_u64()
                .unwrap() as usize;
            let off = f.where_accessor(a);
            let tiny = 0.0000001f32;
            f.buffer[off + 4..off + 8].copy_from_slice(&tiny.to_le_bytes());
            f.doc["accessors"][a]["max"] = json!([tiny]);
        },
        "coalescing keys",
    );
    reject(
        |f| {
            let a = f.doc["animations"][0]["samplers"][0]["input"]
                .as_u64()
                .unwrap() as usize;
            let off = f.where_accessor(a);
            f.buffer[off + 4..off + 8].copy_from_slice(&60.001f32.to_le_bytes());
            f.doc["accessors"][a]["max"] = json!([60.001f32]);
        },
        "outside 0–60 seconds",
    );
}

#[test]
#[ignore = "optional upstream QA asset, not shipped: set KADRS_RIGGED_SIMPLE_GLB to the pinned GLB"]
fn pinned_khronos_rigged_simple_enters_real_skinning_unchanged() {
    let path = PathBuf::from(std::env::var_os("KADRS_RIGGED_SIMPLE_GLB").expect("set QA path"));
    let cancel = AtomicBool::new(false);
    let source = fs::read(&path).unwrap();
    assert_eq!(source.len(), 15104);
    let result = import_scene_glb(&path, &cancel).unwrap();
    assert_eq!(result.mesh.positions.len(), 160);
    assert_eq!(result.mesh.triangles.len(), 188);
    let mut rig = result.rig.unwrap();
    assert_eq!(rig.nodes.len(), 5);
    assert_eq!(rig.joints.len(), 2);
    assert_eq!(rig.animation.len(), 3);
    for channel in &rig.animation {
        assert_eq!(channel.interpolation, RigInterpolation::Linear);
        assert_eq!(channel.keys.len(), 50);
        assert_eq!(channel.keys.first().unwrap().time_us, 41_667);
        assert_eq!(channel.keys.last().unwrap().time_us, 2_083_333);
    }
    let animated = rig.skin_mesh(&result.mesh, 1_000_000.0, &cancel).unwrap();
    rig.motion_amount = 0.0;
    let bind = rig.skin_mesh(&result.mesh, 1_000_000.0, &cancel).unwrap();
    let largest = animated
        .positions
        .iter()
        .zip(&bind.positions)
        .flat_map(|(a, b)| a.iter().zip(b).map(|(x, y)| (x - y).abs()))
        .fold(0.0f32, f32::max);
    assert!(
        largest > 0.3,
        "animation did not materially deform the pose: {largest}"
    );
    assert_eq!(animated.triangles, bind.triangles);
    assert_eq!(fs::read(path).unwrap(), source);
}
