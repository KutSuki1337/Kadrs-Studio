//! Independent GLB -> editable S1 -> actual FFmpeg export proof.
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
const FRONT: [[f32; 3]; 3] = [[-1.35, -0.85, 0.], [1.35, -0.70, 0.], [-0.65, 1.15, 0.]];
const REAR: [[f32; 3]; 3] = [[-1.05, -1.05, 0.], [1.85, -0.75, 0.], [1.10, 1.45, 0.]];
const PARENT: [f32; 3] = [0.15, 0.10, 0.];
const SCALE: [f32; 3] = [1.2, 1.05, 1.0];
const FRONT_OFF: [f32; 3] = [0.125, -0.125, 0.55];
const REAR_OFF: [f32; 3] = [-0.10, 0.0, 0.0];
const EDIT_X: f32 = 1.25;

#[derive(Clone, Copy)]
enum Input {
    Valid,
    External,
    IndexOutside,
    Skinned,
}

fn fixture(which: Input) -> Vec<u8> {
    let mut binary = Vec::new();
    for vertex in FRONT.into_iter().chain(REAR) {
        for coord in vertex {
            binary.extend_from_slice(&coord.to_le_bytes());
        }
    }
    let final_index: u16 = if matches!(which, Input::IndexOutside) {
        7
    } else {
        2
    };
    for index in [0_u16, 1, final_index] {
        binary.extend_from_slice(&index.to_le_bytes());
    }
    binary.resize(80, 0);
    // Front is serialized first; an implementation that simply paints in this order
    // draws the more distant rear face over it in the overlap.
    let mut document = json!({
        "asset":{"version":"2.0","generator":"Kadrs independent mesh QA"},
        "scene":0, "scenes":[{"nodes":[0]}],
        "nodes":[
            {"translation":PARENT,"scale":SCALE,"children":[1,2]},
            {"mesh":0,"translation":FRONT_OFF},
            {"mesh":1,"translation":REAR_OFF}
        ],
        "meshes":[
            {"primitives":[{"attributes":{"POSITION":0},"indices":2,"material":0,"mode":4}]},
            {"primitives":[{"attributes":{"POSITION":1},"indices":2,"material":1,"mode":4}]}
        ],
        "materials":[
            {"pbrMetallicRoughness":{"baseColorFactor":[1,0.018,0.012,1],"metallicFactor":0,"roughnessFactor":1}},
            {"pbrMetallicRoughness":{"baseColorFactor":[0.007,0.77,0.94,1],"metallicFactor":0,"roughnessFactor":1}}
        ],
        "buffers":[{"byteLength":80}],
        "bufferViews":[
            {"buffer":0,"byteOffset":0,"byteLength":36},
            {"buffer":0,"byteOffset":36,"byteLength":36},
            {"buffer":0,"byteOffset":72,"byteLength":6}
        ],
        "accessors":[
            {"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[-1.35,-0.85,0],"max":[1.35,1.15,0]},
            {"bufferView":1,"componentType":5126,"count":3,"type":"VEC3","min":[-1.05,-1.05,0],"max":[1.85,1.45,0]},
            {"bufferView":2,"componentType":5123,"count":3,"type":"SCALAR"}
        ]
    });
    if matches!(which, Input::External) {
        // Retain a completely valid internal BIN chunk and declare one additional URI
        // buffer. The parser must reject the URI itself, not just missing BIN.
        document["buffers"]
            .as_array_mut()
            .unwrap()
            .push(json!({"byteLength":8,"uri":"must-not-read.bin"}));
    }
    if matches!(which, Input::Skinned) {
        // Genuine core one-joint binding with ordinary U8 indices and unit weights.
        binary.extend([0_u8; 12]);
        for weight in [1_f32, 0., 0., 0.].into_iter().cycle().take(12) {
            binary.extend_from_slice(&weight.to_le_bytes());
        }
        document["buffers"][0]["byteLength"] = json!(binary.len());
        document["bufferViews"].as_array_mut().unwrap().extend([
            json!({"buffer":0,"byteOffset":80,"byteLength":12}),
            json!({"buffer":0,"byteOffset":92,"byteLength":48}),
        ]);
        document["accessors"].as_array_mut().unwrap().extend([
            json!({"bufferView":3,"componentType":5121,"count":3,"type":"VEC4"}),
            json!({"bufferView":4,"componentType":5126,"count":3,"type":"VEC4"}),
        ]);
        document["meshes"][0]["primitives"][0]["attributes"]["JOINTS_0"] = json!(3);
        document["meshes"][0]["primitives"][0]["attributes"]["WEIGHTS_0"] = json!(4);
        document["nodes"][1]["skin"] = json!(0);
        document["nodes"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"Original joint"}));
        document["scenes"][0]["nodes"] = json!([0, 3]);
        document["skins"] = json!([{"joints":[3],"skeleton":3}]);
    }
    let mut chunk = serde_json::to_vec(&document).unwrap();
    chunk.resize(chunk.len().next_multiple_of(4), b' ');
    let total = 12 + 8 + chunk.len() + 8 + binary.len();
    let mut result = b"glTF".to_vec();
    result.extend(2_u32.to_le_bytes());
    result.extend((total as u32).to_le_bytes());
    result.extend((chunk.len() as u32).to_le_bytes());
    result.extend(b"JSON");
    result.extend(chunk);
    result.extend((binary.len() as u32).to_le_bytes());
    result.extend(b"BIN\0");
    result.extend(binary);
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

fn screen_triangle(points: [[f32; 3]; 3], shift: [f32; 3], edit: f32) -> [[f64; 2]; 3] {
    // Independent centered +Z-camera analytic projection. No engine utility is used.
    let f = H as f64 / (2. * (60_f64.to_radians() / 2.).tan());
    points.map(|p| {
        let world: [f32; 3] = std::array::from_fn(|i| (p[i] + shift[i]) * SCALE[i] + PARENT[i]);
        [
            W as f64 / 2. + f * f64::from(world[0] + edit) / (5. - f64::from(world[2])),
            H as f64 / 2. - f * f64::from(world[1]) / (5. - f64::from(world[2])),
        ]
    })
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

fn assert_image(frame: &[u8], edit: f32) {
    let front = screen_triangle(FRONT, FRONT_OFF, edit);
    let rear = screen_triangle(REAR, REAR_OFF, edit);
    let mut counts = [0usize; 4];
    for y in 0..H {
        for x in 0..W {
            let df = signed_edge_distance(front, x as f64 + 0.5, y as f64 + 0.5);
            let dr = signed_edge_distance(rear, x as f64 + 0.5, y as f64 + 0.5);
            if df.abs() < 3. || dr.abs() < 3. {
                continue;
            }
            let [r, g, b] = frame[(y * W + x) * 3..][..3] else {
                unreachable!()
            };
            let color = match (df.is_sign_positive(), dr.is_sign_positive()) {
                (true, true) => 3,
                (true, false) => 1,
                (false, true) => 2,
                (false, false) => 0,
            };
            let valid = match color {
                1 | 3 => r > 180 && g < 105 && b < 105,
                2 => r < 110 && g > 140 && b > 160,
                0 => r < 65 && g < 65 && b < 65,
                _ => unreachable!(),
            };
            assert!(valid, "x={x} y={y}, object x edit {edit}, expected class {color} (background, front, rear, overlap), got {r},{g},{b}");
            counts[color] += 1;
        }
    }
    // Analytic counts with this fixture and margin: [7791,54,92,134] / [7832,39,69,160].
    assert!(
        counts[0] > 7000 && counts[1] > 35 && counts[2] > 60 && counts[3] > 125,
        "weak 3D witness: {counts:?}"
    );
    eprintln!("world X {edit}: checked decoded RGB samples bg/front/rear/occluded = {counts:?}");
}

fn render(tools: &MediaTools, timeline: &Timeline, out: &Path) {
    let mut settings = ExportSettings::from_timeline(timeline);
    settings.video_rate = VideoRate::Crf(0);
    render_with_settings(tools, timeline, out, &settings, |_| {}).unwrap();
    assert_clock(tools, out, settings.fps);
}

#[test]
fn rejects_authored_skin_external_uri_and_out_of_bounds_index_without_writes() {
    let t = tempfile::tempdir().unwrap();
    let guard = AtomicBool::new(false);
    for (name, input) in [
        ("skin", Input::Skinned),
        ("external", Input::External),
        ("index", Input::IndexOutside),
    ] {
        let p = t.path().join(format!("{name}.glb"));
        let source = fixture(input);
        fs::write(&p, &source).unwrap();
        // The v20-specific importer must still refuse skin payloads
        // rather than return unskinned geometry. The v21 importer
        // must independently reject this mixed rigged/unrigged file.
        if matches!(input, Input::Skinned) {
            let static_error = import_glb(&p, &guard).unwrap_err();
            let static_error = format!("{static_error:#}");
            assert!(
                static_error.contains("GLB static importer")
                    && static_error.contains("scene GLB import"),
                "static GLB must explicitly refuse skin data: {static_error}"
            );
        }
        let err = import_scene_glb(&p, &guard).unwrap_err();
        let error = format!("{err:#}");
        eprintln!("{name}: {error}");
        let witness = match input {
            Input::Skinned => "needs JOINTS_0 and WEIGHTS_0 on every primitive",
            Input::External => "`uri`",
            Input::IndexOutside => "outside the POSITION accessor",
            Input::Valid => unreachable!(),
        };
        assert!(error.contains(witness), "wrong refusal for {name}: {error}");
        assert_eq!(fs::read(&p).unwrap(), source);
    }
    assert_eq!(fs::read_dir(t.path()).unwrap().count(), 3);
}

#[test]
fn imported_mesh_shared_by_two_s1_edits_survives_reopen_without_glb_and_preserves_ordinary_av() {
    let tools = MediaTools::discover().expect("real FFmpeg and ffprobe needed");
    let temp = tempfile::tempdir().unwrap();
    let guard = AtomicBool::new(false);
    for fps in [24, 60] {
        let dir = temp.path().join(fps.to_string());
        fs::create_dir(&dir).unwrap();
        let video = dir.join("ordinary.mkv");
        let sound = dir.join("original stereo.wav");
        ffmpeg_clip(&tools, fps, &video, &sound);
        let mut timeline = Timeline::default();
        timeline.base.width = W as u32;
        timeline.base.height = H as u32;
        timeline.base.fps = fps;
        timeline.append_video(tools.probe(&video).unwrap()).unwrap();
        let aid = timeline.fresh_id().unwrap();
        timeline.audio.push(AudioClip {
            id: aid,
            path: sound.clone(),
            source_duration_ms: 2000,
            in_ms: 0,
            out_ms: 2000,
            start_ms: 0,
            gain: 1.,
            track: 0,
        });
        let plain = dir.join("plain.mp4");
        render(&tools, &timeline, &plain);

        let input = dir.join("temporary input GLB.glb");
        fs::write(&input, fixture(Input::Valid)).unwrap();
        let imported = import_glb(&input, &guard).unwrap();
        assert_eq!(imported.positions.len(), 6);
        assert_eq!(imported.triangles.len(), 2);
        // Ensure both local-space children were actually rebased into scene world space.
        for (points, shift) in [(FRONT, FRONT_OFF), (REAR, REAR_OFF)] {
            for p in points {
                let xyz: [f32; 3] =
                    std::array::from_fn(|i| (p[i] + shift[i]) * SCALE[i] + PARENT[i]);
                assert!(
                    imported
                        .positions
                        .iter()
                        .any(|got| (0..3).all(|i| (got[i] - xyz[i]).abs() < 1e-5)),
                    "missing baked {xyz:?} in {:?}",
                    imported.positions
                );
            }
        }
        fs::remove_file(&input).unwrap();
        assert!(!input.exists());

        let sid = timeline.new_scene_3d("Twin vane geometry".into()).unwrap();
        let mut scene = timeline.scenes3d[&sid].clone();
        scene.objects.clear();
        scene.camera = SceneCamera {
            position: [0., 0., 5.],
            target: [0.; 3],
            fov_y_degrees: 60.,
        };
        scene.light.intensity = 0.;
        scene.light.ambient = 1.;
        scene.background = [19, 20, 21];
        let (mesh_id, oid) = scene.insert_mesh(imported, "Original relief").unwrap();
        assert_eq!(scene.objects[0].primitive, ScenePrimitive::Mesh(mesh_id));
        timeline.update_scene_3d(sid, scene).unwrap();
        timeline.add_scene_clip(sid, 250, 125, 375).unwrap(); // [250,500), source [125,375)
        timeline.add_scene_clip(sid, 1000, 750, 1125).unwrap(); // [1000,1375), source [750,1125)
        let before_file = dir.join("Before.kadrs");
        timeline.save(&before_file).unwrap();
        let file_before = fs::read(&before_file).unwrap();
        let mut reopened = Timeline::load(&before_file).unwrap();
        assert_eq!(reopened.scenes3d, timeline.scenes3d);
        assert_eq!(reopened.scene_clips, timeline.scene_clips);
        assert!(!String::from_utf8_lossy(&file_before).contains("temporary input GLB"));
        let before = dir.join("A.mp4");
        render(&tools, &reopened, &before);

        let mut edited = reopened.scenes3d[&sid].clone();
        let previous_rev = edited.revision;
        edited
            .objects
            .iter_mut()
            .find(|object| object.id == oid)
            .unwrap()
            .transform
            .translation[0] = EDIT_X;
        reopened.update_scene_3d(sid, edited).unwrap();
        assert_eq!(reopened.scenes3d[&sid].revision, previous_rev + 1);
        assert_eq!(
            reopened.scenes3d[&sid].mesh_assets,
            timeline.scenes3d[&sid].mesh_assets
        );
        assert_eq!(reopened.scene_clips, timeline.scene_clips);
        assert_eq!(reopened.audio, timeline.audio);
        assert_eq!(fs::read(&before_file).unwrap(), file_before);

        let portable = dir.join("Relocated Project");
        let receipt = write_portable_copy(&reopened, &portable, &guard).unwrap();
        assert_eq!(
            receipt.assets, 2,
            "embedded geometry must not be a portable file asset"
        );
        assert_eq!(verify_portable_copy(&portable, &guard).unwrap(), receipt);
        let copy = Timeline::load(&receipt.project_file).unwrap();
        assert_eq!(copy.scenes3d, reopened.scenes3d);
        assert_eq!(copy.scene_clips, timeline.scene_clips);
        assert!(copy.base.clips[0].media.path.starts_with(&portable));
        assert!(copy.audio[0].path.starts_with(&portable));
        let after = dir.join("B.mp4");
        render(&tools, &copy, &after);

        let audio = pcm(&tools, &plain);
        assert_tones(&audio);
        assert_eq!(
            pcm(&tools, &before),
            audio,
            "adding visual mesh clips cannot alter audio"
        );
        assert_eq!(
            pcm(&tools, &after),
            audio,
            "editing/relocating visual mesh clips cannot alter audio"
        );

        let r0 = frame_bytes(&tools, &plain);
        let ra = frame_bytes(&tools, &before);
        let rb = frame_bytes(&tools, &after);
        let stride = W * H * 3;
        assert_eq!(r0.len(), stride * 2 * fps as usize);
        assert_eq!(r0.len(), ra.len());
        assert_eq!(r0.len(), rb.len());
        // Authored clock table independent from model/compositor (HALF_UP boundaries).
        let (start_a, end_a, start_b, end_b) = match fps {
            24 => (6, 12, 24, 33),
            60 => (15, 30, 60, 83),
            _ => unreachable!(),
        };
        let mut changed = 0;
        for i in 0..2 * fps as usize {
            let (o, a, b) = (
                &r0[i * stride..][..stride],
                &ra[i * stride..][..stride],
                &rb[i * stride..][..stride],
            );
            if (start_a..end_a).contains(&i) || (start_b..end_b).contains(&i) {
                let diffs = a
                    .iter()
                    .zip(b)
                    .filter(|(l, r)| l.abs_diff(**r) > 30)
                    .count();
                assert!(
                    diffs > 400,
                    "no substantial motion change at program frame {i}: {diffs}"
                );
                changed += 1;
                if [start_a, start_b].contains(&i) {
                    assert_image(a, 0.);
                    assert_image(b, EDIT_X);
                }
            } else {
                assert!(
                    a == b && b == o,
                    "ordinary V1 pixels differ at frame {i}, outside both S1 spans"
                );
            }
        }
        assert_eq!(changed, end_a - start_a + end_b - start_b);
        eprintln!("{fps} fps / {} exact program timestamps / {changed} changed-only-in-S1 frames / {} identical stereo PCM bytes", 2*fps, audio.len());
    }
}
