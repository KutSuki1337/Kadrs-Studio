#![cfg(target_os = "linux")]

use kadrs::{
    compose::{render_with_settings, render_with_settings_cancelable},
    export_settings::{ExportSettings, VideoRate},
    media::MediaTools,
    scene3d::{SceneCamera, SceneId, ScenePrimitive, SceneTransform},
    scene3d_motion::{
        render_scene_rgba_at, SceneCameraKey, SceneObjectTrack, SceneTime, SceneTransformKey,
    },
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const WIDTH: usize = 96;
const HEIGHT: usize = 64;
const PIXELS: usize = WIDTH * HEIGHT;
const FRAME: usize = PIXELS * 3 / 2;
const FRAMES: usize = 36;
const FPS: u32 = 24;

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut child = Command::new(tools.ffmpeg());
    child.args([
        "-nostdin",
        "-v",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    child
}
fn checked(c: &mut Command) -> Vec<u8> {
    let o = c.output().unwrap();
    assert!(
        o.status.success(),
        "{c:?} {}",
        String::from_utf8_lossy(&o.stderr)
    );
    o.stdout
}
fn original(tools: &MediaTools, out: &Path) {
    let mut p = ffmpeg(tools).args([
        "-f","rawvideo","-pix_fmt","yuv420p","-video_size","96x64","-framerate","24","-i","pipe:0",
        "-f","lavfi","-i","aevalsrc=0.11*sin(2*PI*441*t)|0.07*sin(2*PI*677*t):s=48000:d=1.5:c=stereo",
        "-map","0:v:0","-map","1:a:0","-vf",
        "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
        "-c:v","libx264","-threads:v","1","-qp","0","-bf","0","-preset","ultrafast",
        "-video_track_timescale","120000","-c:a","pcm_s16le","-movflags","+write_colr",
    ]).arg(out).stdin(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut input = p.stdin.take().unwrap();
    for n in 0..FRAMES {
        let mut pixels = [0_u8; FRAME];
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                pixels[y * WIDTH + x] = if (y == 3 || y == HEIGHT - 4) && (9..81).contains(&x) {
                    let k = (x - 9) / 6;
                    if ((n >> (k % 6)) & 1) ^ usize::from(k >= 6) == 1 {
                        212
                    } else {
                        23
                    }
                } else {
                    33 + (((x / 8 + y / 9 + n * 2) % 21) * 6) as u8
                };
            }
        }
        for i in 0..PIXELS / 4 {
            pixels[PIXELS + i] = 80 + ((i / 11 + n * 3) % 49) as u8;
            pixels[PIXELS + PIXELS / 4 + i] = 138 + ((i / 7 + n) % 61) as u8;
        }
        input.write_all(&pixels).unwrap();
    }
    drop(input);
    let status = p.wait_with_output().unwrap();
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
}
fn camera(y: f32) -> SceneCamera {
    SceneCamera {
        position: [0., y, 4.],
        target: [0., y, 0.],
        fov_y_degrees: 60.,
    }
}
fn transform(x: f32) -> SceneTransform {
    SceneTransform {
        translation: [x, 0., 0.],
        ..Default::default()
    }
}
fn animated(t: &mut Timeline, mixed: bool) -> SceneId {
    let id = t
        .new_scene_3d(if mixed {
            "Opaque animation guard".into()
        } else {
            "Two trimmed alpha placements".into()
        })
        .unwrap();
    let mut d = t.scenes3d[&id].clone();
    let mut object = d
        .objects
        .iter()
        .find(|o| o.primitive == ScenePrimitive::Cube)
        .unwrap()
        .clone();
    let (a, b, colors, bg) = if mixed {
        (1.1, -1.1, [71, 187, 209], [42, 92, 139])
    } else {
        (-0.9, 0.9, [229, 117, 43], [172, 37, 148])
    };
    object.transform = transform(a);
    object.color = colors;
    let oid = object.id;
    d.objects = vec![object];
    d.camera = camera(-0.25);
    d.background = bg;
    d.light.ambient = 1.;
    d.light.intensity = 0.;
    d.animation.camera = vec![
        SceneCameraKey {
            ms: 0,
            value: camera(-0.25),
        },
        SceneCameraKey {
            ms: 600,
            value: camera(0.25),
        },
    ];
    d.animation.objects = vec![SceneObjectTrack {
        object_id: oid,
        keys: vec![
            SceneTransformKey {
                ms: 0,
                value: transform(a),
            },
            SceneTransformKey {
                ms: 600,
                value: transform(b),
            },
        ],
    }];
    t.update_scene_3d(id, d).unwrap();
    id
}
fn ray_hit(x: usize, y: usize, time: f64) -> bool {
    let u = (time / 600.).min(1.);
    let cx = -0.9 + 1.8 * u;
    let cy = -0.25 + 0.5 * u;
    let k = (std::f64::consts::PI / 6.).tan();
    let sx = k * (2. * x as f64 + 1. - WIDTH as f64) / HEIGHT as f64;
    let sy = k * (1. - (2. * y as f64 + 1.) / HEIGHT as f64);
    let mut lo: f64 = 3.5;
    let mut hi: f64 = 4.5;
    for (d, a, b) in [(sx, cx - 0.5, cx + 0.5), (sy, -0.5 - cy, 0.5 - cy)] {
        let l = a / d;
        let h = b / d;
        lo = lo.max(l.min(h));
        hi = hi.min(l.max(h));
    }
    lo <= hi
}
fn video(tools: &MediaTools, p: &Path) -> Vec<u8> {
    checked(ffmpeg(tools).arg("-i").arg(p).args([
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
fn audio(tools: &MediaTools, p: &Path) -> Vec<u8> {
    checked(ffmpeg(tools).arg("-i").arg(p).args([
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
fn clock(tools: &MediaTools, p: &Path) {
    let a: Value = serde_json::from_slice(&checked(
        Command::new(tools.ffmpeg().with_file_name("ffprobe"))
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
            .arg(p),
    ))
    .unwrap();
    assert_eq!(a["streams"][0]["pix_fmt"], "yuv420p");
    let (n, d) = a["streams"][0]["time_base"]
        .as_str()
        .unwrap()
        .split_once('/')
        .unwrap();
    let (n, d): (i64, i64) = (n.parse().unwrap(), d.parse().unwrap());
    let al = a["frames"].as_array().unwrap();
    assert_eq!(al.len(), FRAMES);
    for (i, p) in al.iter().enumerate() {
        assert_eq!(
            p["best_effort_timestamp"].as_i64().unwrap() * n * i64::from(FPS),
            i as i64 * d
        );
    }
}
fn packets(tools: &MediaTools, p: &Path) -> Vec<u8> {
    checked(
        Command::new(tools.ffmpeg().with_file_name("ffprobe"))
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
            .arg(p),
    )
}
fn export(tools: &MediaTools, t: &Timeline, p: &Path) {
    let mut s = ExportSettings::from_timeline(t);
    s.video_rate = VideoRate::Crf(0);
    render_with_settings(tools, t, p, &s, |_| {}).unwrap();
    clock(tools, p);
}

#[test]
fn routed_rgba_moves_through_two_trim_clocks_and_keeps_interleaved_opaque_picture_and_audio() {
    let tools =
        MediaTools::discover().expect("FFmpeg/FFprobe required for physical linked S1 test");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let input = root.join("own patterned CFR and stereo.mov");
    original(&tools, &input);
    let mut dry = Timeline::default();
    (dry.base.width, dry.base.height, dry.base.fps) = (WIDTH as u32, HEIGHT as u32, FPS);
    dry.append_video(tools.probe(&input).unwrap()).unwrap();
    let mut old = dry.clone();
    let a = animated(&mut old, false);
    let b = animated(&mut old, true);
    old.add_scene_clip(a, 250, 125, 375).unwrap(); // [6,12) Source starts 125 ms
    old.add_scene_clip(b, 500, 83, 208).unwrap(); // [12,15), touching, opaque RGB path
    old.add_scene_clip(a, 750, 450, 700).unwrap(); // [18,24) Source includes real terminal hold
    let mut activated = old.clone();
    let mut d = activated.scenes3d[&a].clone();
    d.transparent_background = true;
    activated.update_scene_3d(a, d).unwrap();
    assert_eq!(activated.scene_clips, old.scene_clips);
    assert_eq!(
        activated.scenes3d[&a].revision,
        old.scenes3d[&a].revision + 1
    );
    let path = root.join("saved v60.kadrs");
    activated.save(&path).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap()["version"],
        60
    );
    let activated = Timeline::load(&path).unwrap();
    let mut dry_mixed = old.clone();
    for c in old.scene_clips.iter().filter(|c| c.scene_id == a) {
        dry_mixed.remove_scene_clip(c.id).unwrap();
    }
    dry_mixed.remove_scene_3d(a).unwrap();
    let mut cleared = activated.clone();
    let mut d = cleared.scenes3d[&a].clone();
    d.transparent_background = false;
    cleared.update_scene_3d(a, d).unwrap();
    let (s0, s1, s2, s3) = (
        root.join("dry mixed.mp4"),
        root.join("old.mp4"),
        root.join("new.mp4"),
        root.join("clear.mp4"),
    );
    for (cut, p) in [
        (&dry_mixed, &s0),
        (&old, &s1),
        (&activated, &s2),
        (&cleared, &s3),
    ] {
        export(&tools, cut, p);
    }
    assert_eq!(std::fs::read(&s1).unwrap(), std::fs::read(&s3).unwrap());
    let base_pcm = audio(&tools, &s0);
    let base_packets = packets(&tools, &s0);
    assert!(base_pcm.len() >= 72000 * 4 && base_pcm.iter().any(|&v| v != 0));
    assert!(String::from_utf8_lossy(&base_packets).contains("SHA256:"));
    for f in [&s1, &s2, &s3] {
        assert_eq!(audio(&tools, f), base_pcm);
        assert_eq!(packets(&tools, f), base_packets);
    }
    let source = video(&tools, &s0);
    let legacy = video(&tools, &s1);
    let actual = video(&tools, &s2);
    assert_eq!(actual.len(), FRAMES * FRAME);
    let mut masks = Vec::new();
    for n in 0..FRAMES {
        let p = &actual[n * FRAME..(n + 1) * FRAME];
        let dry = &source[n * FRAME..(n + 1) * FRAME];
        let old = &legacy[n * FRAME..(n + 1) * FRAME];
        let selected = activated.scene_clips.iter().find(|q| {
            q.scene_id == a
                && ((q.start_ms == 250 && (6..12).contains(&n))
                    || (q.start_ms == 750 && (18..24).contains(&n)))
        });
        let Some(q) = selected else {
            assert_eq!(p, old, "actual interleaved opaque span and gap at {n}");
            continue;
        };
        let local =
            q.in_ms as f64 + (n - if q.start_ms == 250 { 6 } else { 18 }) as f64 * 1000. / 24.;
        let mask: Vec<bool> = (0..PIXELS)
            .map(|p| ray_hit(p % WIDTH, p / WIDTH, local))
            .collect();
        masks.push(mask.clone());
        let rgba = render_scene_rgba_at(
            &activated.scenes3d[&a],
            SceneTime::for_clip_frame(q, n as u64, FPS).unwrap(),
            WIDTH as u32,
            HEIGHT as u32,
            &AtomicBool::new(false),
        )
        .unwrap();
        let mut visible = 0;
        for (i, &hit) in mask.iter().enumerate() {
            let q = &rgba[i * 4..(i + 1) * 4];
            if hit {
                assert_eq!(q, [229, 117, 43, 255]);
                visible += usize::from(p[i] != dry[i]);
            } else {
                assert_eq!(q, [0; 4]);
                assert_eq!(p[i], dry[i], "real alpha hole Y frame {n}");
            }
        }
        assert!(visible > 100);
        for y in 0..HEIGHT / 2 {
            for x in 0..WIDTH / 2 {
                let at = y * WIDTH * 2 + x * 2;
                if [at, at + 1, at + WIDTH, at + WIDTH + 1]
                    .iter()
                    .all(|&i| !mask[i])
                {
                    let j = y * WIDTH / 2 + x;
                    assert_eq!(p[PIXELS + j], dry[PIXELS + j], "wholly clear Cb frame {n}");
                    assert_eq!(
                        p[PIXELS + PIXELS / 4 + j],
                        dry[PIXELS + PIXELS / 4 + j],
                        "wholly clear Cr frame {n}"
                    );
                }
            }
        }
        for y in [3, HEIGHT - 4] {
            for k in 0..6 {
                assert_eq!(usize::from(p[y * WIDTH + 11 + 6 * k] >= 128), (n >> k) & 1);
                assert_eq!(
                    usize::from(p[y * WIDTH + 11 + 6 * (k + 6)] >= 128),
                    1 - ((n >> k) & 1)
                );
            }
        }
    }
    assert_eq!(masks.len(), 12);
    assert_ne!(masks[0], masks[1]);
    assert_ne!(masks[0], masks[6]); // second link is not restarted at the first trim
    assert_eq!(masks[10], masks[11]); // both later than the final authored 600 ms key
    let cancel_out = root.join("cancelled.mp4");
    assert!(render_with_settings_cancelable(
        &tools,
        &activated,
        &cancel_out,
        &ExportSettings::from_timeline(&activated),
        &AtomicBool::new(true),
        |_| {}
    )
    .is_err());
    assert!(!cancel_out.exists());
}
