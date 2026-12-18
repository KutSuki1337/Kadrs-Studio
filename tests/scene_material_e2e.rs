//! Independent authored UV chart, perspective/depth oracle, and real A/V export.
use kadrs::catalog_portable::{verify_portable_copy, write_portable_copy};
use kadrs::compose::render_with_settings;
use kadrs::export_settings::{ExportSettings, VideoRate};
use kadrs::glb_import::{import_glb, import_scene_glb};
use kadrs::media::MediaTools;
use kadrs::scene3d::{SceneCamera, SceneDocument};
use kadrs::scene3d_render::render_scene_rgb;
use kadrs::timeline::{AudioClip, Timeline};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;

const W: usize = 160;
const H: usize = 96;
const TW: usize = 5;
const TH: usize = 3;
const BG: [u8; 3] = [18, 20, 24];

const CHART: [[[u8; 3]; TW]; TH] = [
    [
        [234, 40, 37],
        [245, 136, 30],
        [175, 230, 52],
        [21, 161, 133],
        [49, 74, 226],
    ],
    [
        [227, 64, 194],
        [37, 187, 241],
        [237, 211, 171],
        [56, 90, 177],
        [88, 174, 76],
    ],
    [
        [66, 104, 35],
        [180, 77, 42],
        [84, 36, 166],
        [247, 234, 41],
        [243, 142, 189],
    ],
];

// Rectangle tilts strongly in two axes. z=0.56*x+0.29*y.
// Second triangle occludes part of the tilted panel instead of merely sitting alongside.
const CORNERS: [[f32; 2]; 4] = [[-2.1, -1.32], [2.1, -1.32], [2.1, 1.32], [-2.1, 1.32]];
const MARK: [[f32; 2]; 3] = [[-0.64, -0.65], [0.74, -0.53], [0.18, 0.63]];
const MARK_Z: f32 = 1.65;
const UVS: [[f32; 2]; 7] = [
    [0., 1.],
    [1., 1.],
    [1., 0.],
    [0., 0.],
    [0.1, 0.5],
    [0.1, 0.5],
    [0.1, 0.5],
];

fn chunk(png: &mut Vec<u8>, name: &[u8; 4], bytes: &[u8]) {
    png.extend((bytes.len() as u32).to_be_bytes());
    png.extend(name);
    png.extend(bytes);
    let mut crc = 0xffffffffu32;
    for &byte in name.iter().chain(bytes) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    png.extend((!crc).to_be_bytes());
}

// Tiny deterministic standards-compliant RGB PNG writer, unrelated to product decoding.
fn png() -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend((TW as u32).to_be_bytes());
    ihdr.extend((TH as u32).to_be_bytes());
    ihdr.extend([8, 2, 0, 0, 0]);
    chunk(&mut png, b"IHDR", &ihdr);
    let mut raw = Vec::new();
    for row in CHART {
        raw.push(0u8);
        raw.extend(row.into_iter().flatten());
    }
    let n = raw.len() as u16;
    let mut zlib = vec![0x78, 0x01, 0x01];
    zlib.extend(n.to_le_bytes());
    zlib.extend((!n).to_le_bytes());
    let (a, b) = raw.iter().fold((1u32, 0u32), |(a, b), &c| {
        let a = (a + u32::from(c)) % 65521;
        (a, (a + b) % 65521)
    });
    zlib.extend(raw);
    zlib.extend(((b << 16) | a).to_be_bytes());
    chunk(&mut png, b"IDAT", &zlib);
    chunk(&mut png, b"IEND", &[]);
    png
}

fn vertices() -> [[f32; 3]; 7] {
    std::array::from_fn(|i| {
        if i < 4 {
            let [x, y] = CORNERS[i];
            [x, y, 0.56 * x + 0.29 * y]
        } else {
            let [x, y] = MARK[i - 4];
            [x, y, MARK_Z]
        }
    })
}

fn glb(min_filter: u32, wrap_s: u32) -> Vec<u8> {
    let positions = vertices();
    let mut bin = Vec::new();
    let mut views = Vec::new();
    for data in [
        positions
            .into_iter()
            .flatten()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>(),
        UVS.into_iter()
            .flatten()
            .flat_map(f32::to_le_bytes)
            .collect(),
        [0_u16, 1, 2, 0, 2, 3, 4, 5, 6]
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect(),
        png(),
    ] {
        views.push(json!({"buffer":0, "byteOffset":bin.len(), "byteLength":data.len()}));
        bin.extend(data);
        bin.resize(bin.len().next_multiple_of(4), 0);
    }
    let extrema = |reduce: fn(f32, f32) -> f32| -> [f32; 3] {
        std::array::from_fn(|axis| positions.iter().map(|p| p[axis]).reduce(reduce).unwrap())
    };
    let doc = json!({
    "asset":{"version":"2.0","generator":"Kadrs original Azimuth chart witness 331526"},
    "scene":0, "scenes":[{"nodes":[0]}],
    "nodes":[{"mesh":0}],
    "meshes":[{"primitives":[{"attributes":{"POSITION":0,"TEXCOORD_0":1},"indices":2,"material":0,"mode":4}]}],
    "materials":[{"pbrMetallicRoughness":{"baseColorTexture":{"index":0,"texCoord":0},"baseColorFactor":[1,1,1,1],"metallicFactor":0,"roughnessFactor":1}}],
    "textures":[{"source":0,"sampler":0}],
    "samplers":[{"magFilter":9728,"minFilter":min_filter,"wrapS":wrap_s,"wrapT":33071}],
    "images":[{"bufferView":3,"mimeType":"image/png"}],
    "buffers":[{"byteLength":bin.len()}],"bufferViews":views,
    "accessors":[
        {"bufferView":0,"componentType":5126,"count":7,"type":"VEC3","min":extrema(f32::min),"max":extrema(f32::max)},
        {"bufferView":1,"componentType":5126,"count":7,"type":"VEC2"},
        {"bufferView":2,"componentType":5123,"count":9,"type":"SCALAR"}
    ]});
    let mut text = serde_json::to_vec(&doc).unwrap();
    text.resize(text.len().next_multiple_of(4), b' ');
    let mut glb = b"glTF".to_vec();
    glb.extend(2u32.to_le_bytes());
    glb.extend(((28 + text.len() + bin.len()) as u32).to_le_bytes());
    glb.extend((text.len() as u32).to_le_bytes());
    glb.extend(b"JSON");
    glb.extend(text);
    glb.extend((bin.len() as u32).to_le_bytes());
    glb.extend(b"BIN\0");
    glb.extend(bin);
    glb
}

fn setup_scene(doc: &mut SceneDocument) {
    doc.objects.clear();
    doc.camera = SceneCamera {
        position: [0., 0., 5.],
        target: [0.; 3],
        fov_y_degrees: 48.,
    };
    doc.light.intensity = 0.;
    doc.light.ambient = 1.;
    doc.background = BG;
}

fn bary([a, b, c]: [[f64; 2]; 3], p: [f64; 2]) -> [f64; 3] {
    let cross = |a: [f64; 2], b: [f64; 2]| a[0] * b[1] - a[1] * b[0];
    let sub = |a: [f64; 2], b: [f64; 2]| [a[0] - b[0], a[1] - b[1]];
    let area = cross(sub(b, a), sub(c, a));
    [
        cross(sub(b, p), sub(c, p)) / area,
        cross(sub(c, p), sub(a, p)) / area,
        cross(sub(a, p), sub(b, p)) / area,
    ]
}

fn repack(x: f64, gain: u16) -> u8 {
    // IEC 61966-2-1 piecewise transfer, not production LUT or helper.
    let dv = if x <= 0.04045 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    };
    let linear = (dv * f64::from(gain) / 100.).min(1.0);
    let enc = if linear <= 0.0031308 {
        12.92 * linear
    } else {
        1.055 * linear.powf(1. / 2.4) - 0.055
    };
    (enc * 255.).round() as u8
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Witness {
    Background,
    Panel(usize, usize),
    NearOccluder,
}
fn texel(u: f64, v: f64) -> (usize, usize) {
    (
        ((u * TW as f64) as usize).min(TW - 1),
        ((v * TH as f64) as usize).min(TH - 1),
    )
}

fn witness(x: f64, y: f64) -> Witness {
    let focal = H as f64 / (2. * 24_f64.to_radians().tan());
    let ray = [(x - W as f64 / 2.) / focal, (H as f64 / 2. - y) / focal];
    let t_near = 5. - f64::from(MARK_Z);
    let xy = ray.map(|d| d * t_near);
    if bary(MARK.map(|p| p.map(f64::from)), xy)
        .into_iter()
        .all(|v| v >= 0.)
    {
        return Witness::NearOccluder;
    }
    // Intersect independent analytic plane with ray [sx,sy,-1] starting at (0,0,5).
    let t = 5. / (1. + 0.56 * ray[0] + 0.29 * ray[1]);
    let [x0, y0] = CORNERS[0].map(f64::from);
    let u = (ray[0] * t - x0) / (-2. * x0);
    let v = (-ray[1] * t - y0) / (-2. * y0);
    if (0. ..=1.).contains(&u) && (0. ..=1.).contains(&v) {
        let (c, r) = texel(u, v);
        Witness::Panel(c, r)
    } else {
        Witness::Background
    }
}

fn wrong_affine_uv(x: f64, y: f64) -> Option<(usize, usize)> {
    let f = H as f64 / (2. * 24_f64.to_radians().tan());
    let corners = vertices().map(|[a, b, c]| {
        let d = 5. - f64::from(c);
        [
            W as f64 / 2. + f * f64::from(a) / d,
            H as f64 / 2. - f * f64::from(b) / d,
        ]
    });
    for face in [[0, 1, 2], [0, 2, 3]] {
        let w = bary(face.map(|i| corners[i]), [x, y]);
        if w.into_iter().all(|t| t >= 0.) {
            let source = |axis| {
                (0..3)
                    .map(|k| w[k] * f64::from(UVS[face[k]][axis]))
                    .sum::<f64>()
            };
            return Some(texel(source(0), source(1)));
        }
    }
    None
}

fn verify_picture(picture: &[u8], gain: u16, safe_margin: i32, tolerance: u8) -> [usize; 5] {
    assert_eq!(picture.len(), W * H * 3);
    let mut count = [0; 5];
    let mut seen = [[false; TW]; TH];
    for y in 0..H {
        for x in 0..W {
            let (xc, yc) = (x as f64 + 0.5, y as f64 + 0.5);
            let here = witness(xc, yc);
            if !(-safe_margin..=safe_margin).all(|dx| {
                (-safe_margin..=safe_margin)
                    .all(|dy| witness(xc + f64::from(dx), yc + f64::from(dy)) == here)
            }) {
                continue;
            }
            let expected = match here {
                Witness::Background => {
                    count[0] += 1;
                    BG
                }
                Witness::Panel(c, r) => {
                    seen[r][c] = true;
                    count[1] += 1;
                    if r != TH / 2 {
                        count[3] += 1;
                    }
                    if wrong_affine_uv(xc, yc).is_some_and(|w| w != (c, r)) {
                        count[4] += 1;
                    }
                    CHART[r][c].map(|b| repack(f64::from(b) / 255., gain))
                }
                Witness::NearOccluder => {
                    count[2] += 1;
                    CHART[1][0].map(|b| repack(f64::from(b) / 255., gain))
                }
            };
            let at = (y * W + x) * 3;
            assert!(picture[at..at+3].iter().zip(expected).all(|(&a,b)| a.abs_diff(b) <= tolerance),
                "gain {gain} at physical pixel {x},{y}: actual {:?} expected {expected:?}; tol {tolerance}",
                &picture[at..at+3]);
        }
    }
    // Border erosion also removes the narrow strip of one interior texel at codec margin 3.
    let chart_coverage = seen.into_iter().flatten().filter(|v| *v).count();
    let (min_panel, min_top_down, min_texels) = if safe_margin == 1 {
        (3600, 2500, 15)
    } else {
        (1950, 1300, 14)
    };
    assert!(count[0] > 8200 && count[1] > min_panel && count[2] > 400
            && count[3] > min_top_down && count[4] > 800 && chart_coverage >= min_texels,
        "fixture too weak for background, perspective, depth or top-down UV: {count:?}, coverage {chart_coverage}");
    count
}

#[test]
fn indexed_embedded_png_matches_analytic_ray_color_and_depth_and_rejects_sampler_variants() {
    let dir = tempfile::tempdir().unwrap();
    let good = dir.path().join("original Azimuth chart.glb");
    let wrong = dir.path().join("unsupported sampler.glb");
    let flag = AtomicBool::new(false);
    fs::write(&good, glb(9728, 33071)).unwrap();
    assert!(
        import_glb(&good, &flag).is_err(),
        "lossy old mesh-only import must not discard texture silently"
    );
    for (filter, wrap) in [(9729, 33071), (9728, 10497)] {
        fs::write(&wrong, glb(filter, wrap)).unwrap();
        assert!(
            import_scene_glb(&wrong, &flag).is_err(),
            "linear/repeat are outside exact texture profile"
        );
    }
    let imported = import_scene_glb(&good, &flag).unwrap();
    let material = imported.material.unwrap();
    let payload = material.base_color.clone();
    assert_eq!(material.gain_percent, 100);
    assert_eq!((payload.width, payload.height), (TW as u16, TH as u16));
    assert_eq!(
        payload.rgb,
        CHART.into_iter().flatten().flatten().collect::<Vec<_>>()
    );
    assert_eq!(payload.triangle_uv.len(), 3);
    assert!(imported.rig.is_none());
    let mut doc = SceneDocument::default();
    setup_scene(&mut doc);
    let (mid, _) = doc
        .insert_mesh_with_material(imported.mesh, None, Some(material), "Azimuth chart")
        .unwrap();
    let before = doc.clone();
    assert!(doc.set_mesh_material_gain(mid, 201).is_err());
    assert_eq!(doc, before);
    assert!(!doc.set_mesh_material_gain(mid, 100).unwrap());
    for gain in [100, 42, 0, 160] {
        doc.set_mesh_material_gain(mid, gain).unwrap();
        assert!(std::sync::Arc::ptr_eq(
            &payload,
            &doc.mesh_materials[&mid].base_color
        ));
        let rgb = render_scene_rgb(&doc, W as u32, H as u32, &flag).unwrap();
        let five = verify_picture(&rgb, gain, 1, 0);
        eprintln!("absolute RGB gain={gain}: background/panel/near/UV-flip/wrong-affine witnesses {five:?}");
    }
}
fn ok(command: &mut Command) -> Vec<u8> {
    let output = command
        .output()
        .unwrap_or_else(|e| panic!("{command:?}: {e}"));
    assert!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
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
            &format!("testsrc2=s={}x{}:r={fps}:d=2", W, H),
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

fn write_mp4(tools: &MediaTools, timeline: &Timeline, out: &Path) {
    let mut settings = ExportSettings::from_timeline(timeline);
    settings.video_rate = VideoRate::Crf(0);
    render_with_settings(tools, timeline, out, &settings, |_| {}).unwrap();
    assert_clock(tools, out, settings.fps);
}

fn yuv(tools: &MediaTools, path: &Path) -> Vec<u8> {
    ok(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "yuv420p",
        "-threads:v",
        "1",
        "-c:v",
        "rawvideo",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
}

#[test]
fn shared_textured_scene_gain_changes_two_trimmed_s1_only_preserves_real_24_60_120_clock_and_stereo(
) {
    let dir = tempfile::tempdir().unwrap();
    let flag = AtomicBool::new(false);
    let tools = MediaTools::discover().expect("real ffmpeg/ffprobe required");
    let source = dir.path().join("detached Azimuth originals.glb");
    let png_src = dir.path().join("detached Azimuth texture.png");
    fs::write(&source, glb(9728, 33071)).unwrap();
    fs::write(&png_src, png()).unwrap();
    let imported = import_scene_glb(&source, &flag).unwrap();
    fs::remove_file(&source).unwrap();
    fs::remove_file(&png_src).unwrap();
    for fps in [24, 60, 120] {
        let d = dir.path().join(fps.to_string());
        fs::create_dir(&d).unwrap();
        let movie = d.join("V1 original moving plate.mkv");
        let tone = d.join("A1 original stereo.wav");
        ffmpeg_clip(&tools, fps, &movie, &tone);
        let mut project = Timeline::default();
        project.base.width = W as u32;
        project.base.height = H as u32;
        project.base.fps = fps;
        project.append_video(tools.probe(&movie).unwrap()).unwrap();
        let id = project.fresh_id().unwrap();
        project.audio.push(AudioClip {
            id,
            path: tone,
            source_duration_ms: 2000,
            in_ms: 0,
            out_ms: 2000,
            start_ms: 0,
            gain: 1.,
            track: 0,
        });
        let plain = d.join("Original program.mp4");
        write_mp4(&tools, &project, &plain);
        let sid = project
            .new_scene_3d("Azimuth perspective test".into())
            .unwrap();
        let mut doc = project.scenes3d[&sid].clone();
        setup_scene(&mut doc);
        let (mid, _) = doc
            .insert_mesh_with_material(
                imported.mesh.clone(),
                None,
                imported.material.clone(),
                "Azimuth chart",
            )
            .unwrap();
        project.update_scene_3d(sid, doc).unwrap();
        project.add_scene_clip(sid, 250, 125, 625).unwrap(); // programme [0.25, 0.75)
        project.add_scene_clip(sid, 1000, 250, 1000).unwrap(); // programme [1.00, 1.75)
        let a_file = d.join("Editable Azimuth gain 100.kadrs");
        project.save(&a_file).unwrap();
        let a_json = fs::read(&a_file).unwrap();
        let a = d.join("Original gain 100.mp4");
        let project = Timeline::load(&a_file).unwrap();
        write_mp4(&tools, &project, &a);
        let mut b_timeline = project.clone();
        let mut b_doc = b_timeline.scenes3d[&sid].clone();
        assert!(b_doc.set_mesh_material_gain(mid, 42).unwrap());
        b_timeline.update_scene_3d(sid, b_doc).unwrap();
        assert_eq!(b_timeline.scene_clips, project.scene_clips);
        assert_eq!(b_timeline.audio, project.audio);
        assert_eq!(
            b_timeline.scenes3d[&sid].mesh_assets,
            project.scenes3d[&sid].mesh_assets
        );
        assert_eq!(fs::read(&a_file).unwrap(), a_json);
        assert!(!source.exists() && !png_src.exists());

        let relocated = d.join("Autonomous project");
        let receipt = write_portable_copy(&b_timeline, &relocated, &flag).unwrap();
        assert_eq!(
            receipt.assets, 2,
            "embedded RGB is not a third portable file"
        );
        assert_eq!(verify_portable_copy(&relocated, &flag).unwrap(), receipt);
        let portable_bytes = fs::read(&receipt.project_file).unwrap();
        let portable_json: Value = serde_json::from_slice(&portable_bytes).unwrap();
        assert_eq!(portable_json["version"], 24);
        assert!(!String::from_utf8_lossy(&portable_bytes).contains("detached Azimuth"));
        let moved_to = d.join("Another sibling no GLB PNG");
        fs::rename(&relocated, &moved_to).unwrap();
        let portable =
            Timeline::load(&moved_to.join(receipt.project_file.file_name().unwrap())).unwrap();
        assert_eq!(portable.scenes3d, b_timeline.scenes3d);
        assert_eq!(portable.scene_clips, b_timeline.scene_clips);
        let b = d.join("Moved portable gain 42.mp4");
        write_mp4(&tools, &portable, &b);

        // Independent, integral program frame ordinals: not calculated from the model's trims.
        let ranges = [fps / 4..3 * fps / 4, fps..7 * fps / 4];
        let fbytes = W * H * 3 / 2;
        let inputs = [&plain, &a, &b].map(|p| yuv(&tools, p));
        for input in &inputs {
            assert_eq!(input.len(), 2 * fps as usize * fbytes);
        }
        let mut changed = 0;
        for ordinal in 0..2 * fps {
            let at = ordinal as usize * fbytes;
            let [old, hi, lo] = inputs.each_ref().map(|p| &p[at..at + fbytes]);
            if ranges.iter().any(|r| r.contains(&ordinal)) {
                assert_ne!(hi, lo, "gain did not reach frame {ordinal}/{fps}");
                assert_ne!(hi, old);
                changed += 1;
            } else {
                assert_eq!(hi, old, "unedited YUV changed at {ordinal}/{fps}");
                assert_eq!(lo, old, "unedited YUV changed at {ordinal}/{fps}");
            }
        }
        let mut rgb_witnesses = 0usize;
        for (path, gain) in [(&a, 100), (&b, 42)] {
            let rgb = frame_bytes(&tools, path);
            assert_eq!(rgb.len(), 2 * fps as usize * W * H * 3);
            // Put codec checks at both scene starts and both final active frames.
            for f in [fps / 4, 3 * fps / 4 - 1, fps, 7 * fps / 4 - 1] {
                let at = f as usize * W * H * 3;
                let measured = verify_picture(&rgb[at..at + W * H * 3], gain, 3, 7);
                rgb_witnesses += measured[0] + measured[1] + measured[2];
            }
        }
        let wave = pcm(&tools, &plain);
        assert_eq!(pcm(&tools, &a), wave);
        assert_eq!(pcm(&tools, &b), wave);
        assert_tones(&wave);
        eprintln!("{fps} fps: {changed}/{} changed YUV frames, {rgb_witnesses} independent RGB witnesses, {} unchanged real decoded stereo bytes", 2*fps,wave.len());
    }
}
