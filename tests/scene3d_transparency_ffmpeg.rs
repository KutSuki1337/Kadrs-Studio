#![cfg(target_os = "linux")]

use kadrs::compose::{render_with_settings, render_with_settings_cancelable};
use kadrs::export_settings::{ExportSettings, VideoRate};
use kadrs::media::MediaTools;
use kadrs::scene3d::{SceneCamera, SceneId, ScenePrimitive, SceneTransform};
use kadrs::scene3d_render::render_scene_rgba;
use kadrs::timeline::Timeline;
use serde_json::Value;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;

const W: usize = 96;
const H: usize = 64;
const RATE: u32 = 24;
const FRAMES: usize = 36;
const Y: usize = W * H;
const FRAME: usize = Y * 3 / 2;

fn run(c: &mut Command) -> Vec<u8> {
    let o = c.output().unwrap();
    assert!(
        o.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    o.stdout
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut c = Command::new(tools.ffmpeg());
    c.args([
        "-nostdin",
        "-v",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    c
}

fn original(tools: &MediaTools, out: &Path) {
    let mut child = ffmpeg(tools)
        .args([
            "-f", "rawvideo", "-pixel_format", "yuv420p", "-video_size", "96x64", "-framerate", "24",
            "-i", "pipe:0", "-f", "lavfi", "-i",
            "aevalsrc=0.16*sin(2*PI*311*t)|0.1*sin(2*PI*607*t):s=48000:d=1.5:c=stereo",
            "-map", "0:v:0", "-map", "1:a:0", "-vf",
            "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
            "-c:v", "libx264", "-threads:v", "1", "-preset", "ultrafast", "-qp", "0", "-bf", "0",
            "-video_track_timescale", "120000", "-c:a", "pcm_s16le", "-movflags", "+write_colr",
        ])
        .arg(out)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for n in 0..FRAMES {
        let mut frame = vec![0_u8; FRAME];
        for y in 0..H {
            for x in 0..W {
                frame[y * W + x] = if [3, H - 4].contains(&y) && (9..81).contains(&x) {
                    let bit = (x - 9) / 6;
                    let flag = if bit < 6 {
                        (n >> bit) & 1
                    } else {
                        1 - ((n >> (bit - 6)) & 1)
                    };
                    if flag == 1 {
                        213
                    } else {
                        23
                    }
                } else {
                    41 + ((x / 8 + y / 11 + n * 2) % 17) as u8 * 5
                };
            }
        }
        for i in 0..Y / 4 {
            frame[Y + i] = 77 + ((i / 9 + n) % 53) as u8;
            frame[Y + Y / 4 + i] = 138 + ((i / 11 + n * 2) % 61) as u8;
        }
        stdin.write_all(&frame).unwrap();
    }
    drop(stdin);
    let status = child.wait_with_output().unwrap();
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
}

fn register_scene(t: &mut Timeline) -> SceneId {
    let id = t
        .new_scene_3d("Одно живое S1 для двух клипов".into())
        .unwrap();
    let mut doc = t.scenes3d[&id].clone();
    doc.camera = SceneCamera {
        position: [0., 0., 4.],
        target: [0., 0., 0.],
        fov_y_degrees: 60.,
    };
    doc.light.ambient = 1.;
    doc.light.intensity = 0.;
    let mut cube = doc
        .objects
        .iter()
        .find(|o| o.primitive == ScenePrimitive::Cube)
        .unwrap()
        .clone();
    cube.transform = SceneTransform {
        translation: [-0.75, 0., 0.],
        ..Default::default()
    };
    // Same RGB cannot make the actual hit transparent.
    cube.color = doc.background;
    doc.objects = vec![cube];
    t.update_scene_3d(id, doc).unwrap();
    t.add_scene_clip(id, 250, 125, 375).unwrap();
    t.add_scene_clip(id, 750, 375, 625).unwrap();
    id
}

fn save(t: &Timeline, path: &Path) -> Vec<u8> {
    t.save(path).unwrap();
    std::fs::read(path).unwrap()
}

fn export(t: &Timeline, tools: &MediaTools, path: &Path) {
    let mut s = ExportSettings::from_timeline(t);
    s.video_rate = VideoRate::Crf(0);
    render_with_settings(tools, t, path, &s, |_| {}).unwrap();
}
fn picture(tools: &MediaTools, path: &Path) -> Vec<u8> {
    run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "yuv420p",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
}
fn audio(tools: &MediaTools, path: &Path) -> Vec<u8> {
    run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))
}

fn geometry(centre: f64, x: usize, y: usize) -> bool {
    let tan = (std::f64::consts::PI / 6.).tan();
    let dx = tan * (2. * x as f64 + 1. - W as f64) / H as f64;
    let dy = tan * (1. - (2. * y as f64 + 1.) / H as f64);
    let mut first: f64 = 3.5;
    let mut last: f64 = 4.5;
    for (slope, lo, hi) in [(dx, centre - 0.5, centre + 0.5), (dy, -0.5, 0.5)] {
        let a = lo / slope;
        let b = hi / slope;
        first = first.max(a.min(b));
        last = last.min(a.max(b));
    }
    first <= last
}

fn check_range_and_clock(tools: &MediaTools, path: &Path) {
    let probe = tools.ffmpeg().with_file_name("ffprobe");
    let actual: Value = serde_json::from_slice(&run(Command::new(probe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_streams",
            "-show_entries",
            "stream=time_base,pix_fmt:frame=best_effort_timestamp",
            "-of",
            "json",
        ])
        .arg(path)))
    .unwrap();
    assert_eq!(actual["streams"][0]["pix_fmt"], "yuv420p");
    let tb = actual["streams"][0]["time_base"].as_str().unwrap();
    let (a, b) = tb.split_once('/').unwrap();
    let (a, b): (i64, i64) = (a.parse().unwrap(), b.parse().unwrap());
    let frames = actual["frames"].as_array().unwrap();
    assert_eq!(frames.len(), FRAMES);
    for (i, f) in frames.iter().enumerate() {
        assert_eq!(
            f["best_effort_timestamp"].as_i64().unwrap() * a * i64::from(RATE),
            i as i64 * b
        );
    }
}
fn aac(tools: &MediaTools, path: &Path) -> Vec<u8> {
    run(Command::new(tools.ffmpeg().with_file_name("ffprobe"))
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_packets",
            "-show_data_hash",
            "SHA256",
            "-show_entries",
            "packet=pts,dts,duration,size,data_hash,side_data_list",
            "-of",
            "json",
        ])
        .arg(path))
}

#[test]
fn linked_transparent_scene_recovers_physical_underlay_without_moving_time_or_audio() {
    let tools =
        MediaTools::discover().expect("FFmpeg/FFprobe are required for real S1 composition");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = root.join("original chart with stereo.mov");
    original(&tools, &source);
    let mut dry = Timeline::default();
    (dry.base.width, dry.base.height, dry.base.fps) = (W as u32, H as u32, RATE);
    dry.append_video(tools.probe(&source).unwrap()).unwrap();
    let mut opaque = dry.clone();
    let id = register_scene(&mut opaque);
    let mut a = opaque.clone();
    let mut changed = a.scenes3d[&id].clone();
    changed.transparent_background = true;
    a.update_scene_3d(id, changed).unwrap();
    assert_eq!(a.scenes3d[&id].revision, opaque.scenes3d[&id].revision + 1);
    assert_eq!(a.scene_clips, opaque.scene_clips);
    let saved = root.join("active.kadrs");
    let wire = save(&a, &saved);
    assert_eq!(
        serde_json::from_slice::<Value>(&wire).unwrap()["version"],
        59
    );
    let a = Timeline::load(&saved).unwrap();
    let mut b = a.clone();
    let mut moved = b.scenes3d[&id].clone();
    moved.objects[0].transform.translation[0] = 0.75;
    b.update_scene_3d(id, moved).unwrap();
    let mut clear = a.clone();
    let mut doc = clear.scenes3d[&id].clone();
    doc.transparent_background = false;
    clear.update_scene_3d(id, doc).unwrap();
    assert_eq!(clear.scene_clips, opaque.scene_clips);
    assert_eq!(
        serde_json::from_slice::<Value>(&save(&clear, &root.join("clear.kadrs"))).unwrap()
            ["version"],
        16
    );
    let (dry_p, opaque_p, a_p, b_p, clear_p) =
        ("dry.mp4", "opaque.mp4", "a.mp4", "b.mp4", "clear.mp4");
    let checks = [
        (&dry, dry_p),
        (&opaque, opaque_p),
        (&a, a_p),
        (&b, b_p),
        (&clear, clear_p),
    ];
    for (cut, file) in checks {
        let out = root.join(file);
        export(cut, &tools, &out);
        check_range_and_clock(&tools, &out);
    }
    assert_eq!(
        std::fs::read(root.join(clear_p)).unwrap(),
        std::fs::read(root.join(opaque_p)).unwrap()
    );
    let dry_aac = aac(&tools, &root.join(dry_p));
    assert!(String::from_utf8_lossy(&dry_aac).contains("SHA256:"));
    let dry_pcm = audio(&tools, &root.join(dry_p));
    assert!(dry_pcm.len() >= 72_000 * 4 && dry_pcm.iter().any(|&v| v != 0));
    for n in [opaque_p, a_p, b_p, clear_p] {
        assert_eq!(
            aac(&tools, &root.join(n)),
            dry_aac,
            "AAC physical packets changed: {n}"
        );
        assert_eq!(
            audio(&tools, &root.join(n)),
            dry_pcm,
            "AAC decoded samples changed: {n}"
        );
    }
    let dry_pic = picture(&tools, &root.join(dry_p));
    let opaque_pic = picture(&tools, &root.join(opaque_p));
    for (cut, file, center) in [(&a, a_p, -0.75), (&b, b_p, 0.75)] {
        let rgba = render_scene_rgba(
            &cut.scenes3d[&id],
            W as u32,
            H as u32,
            &AtomicBool::new(false),
        )
        .unwrap();
        let mask: Vec<bool> = (0..Y).map(|p| geometry(center, p % W, p / W)).collect();
        assert!(mask.iter().filter(|x| **x).count() > 150);
        for (m, rgba) in mask.iter().zip(rgba.chunks_exact(4)) {
            if *m {
                assert_eq!(rgba[3], 255);
                assert_eq!(rgba[..3], cut.scenes3d[&id].background);
            } else {
                assert_eq!(rgba, [0; 4]);
            }
        }
        let pics = picture(&tools, &root.join(file));
        assert_eq!(pics.len(), FRAME * FRAMES);
        for i in 0..FRAMES {
            let at = i * FRAME;
            let (p, reference, old) = (
                &pics[at..at + FRAME],
                &dry_pic[at..at + FRAME],
                &opaque_pic[at..at + FRAME],
            );
            if (6..12).contains(&i) || (18..24).contains(&i) {
                let mut inside = 0;
                for (j, m) in mask.iter().enumerate() {
                    if *m {
                        inside += usize::from(p[j] != reference[j]);
                    } else {
                        assert_eq!(p[j], reference[j], "actual clear Y frame {i} index {j}");
                    }
                }
                assert!(inside > 100);
                assert_ne!(
                    &old[..Y],
                    &p[..Y],
                    "opaque reference must cover real underlay"
                );
                for y in 0..H / 2 {
                    for x in 0..W / 2 {
                        let j = y * 2 * W + x * 2;
                        if [j, j + 1, j + W, j + W + 1].iter().all(|&k| !mask[k]) {
                            let uv = y * (W / 2) + x;
                            assert_eq!(p[Y + uv], reference[Y + uv], "actual clear Cb frame {i}");
                            assert_eq!(
                                p[Y + Y / 4 + uv],
                                reference[Y + Y / 4 + uv],
                                "actual clear Cr frame {i}"
                            );
                        }
                    }
                }
            } else {
                assert_eq!(p, reference, "half-open S1 placement frame {i}");
            }
            for y in [3, H - 4] {
                for bit in 0..6 {
                    assert_eq!(usize::from(p[y * W + 11 + 6 * bit] >= 128), (i >> bit) & 1);
                    assert_eq!(
                        usize::from(p[y * W + 11 + 6 * (bit + 6)] >= 128),
                        1 - ((i >> bit) & 1)
                    );
                }
            }
        }
    }
    let mut no_clobber = ExportSettings::from_timeline(&a);
    no_clobber.video_rate = VideoRate::Crf(0);
    let cancel_out = root.join("cancelled.mp4");
    let cancel = AtomicBool::new(true);
    assert!(
        render_with_settings_cancelable(&tools, &a, &cancel_out, &no_clobber, &cancel, |_| {})
            .is_err()
    );
    assert!(!cancel_out.exists());
}
