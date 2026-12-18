//! Independent GLB rig admission -> analytic skinning -> actual MP4 and relative reopen.
use kadrs::catalog_portable::{verify_portable_copy, write_portable_copy};
use kadrs::compose::render_with_settings;
use kadrs::export_settings::{ExportSettings, VideoRate};
use kadrs::glb_import::{import_glb, import_scene_glb};
use kadrs::media::MediaTools;
use kadrs::scene3d::{SceneCamera, ScenePrimitive};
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
    [0.1, -0.60, 0.2],
    [1.45, -0.55, 0.2],
    [0.5, 1.15, 0.2],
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

fn inverse_translation([x, y, z]: [f32; 3]) -> [f32; 16] {
    [
        1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., -x, -y, -z, 1.,
    ]
}

fn glb(cubic: bool) -> Vec<u8> {
    let mut buffer = Data {
        bin: vec![],
        views: vec![],
        accessors: vec![],
    };
    let p = buffer.float(
        &POS,
        "VEC3",
        Some((json!([-1.85, -0.65, 0.0]), json!([1.45, 1.15, 0.2]))),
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
    let ib = buffer.float(
        &[
            inverse_translation([0.2, 0.1, 0.]),
            inverse_translation([0.95, 0.15, 0.]),
        ],
        "MAT4",
        None,
    );
    let times = buffer.float(&[[0.], [1.]], "SCALAR", Some((json!([0]), json!([1]))));
    let begin = [0.75, 0.05, 0.];
    let stop = [0.75, 1.15, 0.];
    let tr = if cubic {
        buffer.float(
            &[[0.; 3], begin, [0.; 3], [0.; 3], stop, [0.; 3]],
            "VEC3",
            None,
        )
    } else {
        buffer.float(&[begin, stop], "VEC3", None)
    };
    // Negative representation of +90 degrees: a non-shortest interpolation turns the wrong way.
    let m = -std::f32::consts::FRAC_1_SQRT_2;
    let rt = buffer.float(&[[0., 0., 0., 1.], [0., 0., m, m]], "VEC4", None);
    let attr = json!({"POSITION":p,"JOINTS_0":ji,"WEIGHTS_0":w});
    let doc = json!({
        "asset":{"version":"2.0","generator":"Independent Kadrs CPU skin oracle"},
        "scene":0, "scenes":[{"nodes":[0,2]}],
        "nodes":[{"translation":[0.2,0.1,0],"children":[1]},
                 {"translation":begin},{"mesh":0,"skin":0}],
        "meshes":[{"primitives":[
            {"attributes":attr,"indices":anchor,"material":0,"mode":4},
            {"attributes":attr,"indices":lifted,"material":1,"mode":4}
        ]}],
        "skins":[{"skeleton":0,"joints":[0,1],"inverseBindMatrices":ib}],
        "animations":[{"samplers":[
            {"input":times,"output":tr,"interpolation":if cubic {"CUBICSPLINE"} else {"LINEAR"}},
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

/// Closed form for a stationary root and a child rotating about the authored
/// global bind pivot (0.95,0.15,0). Not a call to Kadrs matrix/interpolation code.
fn analytic_vertex(index: usize, time_us: f64, amount: f64) -> [f64; 3] {
    let p = POS[index].map(f64::from);
    if index < 3 {
        return p;
    }
    let q = (time_us / 1e6).clamp(0., 1.) * amount;
    let (sin, cos) = (std::f64::consts::FRAC_PI_2 * q).sin_cos();
    let (x, y) = (p[0] - 0.95, p[1] - 0.15);
    let skinned = [
        0.95 + cos * x - sin * y,
        0.15 + sin * x + cos * y + 1.1 * q,
        p[2],
    ];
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

fn verify_image(frame: &[u8], time_us: f64, amount: f64) -> [usize; 3] {
    let a = [0, 1, 2].map(|i| screen(analytic_vertex(i, time_us, amount)));
    let b = [3, 4, 5].map(|i| screen(analytic_vertex(i, time_us, amount)));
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
                "bad witness: anchored and moving faces should be separate"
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
            assert!(matches,"source_us={time_us}, amount={amount}, x={x}, y={y}, expected class {what}, observed RGB {r},{g},{b}");
            n[what] += 1;
        }
    }
    assert!(
        n[0] > 8500 && n[1] == 25 && n[2] > 40,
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

#[test]
fn imported_two_joint_rig_matches_independent_math_at_fractional_and_held_source_time() {
    let t = tempfile::tempdir().unwrap();
    let guard = AtomicBool::new(false);
    let donor = t.path().join("Original Joint Hinge.glb");
    let src = glb(false);
    fs::write(&donor, &src).unwrap();
    // v29 compatibility path remains a closed static parser.
    assert!(import_glb(&donor, &guard).is_err());
    let imp = import_scene_glb(&donor, &guard).unwrap();
    let mut rig = imp
        .rig
        .expect("positive import must preserve skin and channels");
    assert_eq!(rig.joints.len(), 2);
    assert_eq!(rig.animation.len(), 2);
    assert_eq!(imp.mesh.positions.len(), 6);
    assert_eq!(imp.mesh.triangles.len(), 2);
    assert_eq!(rig.influences.len(), 6);
    assert_eq!(fs::read(&donor).unwrap(), src);
    let original_positions = imp.mesh.positions.clone();
    for amount in [0_f32, 0.35, 1.] {
        rig.motion_amount = amount;
        for at in [
            0.,
            125_000.0,
            333_333.333_333,
            833_333.333_333,
            1_000_000.,
            1_250_000.,
        ] {
            let deformed = rig.skin_mesh(&imp.mesh, at, &guard).unwrap();
            assert_eq!(
                deformed.triangles, imp.mesh.triangles,
                "deformation cannot rebake topology"
            );
            for (i, p) in original_positions.iter().enumerate() {
                let authored = POS
                    .iter()
                    .position(|q| q == p)
                    .expect("import must keep the original rigged local position");
                let wanted = analytic_vertex(authored, at, f64::from(amount));
                for (observed, expected) in deformed.positions[i].into_iter().zip(wanted) {
                    assert!((f64::from(observed)-expected).abs()<2e-5,
                            "motion {amount}, time {at}, vertex {authored}, got {observed}, expected {expected}");
                }
            }
        }
    }
    assert_eq!(imp.mesh.positions, original_positions);
    let bad = t.path().join("unsupported-cubic.glb");
    fs::write(&bad, glb(true)).unwrap();
    let err = import_scene_glb(&bad, &guard).unwrap_err();
    eprintln!("targeted real cubic-GLB refusal: {err:#}");
}

#[test]
fn two_linked_rigged_s1_trim_clocks_and_original_av_stay_exact_in_actual_24_60_120_exports() {
    let tools = MediaTools::discover().expect("real FFmpeg and ffprobe needed");
    let t = tempfile::tempdir().unwrap();
    let guard = AtomicBool::new(false);
    let donor = t.path().join("Original source rig.glb");
    fs::write(&donor, glb(false)).unwrap();
    let imp = import_scene_glb(&donor, &guard).unwrap();
    let rig = imp.rig.unwrap();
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
            .new_scene_3d("Absolute bind and trimmed scene clock".into())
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
            .insert_skin(imp.mesh.clone(), rig.clone(), "Original hinge")
            .unwrap();
        doc.set_rig_motion_amount(mid, 0.).unwrap();
        assert_eq!(
            doc.objects.iter().find(|o| o.id == oid).unwrap().primitive,
            ScenePrimitive::Mesh(mid)
        );
        project.update_scene_3d(sid, doc).unwrap();
        project.add_scene_clip(sid, 250, 125, 500).unwrap(); // programme [250,625)
        project.add_scene_clip(sid, 1000, 500, 1000).unwrap(); // programme [1000,1500)
        let before_file = d.join("Bind pose.kadrs");
        project.save(&before_file).unwrap();
        let authored_file = fs::read(&before_file).unwrap();
        let on_disk: Value = serde_json::from_slice(&authored_file).unwrap();
        assert_eq!(on_disk["version"], 21);
        assert!(!String::from_utf8_lossy(&authored_file).contains("Original source rig.glb"));
        let mut reopening = Timeline::load(&before_file).unwrap();
        assert_eq!(project.scenes3d, reopening.scenes3d);
        let a = d.join("Bind.mp4");
        write_mp4(&tools, &reopening, &a);

        let mut edit = reopening.scenes3d[&sid].clone();
        let old_rev = edit.revision;
        edit.set_rig_motion_amount(mid, 1.).unwrap();
        reopening.update_scene_3d(sid, edit).unwrap();
        assert_eq!(reopening.scenes3d[&sid].revision, old_rev + 1);
        assert_eq!(
            reopening.scenes3d[&sid].mesh_assets,
            project.scenes3d[&sid].mesh_assets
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
        let portable = Timeline::load(&receipt.project_file).unwrap();
        assert_eq!(portable.scenes3d, reopening.scenes3d);
        assert_eq!(portable.scene_clips, project.scene_clips);
        assert!(portable.base.clips[0].media.path.starts_with(&relocated));
        assert!(portable.audio[0].path.starts_with(&relocated));
        let b = d.join("Animated after relocation.mp4");
        write_mp4(&tools, &portable, &b);

        let audio = pcm(&tools, &plain);
        assert_tones(&audio);
        assert_eq!(
            pcm(&tools, &a),
            audio,
            "adding bind-only skin cannot alter audio"
        );
        assert_eq!(
            pcm(&tools, &b),
            audio,
            "enabling animated skin through relocated project cannot alter audio"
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
            assert!(at >= trim);
            let n = verify_image(b, at, 1.);
            verify_image(a, at, 0.);
            let diffs = a
                .iter()
                .zip(b)
                .filter(|(l, r)| l.abs_diff(**r) > 30)
                .count();
            assert!(
                diffs > 100,
                "insufficient visible displacement at frame {i}: {diffs}"
            );
            strong += 1;
            witnesses += n.iter().sum::<usize>();
            if i == l0 || i == r0i {
                eprintln!("{fps} fps / programme frame {i} / authored source {at} us / bg,stationary,lifted {n:?}");
            }
        }
        assert_eq!(strong, l1 - l0 + r1i - r0i);
        eprintln!("{fps} fps / {} exact program timestamps / {strong} animated-only-in-S1 frames / {witnesses} independently classified RGB pixels / {} identical stereo PCM bytes",2*fps,audio.len());
    }
}
