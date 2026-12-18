//! Independent noncommuting joint rotations with authored source GLB and real FFmpeg.
use kadrs::catalog_portable::{verify_portable_copy, write_portable_copy};
use kadrs::compose::{render_cancelable, render_with_settings};
use kadrs::export_settings::{ExportSettings, VideoRate};
use kadrs::glb_import::import_scene_glb;
use kadrs::media::MediaTools;
use kadrs::scene3d::{SceneCamera, ScenePrimitive};
use kadrs::scene3d_motion::{project_rig_joint_axes, SceneTime};
use kadrs::scene_rig_offsets::RigOffsetKey;
use kadrs::scene_rig_rotations::RigRotationKey;
use kadrs::timeline::{AudioClip, Timeline};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;

const W: usize = 128;
const H: usize = 72;
const POS: [[f32; 3]; 6] = [
    [-1.85, -0.65, 0.0],
    [-0.75, -0.60, 0.0],
    [-1.35, 0.8, 0.0],
    [0.05, -1.0, 0.2],
    [1.95, -0.7, 0.2],
    [0.7, 1.65, 0.2],
];

struct Data {
    bin: Vec<u8>,
    views: Vec<Value>,
    accessors: Vec<Value>,
}

impl Data {
    fn append(
        &mut self,
        bytes: Vec<u8>,
        ty: u16,
        count: usize,
        shape: &str,
        extrema: Option<(Value, Value)>,
    ) -> usize {
        let start = self.bin.len();
        let size = bytes.len();
        self.bin.extend(bytes);
        self.bin.resize(self.bin.len().next_multiple_of(4), 0);
        let view = self.views.len();
        self.views
            .push(json!({"buffer":0,"byteOffset":start,"byteLength":size}));
        let mut a = json!({"bufferView":view,"componentType":ty,"count":count,"type":shape});
        if let Some((min, max)) = extrema {
            a["min"] = min;
            a["max"] = max;
        }
        let access = self.accessors.len();
        self.accessors.push(a);
        access
    }

    fn float<const N: usize>(
        &mut self,
        values: &[[f32; N]],
        kind: &str,
        extrema: Option<(Value, Value)>,
    ) -> usize {
        self.append(
            values
                .iter()
                .flatten()
                .flat_map(|x| x.to_le_bytes())
                .collect(),
            5126,
            values.len(),
            kind,
            extrema,
        )
    }

    fn uint<const N: usize>(&mut self, values: &[[u16; N]], kind: &str) -> usize {
        self.append(
            values
                .iter()
                .flatten()
                .flat_map(|x| x.to_le_bytes())
                .collect(),
            5123,
            values.len(),
            kind,
            None,
        )
    }
}

const C: f32 = std::f32::consts::FRAC_1_SQRT_2;
fn matrix_z45([x, y, z]: [f32; 3]) -> [f32; 16] {
    [C, C, 0., 0., -C, C, 0., 0., 0., 0., 1., 0., x, y, z, 1.]
}
fn inverse_z45([x, y, z]: [f32; 3]) -> [f32; 16] {
    [
        C,
        -C,
        0.,
        0.,
        C,
        C,
        0.,
        0.,
        0.,
        0.,
        1.,
        0.,
        -C * (x + y),
        C * (x - y),
        -z,
        1.,
    ]
}
fn glb() -> Vec<u8> {
    let mut buffer = Data {
        bin: vec![],
        views: vec![],
        accessors: vec![],
    };
    let p = buffer.float(
        &POS,
        "VEC3",
        Some((json!([-1.85, -1.0, 0.0]), json!([1.95, 1.65, 0.2]))),
    );
    let ji = buffer.uint(
        &[
            [0, 0, 0, 0],
            [0, 0, 0, 0],
            [0, 0, 0, 0],
            [1, 0, 0, 0],
            [1, 0, 0, 0],
            [1, 0, 0, 0],
        ],
        "VEC4",
    );
    let singly = [1., 0., 0., 0.];
    let w = buffer.float(
        &[singly, singly, singly, singly, singly, [0.5, 0.5, 0., 0.]],
        "VEC4",
        None,
    );
    let anchor = buffer.uint(&[[0], [1], [2]], "SCALAR");
    let lifted = buffer.uint(&[[3], [4], [5]], "SCALAR");
    let root = [0.2, 0.1, 0.];
    let begin = [0.75, 0.05, 0.];
    let stop = [0.75, 1.15, 0.];
    let world_child = [0.2 + C * (0.75 - 0.05), 0.1 + C * (0.75 + 0.05), 0.];
    let ib = buffer.float(&[inverse_z45(root), inverse_z45(world_child)], "MAT4", None);
    let times = buffer.float(&[[0.], [1.]], "SCALAR", Some((json!([0]), json!([1]))));
    let tr = buffer.float(&[begin, stop], "VEC3", None);
    // Original glTF rotates active +X, negative quaternion representation.
    let half = 27.5_f32.to_radians();
    let rt = buffer.float(
        &[[0., 0., 0., 1.], [-half.sin(), 0., 0., -half.cos()]],
        "VEC4",
        None,
    );
    let attr = json!({"POSITION":p,"JOINTS_0":ji,"WEIGHTS_0":w});
    let doc = json!({
        "asset":{"version":"2.0","generator":"Independent Kadrs noncommuting quaternion oracle"},
        "scene":0, "scenes":[{"nodes":[0,2]}],
        "nodes":[{"matrix":matrix_z45(root),"children":[1]},
                 {"translation":begin},{"mesh":0,"skin":0}],
        "meshes":[{"primitives":[
            {"attributes":attr,"indices":anchor,"material":0,"mode":4},
            {"attributes":attr,"indices":lifted,"material":1,"mode":4}
        ]}],
        "skins":[{"skeleton":0,"joints":[0,1],"inverseBindMatrices":ib}],
        "animations":[{"samplers":[
            {"input":times,"output":tr,"interpolation":"LINEAR"},
            {"input":times,"output":rt,"interpolation":"LINEAR"}
        ],"channels":[
            {"sampler":0,"target":{"node":1,"path":"translation"}},
            {"sampler":1,"target":{"node":1,"path":"rotation"}}
        ]}],
        "materials":[
            {"pbrMetallicRoughness":{"baseColorFactor":[0.007,0.77,0.94,1],"metallicFactor":0,"roughnessFactor":1}},
            {"pbrMetallicRoughness":{"baseColorFactor":[1,0.018,0.012,1],"metallicFactor":0,"roughnessFactor":1}}
        ],
        "accessors":buffer.accessors,"bufferViews":buffer.views,"buffers":[{"byteLength":buffer.bin.len()}],
    });
    let mut chunk = serde_json::to_vec(&doc).unwrap();
    chunk.resize(chunk.len().next_multiple_of(4), b' ');
    let total = 12 + 8 + chunk.len() + 8 + buffer.bin.len();
    let mut result = b"glTF".to_vec();
    result.extend(2_u32.to_le_bytes());
    result.extend((total as u32).to_le_bytes());
    result.extend((chunk.len() as u32).to_le_bytes());
    result.extend(b"JSON");
    result.extend(chunk);
    result.extend((buffer.bin.len() as u32).to_le_bytes());
    result.extend(b"BIN\0");
    result.extend(buffer.bin);
    result
}
fn ok(command: &mut Command) -> Vec<u8> {
    let out = command.output().unwrap();
    assert!(
        out.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut ffmpeg = Command::new(tools.ffmpeg());
    ffmpeg.args([
        "-nostdin",
        "-v",
        "error",
        "-filter_threads",
        "1",
        "-threads",
        "1",
    ]);
    ffmpeg
}

fn ffprobe(tools: &MediaTools) -> Command {
    Command::new(
        tools
            .ffmpeg()
            .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX)),
    )
}

fn ffmpeg_clip(tools: &MediaTools, fps: u32, video: &Path, sound: &Path) {
    ok(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            &format!("color=0x5C247D:s={}x{}:r={fps}:d=2", W, H),
            "-an",
            "-threads:v",
            "1",
            "-c:v",
            "ffv1",
        ])
        .arg(video));
    ok(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=0.25*sin(2*PI*430*t)|0.22*sin(2*PI*730*t):s=48000:d=2",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(sound));
}

fn frame_bytes(tools: &MediaTools, path: &Path) -> Vec<u8> {
    ok(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "rgb24",
        "-threads:v",
        "1",
        "-c:v",
        "rawvideo",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
}

fn pcm(tools: &MediaTools, path: &Path) -> Vec<u8> {
    ok(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:a:0",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))
}

fn assert_clock(tools: &MediaTools, path: &Path, fps: u32) {
    let v: Value = serde_json::from_slice(&ok(ffprobe(tools)
        .args(["-v","error","-select_streams","v:0","-show_entries",
               "stream=codec_name,width,height,avg_frame_rate,time_base,duration_ts:frame=best_effort_timestamp","-of","json"])
        .arg(path))).unwrap();
    let stream = &v["streams"][0];
    assert_eq!(stream["codec_name"], "h264");
    assert_eq!(stream["width"], W);
    assert_eq!(stream["height"], H);
    assert_eq!(stream["time_base"], format!("1/{fps}"));
    assert_eq!(stream["avg_frame_rate"], format!("{fps}/1"));
    assert_eq!(stream["duration_ts"], 2 * fps);
    let actual = v["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["best_effort_timestamp"].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(actual, (0..2 * u64::from(fps)).collect::<Vec<_>>());
    let a: Value = serde_json::from_slice(&ok(ffprobe(tools)
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=codec_name,channels,sample_rate,time_base,duration_ts",
            "-of",
            "json",
        ])
        .arg(path)))
    .unwrap();
    let stream = &a["streams"][0];
    assert_eq!(stream["codec_name"], "aac");
    assert_eq!(stream["channels"], 2);
    assert_eq!(stream["sample_rate"], "48000");
    assert_eq!(stream["time_base"], "1/48000");
    assert_eq!(stream["duration_ts"], 96_000_u64);
}

/// Infer both test tones from actual decoded stereo data, well away from AAC boundaries.
fn assert_tones(audio: &[u8]) {
    let projection = |channel: usize, hz: f64| {
        let (mut cos, mut sin) = (0., 0.);
        for (i, frame) in audio.chunks_exact(4).skip(24000).take(4800).enumerate() {
            let at = channel * 2;
            let sample = f64::from(i16::from_le_bytes([frame[at], frame[at + 1]])) / 32768.;
            let phase = i as f64 * std::f64::consts::TAU * hz / 48000.;
            cos += phase.cos() * sample;
            sin += phase.sin() * sample;
        }
        cos.hypot(sin) / 2400.
    };
    assert!(projection(0, 430.) > 0.19 && projection(1, 730.) > 0.17);
    assert!(projection(0, 730.) < 0.015 && projection(1, 430.) < 0.015);
}

const FIRST: RigOffsetKey = RigOffsetKey {
    time_us: 300_000,
    delta: [0.65, -0.25, 0.],
};
const LAST: RigOffsetKey = RigOffsetKey {
    time_us: 850_000,
    delta: [-0.10, 0.45, 0.],
};

fn authored_delta(us: f64) -> [f64; 2] {
    if us < 300_000. {
        [0.65 * (us / 300_000.), -0.25 * (us / 300_000.)]
    } else {
        let q = ((us - 300_000.) / 550_000.).min(1.0);
        [0.65 - 0.75 * q, -0.25 + 0.70 * q]
    }
}

fn rx(p: [f64; 3], a: f64) -> [f64; 3] {
    let (sin, cos) = a.to_radians().sin_cos();
    [p[0], cos * p[1] - sin * p[2], sin * p[1] + cos * p[2]]
}
fn rz(p: [f64; 3], a: f64) -> [f64; 3] {
    let (sin, cos) = a.to_radians().sin_cos();
    [cos * p[0] - sin * p[1], sin * p[0] + cos * p[1], p[2]]
}
fn plus(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|i| a[i] + b[i])
}
fn minus(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|i| a[i] - b[i])
}
fn outward(a: [f64; 3], b: [f64; 3]) -> f64 {
    minus(a, b).iter().map(|x| x * x).sum::<f64>().sqrt()
}

fn joint_origin(us: f64, amount: f64, offset: bool) -> [f64; 3] {
    let q = (us / 1e6).clamp(0., 1.) * amount;
    let [dx, dy] = if offset { authored_delta(us) } else { [0.; 2] };
    plus(
        [0.2, 0.1, 0.],
        rz([0.75 + dx, 0.05 + dy + 1.1 * q, 0.], 45.),
    )
}

fn manual_degrees(us: f64) -> f64 {
    if us < 250_000. {
        60. * (us / 250_000.)
    } else {
        60. + 50. * ((us - 250_000.) / 550_000.).min(1.0)
    }
}

/// Independent axis-angle/matrix oracle. The source and manual rotations do
/// not commute: deliberately compute both orders to prove the witness.
fn analytic_vertex(
    index: usize,
    us: f64,
    amount: f64,
    manual: f64,
    offset: bool,
    reversed: bool,
) -> [f64; 3] {
    let p = POS[index].map(f64::from);
    if index < 3 {
        return p;
    }
    let pivot = joint_origin(0., 0., false);
    let bind_local = rz(minus(p, pivot), -45.);
    let source = 55. * (us / 1e6).clamp(0., 1.) * amount;
    let rotated = if reversed {
        rz(rx(bind_local, source), manual)
    } else {
        rx(rz(bind_local, manual), source)
    };
    let skinned = plus(joint_origin(us, amount, offset), rz(rotated, 45.));
    let weight = if index == 5 { 0.5 } else { 1. };
    std::array::from_fn(|i| p[i] + (skinned[i] - p[i]) * weight)
}
fn screen(p: [f64; 3]) -> [f64; 2] {
    let focal = H as f64 / (2. * (30_f64.to_radians()).tan());
    [
        W as f64 / 2. + focal * p[0] / (5. - p[2]),
        H as f64 / 2. - focal * p[1] / (5. - p[2]),
    ]
}
fn signed_edge_distance(tri: [[f64; 2]; 3], x: f64, y: f64) -> f64 {
    // Imported input is CCW in world; screen Y flips it. Interior margin in physical pixels.
    (0..3)
        .map(|i| {
            let a = tri[i];
            let b = tri[(i + 1) % 3];
            let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
            ((x - a[0]) * dy - (y - a[1]) * dx) / dx.hypot(dy)
        })
        .fold(f64::INFINITY, f64::min)
}

fn verify_image(frame: &[u8], us: f64, manual: f64) -> [usize; 3] {
    let a = [0, 1, 2].map(|i| screen(analytic_vertex(i, us, 1., manual, true, false)));
    let b = [3, 4, 5].map(|i| screen(analytic_vertex(i, us, 1., manual, true, false)));
    let mut n = [0; 3];
    for y in 0..H {
        for x in 0..W {
            let ea = signed_edge_distance(a, x as f64 + 0.5, y as f64 + 0.5);
            let eb = signed_edge_distance(b, x as f64 + 0.5, y as f64 + 0.5);
            if ea.abs() < 2.5 || eb.abs() < 2.5 {
                continue;
            }
            let [r, g, b] = frame[(y * W + x) * 3..][..3] else {
                unreachable!()
            };
            assert!(
                !(ea > 0. && eb > 0.),
                "bad witness: stationary and deformed faces should be separate"
            );
            let what = if ea > 0. {
                1
            } else if eb > 0. {
                2
            } else {
                0
            };
            let matches = match what {
                1 => r < 110 && g > 140 && b > 160,
                2 => r > 180 && g < 105 && b < 105,
                0 => r < 65 && g < 65 && b < 65,
                _ => unreachable!(),
            };
            assert!(matches,"source_us={us}, manual={manual}, x={x}, y={y}, expected class {what}, observed RGB {r},{g},{b}");
            n[what] += 1;
        }
    }
    assert!(
        n[0] > 8250 && n[1] > 10 && n[2] > 35,
        "insufficient picture witnesses: {n:?}"
    );
    n
}

fn write_mp4(tools: &MediaTools, timeline: &Timeline, out: &Path) {
    let mut settings = ExportSettings::from_timeline(timeline);
    settings.video_rate = VideoRate::Crf(0);
    render_with_settings(tools, timeline, out, &settings, |_| {}).unwrap();
    assert_clock(tools, out, settings.fps);
}

fn z(us: u32, degrees: f32) -> RigRotationKey {
    RigRotationKey::from_axis_angle(us, [0., 0., 1.], degrees).unwrap()
}

#[test]
fn parent_and_source_then_manual_product_joint_origin_short_arc_and_sign() {
    let t = tempfile::tempdir().unwrap();
    let donor = t
        .path()
        .join("Original rotated-matrix parent plus imported X.glb");
    let source = glb();
    fs::write(&donor, &source).unwrap();
    let guard = AtomicBool::new(false);
    let imp = import_scene_glb(&donor, &guard).unwrap();
    let mut rig = imp.rig.unwrap();
    let root = rig.joints[0].node;
    let child = rig.joints[1].node;
    assert_ne!(child, root);
    let checksum = serde_json::to_vec(&rig).unwrap();
    assert_eq!(imp.mesh.positions.len(), 6);
    assert_eq!(imp.mesh.triangles.len(), 2);
    let originals = imp.mesh.positions.clone();
    let mut doc = kadrs::scene3d::SceneDocument::default();
    doc.objects.clear();
    let (mid, oid) = doc
        .insert_skin(imp.mesh.clone(), rig.clone(), "Affinely parented hinge")
        .unwrap();
    doc.set_rig_joint_offset_key(mid, child, FIRST).unwrap();
    doc.set_rig_joint_offset_key(mid, child, LAST).unwrap();
    doc.set_rig_joint_rotation_key(mid, child, z(800_000, 110.))
        .unwrap();
    doc.set_rig_joint_rotation_key(mid, child, z(250_000, 60.))
        .unwrap();
    let before = doc.clone();
    assert!(
        doc.set_rig_joint_rotation_key(mid, root, z(250_000, 10.))
            .is_err(),
        "an affine matrix-authored joint must reject rotation key"
    );
    assert!(doc
        .set_rig_joint_rotation_key(
            mid,
            child,
            RigRotationKey {
                time_us: 300_000,
                rotation_xyzw: [0.; 4]
            }
        )
        .is_err());
    assert!(doc
        .set_rig_joint_rotation_key(
            mid,
            child,
            RigRotationKey {
                time_us: 300_000,
                rotation_xyzw: [0., 0., 0., 2.]
            }
        )
        .is_err());
    assert!(doc
        .set_rig_joint_rotation_key(mid, child, z(4_000_001, 90.))
        .is_err());
    assert_eq!(
        doc, before,
        "invalid authoring cannot mutate a valid resource"
    );

    let mut rejects_reversed = 0usize;
    for amount in [0_f32, 0.35, 1.] {
        rig.motion_amount = amount;
        let offsets = doc.mesh_rig_offsets[&mid].as_ref();
        let rotations = doc.mesh_rig_rotations[&mid].as_ref();
        for us in [
            0.,
            125_000.0,
            250_000.0,
            333_333.333_333,
            833_333.333_333,
            850_000.,
            1_250_000.,
        ] {
            let plain = rig
                .skin_mesh_with_offsets(&imp.mesh, us, Some(offsets), &guard)
                .unwrap();
            let edited = rig
                .skin_mesh_with_layers(&imp.mesh, us, Some(offsets), Some(rotations), &guard)
                .unwrap();
            let via_none = rig
                .skin_mesh_with_layers(&imp.mesh, us, Some(offsets), None, &guard)
                .unwrap();
            assert_eq!(
                plain, via_none,
                "old skin_mesh delegation must remain exact"
            );
            assert_eq!(edited.triangles, imp.mesh.triangles);
            let amt = f64::from(amount);
            let deg = manual_degrees(us);
            let (origin, points) = rig
                .joint_world_axes_with_layers(child, us, Some(offsets), Some(rotations), &guard)
                .unwrap();
            let (source_origin, _) = rig
                .joint_world_axes_with_layers(child, us, Some(offsets), None, &guard)
                .unwrap();
            assert_eq!(
                origin, source_origin,
                "a joint's own manual rotation cannot move its translation column"
            );
            assert!(outward(joint_origin(us, amt, true), origin.map(f64::from)) < 2e-5);
            let imported = 55. * (us / 1e6).clamp(0., 1.) * amt;
            for (i, p) in points.into_iter().enumerate() {
                let mut v = [0.; 3];
                v[i] = 1.;
                let want = plus(
                    joint_origin(us, amt, true),
                    rz(rx(rz(v, deg), imported), 45.),
                );
                assert!(
                    outward(want, p.map(f64::from)) < 2e-5,
                    "actual joint axis endpoint {i} drifted"
                );
            }
            for (i, p) in originals.iter().enumerate() {
                let v = POS
                    .iter()
                    .position(|q| q == p)
                    .expect("raw rig must retain original glTF vertices");
                for (mesh, manual) in [(&plain, 0.), (&edited, deg)] {
                    let wanted = analytic_vertex(v, us, amt, manual, true, false);
                    let got = mesh.positions[i].map(f64::from);
                    assert!(outward(got,wanted)<2e-5,
                            "amount={amount}, us={us}, vertex={v}, manual={manual}, got {got:?}, expected {wanted:?}");
                    if v >= 3 && amt == 1. && manual != 0. && us >= 333_333. {
                        let wrong = analytic_vertex(v, us, amt, manual, true, true);
                        let dist = outward(got, wrong);
                        assert!(
                            dist > 0.055,
                            "fixture cannot falsify reversed quaternion order at {v}: {dist}"
                        );
                        rejects_reversed += 1;
                    }
                }
            }
        }
    }
    assert!(rejects_reversed >= 9);

    // Put the evaluated origin just inside the right frustum plane. Its
    // true +Z endpoint is outside; its line intersects x=1 at the closed
    // form below. Moving the origin outside hides all guide geometry.
    let mut edge = before.clone();
    edge.camera = SceneCamera {
        position: [0., 0., 5.],
        target: [0.; 3],
        fov_y_degrees: 60.,
    };
    let (selected, time_us) = (SceneTime::at_ms(833), 833_000.);
    let at = joint_origin(time_us, 1., true);
    let focus = H as f64 / (2. * 30_f64.to_radians().tan());
    let shift = 5. * W as f64 / (2. * focus) - 0.2 - at[0];
    edge.objects[0].transform.translation[0] = shift as f32;
    let (actual_origin, actual_ends) =
        project_rig_joint_axes(&edge, selected, oid, child, W as u32, H as u32, &guard)
            .unwrap()
            .expect("project the visible rig origin");
    let origin = plus(at, [shift, 0., 0.]);
    let direction = rz(
        rx(
            rz([0., 0., 1.], manual_degrees(time_us)),
            55. * time_us / 1e6,
        ),
        45.,
    );
    let ends = plus(origin, direction);
    let [base_x, base_y] = screen(origin);
    let [tip_x, tip_y] = screen(ends);
    assert!(tip_x > W as f64 && base_x < W as f64);
    let crossing = (W as f64 - base_x) / (tip_x - base_x);
    let end_y = (base_y + (tip_y - base_y) * crossing) / H as f64;
    let tip = actual_ends[2].expect("right-clipped +Z guide reaches the border");
    assert!((f64::from(tip[0]) - 1.).abs() < 2e-6 && (f64::from(tip[1]) - end_y).abs() < 2e-6);
    assert!((f64::from(actual_origin[0]) - base_x / W as f64).abs() < 2e-6);
    edge.objects[0].transform.translation[0] += 0.5;
    assert!(
        project_rig_joint_axes(&edge, selected, oid, child, W as u32, H as u32, &guard)
            .unwrap()
            .is_none()
    );
    eprintln!(
        "true projected +Z clips at normalized (1,{end_y:.8}); offscreen origin has no editor axes"
    );

    // Independent sign/shortest tests on a bind-only imported source.
    let mut wrap = before.clone();
    assert!(wrap
        .remove_rig_joint_rotation_key(mid, child, 250_000)
        .unwrap());
    assert!(wrap
        .remove_rig_joint_rotation_key(mid, child, 800_000)
        .unwrap());
    assert!(wrap.mesh_rig_rotations.is_empty());
    assert!(!wrap
        .remove_rig_joint_rotation_key(mid, child, 800_000)
        .unwrap());
    assert_eq!(wrap.mesh_rig_offsets, before.mesh_rig_offsets);
    wrap.set_rig_joint_rotation_key(mid, child, z(250_000, 179.))
        .unwrap();
    wrap.set_rig_joint_rotation_key(mid, child, z(750_000, -179.))
        .unwrap();
    rig.motion_amount = 0.;
    let wrap_tracks = wrap.mesh_rig_rotations[&mid].as_ref();
    let midpoint = rig
        .skin_mesh_with_layers(&imp.mesh, 500_000., None, Some(wrap_tracks), &guard)
        .unwrap();
    for (i, p) in originals.iter().enumerate() {
        let v = POS.iter().position(|q| q == p).unwrap();
        assert!(
            outward(
                midpoint.positions[i].map(f64::from),
                analytic_vertex(v, 500_000., 0., 180., false, false)
            ) < 2e-5
        );
    }
    let mut sign = wrap.clone();
    sign.remove_rig_joint_rotation_key(mid, child, 250_000)
        .unwrap();
    sign.remove_rig_joint_rotation_key(mid, child, 750_000)
        .unwrap();
    let a = z(0, 37.);
    let inverse_sign = RigRotationKey {
        time_us: 1_000_000,
        rotation_xyzw: a.rotation_xyzw.map(|x| -x),
    };
    sign.set_rig_joint_rotation_key(mid, child, a).unwrap();
    sign.set_rig_joint_rotation_key(mid, child, inverse_sign)
        .unwrap();
    let signed = sign.mesh_rig_rotations[&mid].as_ref();
    let p0 = rig
        .skin_mesh_with_layers(&imp.mesh, 0., None, Some(signed), &guard)
        .unwrap();
    let p1 = rig
        .skin_mesh_with_layers(&imp.mesh, 579_000., None, Some(signed), &guard)
        .unwrap();
    for (left, right) in p0.positions.iter().zip(p1.positions) {
        assert!(outward(left.map(f64::from), right.map(f64::from)) < 2e-6);
    }
    assert_eq!(
        serde_json::to_vec(doc.mesh_rigs[&mid].as_ref()).unwrap(),
        checksum
    );
    assert_eq!(imp.mesh.positions, originals);
    assert_eq!(fs::read(&donor).unwrap(), source);
}
#[test]
fn noncommuting_rotation_two_trimmed_s1_actual_24_60_120_preserves_old_xyz_picture_and_audio() {
    let tools = MediaTools::discover().expect("real FFmpeg and ffprobe needed");
    let t = tempfile::tempdir().unwrap();
    let guard = AtomicBool::new(false);
    let donor = t.path().join("Original selected source rig.glb");
    fs::write(&donor, glb()).unwrap();
    let imp = import_scene_glb(&donor, &guard).unwrap();
    let rig = imp.rig.unwrap();
    let child = rig.joints[1].node;
    fs::remove_file(&donor).unwrap();

    for fps in [24, 60, 120] {
        let d = t.path().join(fps.to_string());
        fs::create_dir(&d).unwrap();
        let movie = d.join("ordinary video.mkv");
        let tone = d.join("original independent A1.wav");
        ffmpeg_clip(&tools, fps, &movie, &tone);
        let mut project = Timeline::default();
        project.base.width = W as u32;
        project.base.height = H as u32;
        project.base.fps = fps;
        project.append_video(tools.probe(&movie).unwrap()).unwrap();
        let aid = project.fresh_id().unwrap();
        project.audio.push(AudioClip {
            id: aid,
            path: tone,
            source_duration_ms: 2000,
            in_ms: 0,
            out_ms: 2000,
            start_ms: 0,
            gain: 1.,
            track: 0,
        });
        let plain = d.join("Without S1.mp4");
        write_mp4(&tools, &project, &plain);

        let sid = project
            .new_scene_3d("Affine parent and manual joint key".into())
            .unwrap();
        let mut doc = project.scenes3d[&sid].clone();
        doc.objects.clear();
        doc.camera = SceneCamera {
            position: [0., 0., 5.],
            target: [0.; 3],
            fov_y_degrees: 60.,
        };
        doc.light.intensity = 0.;
        doc.light.ambient = 1.;
        doc.background = [19, 20, 21];
        let (mid, oid) = doc
            .insert_skin(imp.mesh.clone(), rig.clone(), "Original affine hinge")
            .unwrap();
        assert_eq!(
            doc.objects.iter().find(|o| o.id == oid).unwrap().primitive,
            ScenePrimitive::Mesh(mid)
        );
        doc.set_rig_joint_offset_key(mid, child, FIRST).unwrap();
        doc.set_rig_joint_offset_key(mid, child, LAST).unwrap();
        project.update_scene_3d(sid, doc).unwrap();
        project.add_scene_clip(sid, 250, 125, 500).unwrap(); // programme [250,625)
        project.add_scene_clip(sid, 1000, 500, 1000).unwrap(); // programme [1000,1500)
        let before_file = d.join("Earlier manual XYZ alone v22.kadrs");
        project.save(&before_file).unwrap();
        let authored_file = fs::read(&before_file).unwrap();
        let on_disk: Value = serde_json::from_slice(&authored_file).unwrap();
        assert_eq!(on_disk["version"], 22);
        assert!(!String::from_utf8_lossy(&authored_file).contains("mesh_rig_rotations"));
        let mut reopening = Timeline::load(&before_file).unwrap();
        assert_eq!(project.scenes3d, reopening.scenes3d);
        let a = d.join("Source only.mp4");
        write_mp4(&tools, &reopening, &a);

        let raw_source =
            serde_json::to_vec(reopening.scenes3d[&sid].mesh_rigs[&mid].as_ref()).unwrap();
        let mut edit = reopening.scenes3d[&sid].clone();
        let old_rev = edit.revision;
        edit.set_rig_joint_rotation_key(mid, child, z(250_000, 60.))
            .unwrap();
        edit.set_rig_joint_rotation_key(mid, child, z(800_000, 110.))
            .unwrap();
        reopening.update_scene_3d(sid, edit).unwrap();
        assert_eq!(reopening.scenes3d[&sid].revision, old_rev + 1);
        assert_eq!(
            reopening.scenes3d[&sid].mesh_assets,
            project.scenes3d[&sid].mesh_assets
        );
        assert_eq!(
            serde_json::to_vec(reopening.scenes3d[&sid].mesh_rigs[&mid].as_ref()).unwrap(),
            raw_source
        );
        assert_eq!(
            reopening.scenes3d[&sid].mesh_rig_offsets,
            project.scenes3d[&sid].mesh_rig_offsets
        );
        assert_eq!(reopening.scene_clips, project.scene_clips);
        assert_eq!(reopening.audio, project.audio);
        assert_eq!(fs::read(&before_file).unwrap(), authored_file);
        assert!(!donor.exists());

        let relocated = d.join("Autonomous project");
        let receipt = write_portable_copy(&reopening, &relocated, &guard).unwrap();
        assert_eq!(
            receipt.assets, 2,
            "embedded GLB skin/animation is not a third portable file"
        );
        assert_eq!(verify_portable_copy(&relocated, &guard).unwrap(), receipt);
        let file = fs::read(&receipt.project_file).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&file).unwrap()["version"],
            23
        );
        assert!(!String::from_utf8_lossy(&file).contains("Original selected source rig.glb"));
        let portable = Timeline::load(&receipt.project_file).unwrap();
        assert_eq!(portable.scenes3d, reopening.scenes3d);
        assert_eq!(portable.scene_clips, project.scene_clips);
        assert!(portable.base.clips[0].media.path.starts_with(&relocated));
        assert!(portable.audio[0].path.starts_with(&relocated));
        let stopped = d.join("Cancelled result.mp4");
        assert!(
            render_cancelable(&tools, &portable, &stopped, &AtomicBool::new(true), |_| {}).is_err()
        );
        assert!(
            !stopped.exists(),
            "pre-canceled compositor may not publish a file"
        );
        let b = d.join("Joint-local manual rotation.mp4");
        write_mp4(&tools, &portable, &b);

        // Delete both rotations in a disposable copy: earlier XYZ and rig are preserved.
        let mut remove = portable.clone();
        let mut changed = remove.scenes3d[&sid].clone();
        assert!(changed
            .remove_rig_joint_rotation_key(mid, child, 250_000)
            .unwrap());
        assert!(changed
            .remove_rig_joint_rotation_key(mid, child, 800_000)
            .unwrap());
        remove.update_scene_3d(sid, changed).unwrap();
        let after_remove = d.join("No manual keys.kadrs");
        remove.save(&after_remove).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&after_remove).unwrap()).unwrap()["version"],
            22
        );
        assert!(Timeline::load(&after_remove).unwrap().scenes3d[&sid]
            .mesh_rig_rotations
            .is_empty());

        assert_eq!(
            remove.scenes3d[&sid].mesh_rig_offsets,
            project.scenes3d[&sid].mesh_rig_offsets
        );
        let back_out = d.join("Rotation removed.mp4");
        write_mp4(&tools, &Timeline::load(&after_remove).unwrap(), &back_out);
        assert!(
            fs::read(&back_out).unwrap() == fs::read(&a).unwrap(),
            "deleting only rotation must restore historical v22 MP4 exact bytes"
        );

        let audio = pcm(&tools, &plain);
        assert_tones(&audio);
        assert_eq!(
            pcm(&tools, &a),
            audio,
            "adding original 3D source must not alter audio"
        );
        assert_eq!(
            pcm(&tools, &b),
            audio,
            "adding manual joint rotation must not alter audio"
        );

        let r0 = frame_bytes(&tools, &plain);
        let ra = frame_bytes(&tools, &a);
        let rb = frame_bytes(&tools, &b);
        let stride = W * H * 3;
        assert_eq!(r0.len(), stride * 2 * fps as usize);
        assert_eq!(r0.len(), ra.len());
        assert_eq!(r0.len(), rb.len());
        let (l0, l1, r0i, r1i) = match fps {
            24 => (6, 15, 24, 36),
            60 => (15, 38, 60, 90),
            120 => (30, 75, 120, 180),
            _ => unreachable!(),
        };
        let mut strong = 0;
        let mut witnesses = 0;
        for i in 0..2 * fps as usize {
            let (o, a, b) = (
                &r0[i * stride..][..stride],
                &ra[i * stride..][..stride],
                &rb[i * stride..][..stride],
            );
            let (start, trim, stop) = if (l0..l1).contains(&i) {
                (l0, 125_000., 500_000.)
            } else if (r0i..r1i).contains(&i) {
                (r0i, 500_000., 1_000_000.)
            } else {
                assert!(
                    a == b && b == o,
                    "ordinary V1 pixels differ at frame {i}, outside both S1 spans"
                );
                continue;
            };
            // Rational output-frame time from the actual source trim, independent of production clock.
            let at = (trim + (i - start) as f64 * 1e6 / f64::from(fps)).min(stop);
            let n = verify_image(b, at, manual_degrees(at));
            verify_image(a, at, 0.);
            let diffs = a
                .iter()
                .zip(b)
                .filter(|(l, r)| l.abs_diff(**r) > 30)
                .count();
            assert!(
                diffs > 70,
                "insufficient visible displacement at frame {i}: {diffs}"
            );
            strong += 1;
            witnesses += n.iter().sum::<usize>();
            if i == l0 || i == r0i {
                eprintln!("{fps} fps / programme frame {i} / source {at} us / bg,stationary,deformed {n:?}");
            }
        }
        assert_eq!(strong, l1 - l0 + r1i - r0i);
        eprintln!("{fps} fps / {} exact program timestamps / {strong} moved-only-in-S1 frames / {witnesses} independent RGB witnesses / {} identical stereo PCM bytes",2*fps,audio.len());
    }
}
