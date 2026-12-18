//! Independent production FFmpeg regressions for a Motion DNA overlay binding.
//! Synthetic paths are stated analytically; the test does not derive its oracle
//! from the FFmpeg expression builder or a preview-only position estimate.

use kadrs::{
    compose::render,
    effects::{Ease, Keyframe, Mask, MaskShape, VisualFx},
    media::MediaTools,
    motion_dna::{MotionBinding, MotionProfile, MotionQuality, MotionSample},
    timeline::{AudioClip, Overlay, Timeline, TrackKind},
    transform::{Crop, TransformFx, TransformKey},
};
use serde_json::Value;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::Mutex,
};
use tempfile::TempDir;

static SERIAL: Mutex<()> = Mutex::new(());
const START: u64 = 389;
const SOURCE_IN: u64 = 150;
const SOURCE_OUT: u64 = 1800;
const PATH: [(u32, f32, f32); 5] = [
    (0, 0.0, 0.0),
    (250, 0.08, -0.045),
    (500, 0.12, 0.075),
    (750, -0.06, 0.09),
    (1000, -0.12, -0.03),
];

#[derive(Clone, Copy)]
struct Canvas {
    w: u32,
    h: u32,
    fps: u32,
}

impl Canvas {
    fn frame(self, at_ms: u64) -> usize {
        ((at_ms * u64::from(self.fps) + 500) / 1000) as usize
    }

    fn bytes(self) -> usize {
        self.w as usize * self.h as usize * 3
    }
}

fn run(cmd: &mut Command) -> Output {
    let output = cmd
        .output()
        .unwrap_or_else(|e| panic!("start {cmd:?}: {e}"));
    assert!(
        output.status.success(),
        "{cmd:?}: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut cmd = Command::new(tools.ffmpeg());
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    cmd
}

fn video(tools: &MediaTools, path: &Path, color: &str, w: u32, h: u32, fps: u32, audio: bool) {
    let mut cmd = ffmpeg(tools);
    cmd.args([
        "-f",
        "lavfi",
        "-i",
        &format!("color={color}:s={w}x{h}:r={fps}:d=3"),
    ]);
    if audio {
        cmd.args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=470:sample_rate=48000:duration=3",
            "-c:a",
            "pcm_s16le",
        ]);
    } else {
        cmd.arg("-an");
    }
    run(cmd.args(["-c:v", "ffv1", "-threads:v", "1"]).arg(path));
}

fn base(tools: &MediaTools, dir: &Path, c: Canvas) -> (Timeline, PathBuf, PathBuf) {
    let primary = dir.join("blue bed.mkv");
    let green = dir.join("green target.mkv");
    let red = dir.join("red locator.mkv");
    video(tools, &primary, "0x233277", c.w, c.h, c.fps, true);
    video(tools, &green, "0x25ec4c", 80, 40, c.fps, false);
    video(tools, &red, "0xe93931", 64, 32, c.fps, false);
    let audio = dir.join("independent audio.wav");
    run(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=970:sample_rate=48000:duration=1.8",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(&audio));
    let mut t = Timeline::default();
    t.base.width = c.w;
    t.base.height = c.h;
    t.base.fps = c.fps;
    t.append_video(tools.probe(&primary).unwrap()).unwrap();
    let (path, source_duration_ms) = tools.probe_audio(&audio).unwrap();
    let id = t.fresh_id().unwrap();
    t.audio.push(AudioClip {
        id,
        path,
        source_duration_ms,
        in_ms: 0,
        out_ms: 1800,
        start_ms: 240,
        gain: 0.55,
        track: 0,
    });
    (t, green, red)
}

fn put(
    t: &mut Timeline,
    tools: &MediaTools,
    path: &Path,
    track: u8,
    target: OverlayPlacement,
) -> u64 {
    let id = t.fresh_id().unwrap();
    t.overlays.push(Overlay {
        id,
        media: tools.probe(path).unwrap(),
        in_ms: target.from,
        out_ms: target.to,
        start_ms: target.start,
        x: target.x,
        y: target.y,
        width: target.width,
        opacity: target.opacity,
    });
    t.set_overlay_track(id, track).unwrap();
    id
}

struct OverlayPlacement {
    start: u64,
    from: u64,
    to: u64,
    x: f32,
    y: f32,
    width: f32,
    opacity: f32,
}

fn binding(points: &[(u32, f32, f32)], strength: f32) -> MotionBinding {
    MotionBinding {
        strength,
        profile: MotionProfile {
            similarity: None,
            samples: points
                .iter()
                .enumerate()
                .map(|(i, &(at_ms, x, y))| MotionSample {
                    at_ms,
                    x,
                    y,
                    confidence: 1.0,
                    quality: if i == 0 {
                        MotionQuality::Anchor
                    } else {
                        MotionQuality::Measured
                    },
                })
                .collect(),
        },
    }
}

fn export(tools: &MediaTools, t: &Timeline, path: &Path, c: Canvas) -> Vec<u8> {
    let mut progress = Vec::new();
    render(tools, t, path, |p| progress.push(p))
        .unwrap_or_else(|error| panic!("{}: {error:#}", path.display()));
    assert_eq!(progress.last(), Some(&1.0));
    assert!(progress.windows(2).all(|pair| pair[0] <= pair[1]));
    let raw = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-threads:v",
        "1",
        "-pix_fmt",
        "rgb24",
        "-c:v",
        "rawvideo",
        "-fps_mode",
        "passthrough",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
    .stdout;
    assert_eq!(raw.len(), c.bytes() * c.fps as usize * 3);
    raw
}

fn frame(raw: &[u8], c: Canvas, index: usize) -> &[u8] {
    &raw[index * c.bytes()..(index + 1) * c.bytes()]
}

#[derive(Clone, Copy, Debug)]
struct Blob {
    x: f64,
    y: f64,
    pixels: usize,
    value: f64,
    width: usize,
}

fn blob(frame: &[u8], c: Canvas, green: bool) -> Option<Blob> {
    let mut sum = [0usize; 4];
    let mut min_x = c.w as usize;
    let mut max_x = 0;
    for (index, p) in frame.chunks_exact(3).enumerate() {
        let [r, g, b] = [i16::from(p[0]), i16::from(p[1]), i16::from(p[2])];
        let selected = if green {
            g > 110 && g - r > 48 && g - b > 43
        } else {
            r > 124 && r - g > 65 && r - b > 65
        };
        if selected {
            let x = index % c.w as usize;
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            sum[0] += 1;
            sum[1] += x;
            sum[2] += index / c.w as usize;
            sum[3] += if green { g } else { r } as usize;
        }
    }
    (sum[0] >= 5).then(|| Blob {
        x: sum[1] as f64 / sum[0] as f64,
        y: sum[2] as f64 / sum[0] as f64,
        pixels: sum[0],
        value: sum[3] as f64 / sum[0] as f64,
        width: max_x - min_x + 1,
    })
}

fn clock(tools: &MediaTools, path: &Path) -> Value {
    let sibling = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", env::consts::EXE_SUFFIX));
    let bin = if sibling.is_file() {
        sibling
    } else {
        PathBuf::from("ffprobe")
    };
    serde_json::from_slice(&run(Command::new(bin).args([
        "-v", "error", "-show_entries", "stream=codec_name,width,height,avg_frame_rate,nb_frames:frame=media_type,best_effort_timestamp_time,nb_samples:format=duration", "-of", "json",
    ]).arg(path)).stdout).unwrap()
}

fn pcm(tools: &MediaTools, path: &Path) -> Vec<u8> {
    run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map", "0:a:0", "-vn", "-ac", "2", "-ar", "48000", "-f", "f32le", "pipe:1",
    ]))
    .stdout
}

fn check_clock(tools: &MediaTools, baseline: &Path, motion: &Path, c: Canvas) {
    let info = clock(tools, baseline);
    assert_eq!(info["streams"][0]["codec_name"], "h264");
    assert_eq!(info["streams"][1]["codec_name"], "aac");
    assert_eq!(info["format"]["duration"], "3.000000");
    assert_eq!(
        info,
        clock(tools, motion),
        "overlay DNA changed audio/video presentation timing"
    );
    let ts: Vec<f64> = info["frames"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["media_type"] == "video")
        .map(|f| {
            f["best_effort_timestamp_time"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect();
    assert_eq!(ts.len(), c.fps as usize * 3);
    for (n, date) in ts.iter().enumerate() {
        assert!((date - n as f64 / f64::from(c.fps)).abs() < 1e-6);
    }
    let sound = pcm(tools, baseline);
    assert!(sound
        .chunks_exact(4)
        .any(|p| f32::from_le_bytes(p.try_into().unwrap()).abs() > 0.03));
    assert_eq!(
        sound,
        pcm(tools, motion),
        "overlay DNA changed the decoded audio mix"
    );
}

fn expected(points: &[(u32, f32, f32)], phase: f64) -> (f64, f64) {
    let ms = phase * f64::from(points.last().unwrap().0);
    let [a, b] = points.windows(2).find(|p| ms <= f64::from(p[1].0)).unwrap() else {
        unreachable!()
    };
    let u = (ms - f64::from(a.0)) / f64::from(b.0 - a.0);
    (
        f64::from(a.1) * (1.0 - u) + f64::from(b.1) * u,
        f64::from(a.2) * (1.0 - u) + f64::from(b.2) * u,
    )
}

fn even(delta: f64) -> f64 {
    2.0 * (delta.round() / 2.0).floor()
}

#[test]
fn actual_rgba_centroid_follows_local_path_on_static_and_keyframed_overlays_at_two_cadences() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tools =
        MediaTools::discover().expect("FFmpeg/FFprobe are required for Motion DNA render tests");
    for (canvas, animated, strength) in [
        (
            Canvas {
                w: 320,
                h: 180,
                fps: 20,
            },
            false,
            0.65,
        ),
        (
            Canvas {
                w: 480,
                h: 272,
                fps: 30,
            },
            true,
            0.8,
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let (mut original, green, red) = base(&tools, dir.path(), canvas);
        let id = put(
            &mut original,
            &tools,
            &green,
            0,
            OverlayPlacement {
                start: START,
                from: SOURCE_IN,
                to: SOURCE_OUT,
                x: 0.48,
                y: 0.33,
                width: 0.26,
                opacity: 0.85,
            },
        );
        let v3 = original
            .add_track(TrackKind::Video, "Independent locator".into())
            .unwrap();
        put(
            &mut original,
            &tools,
            &red,
            v3,
            OverlayPlacement {
                start: 0,
                from: 0,
                to: 2750,
                x: 0.82,
                y: 0.075,
                width: 0.12,
                opacity: 1.0,
            },
        );
        if animated {
            original.visual_fx.insert(
                id,
                VisualFx {
                    keys: vec![
                        Keyframe {
                            at_ms: 0,
                            x: 0.45,
                            y: 0.32,
                            opacity: 0.72,
                            ease: Ease::Linear,
                        },
                        Keyframe {
                            at_ms: 1600,
                            x: 0.29,
                            y: 0.45,
                            opacity: 0.90,
                            ease: Ease::Linear,
                        },
                    ],
                    mask: Some(Mask {
                        shape: MaskShape::Ellipse,
                        center_x: 0.5,
                        center_y: 0.5,
                        width: 0.87,
                        height: 0.85,
                        feather: 0.18,
                        invert: false,
                    }),
                },
            );
            original.transform_fx.insert(
                id,
                TransformFx {
                    keys: vec![TransformKey {
                        at_ms: 0,
                        scale: 1.11,
                        rotation_deg: 13.0,
                        crop: Crop {
                            left: 0.07,
                            top: 0.08,
                            right: 0.05,
                            bottom: 0.06,
                        },
                        ease: Ease::Linear,
                    }],
                },
            );
        }
        let base_path = dir.path().join("authored position.mp4");
        let before = export(&tools, &original, &base_path, canvas);
        let mut target = original.clone();
        target
            .set_motion_binding(id, Some(binding(&PATH, strength)))
            .unwrap();
        let path = dir.path().join("relative motion timeline.kadrs");
        target.save(&path).unwrap();
        let target = Timeline::load(&path).unwrap();
        assert_eq!(target.overlays, original.overlays);
        assert_eq!(target.visual_fx, original.visual_fx);
        assert_eq!(target.transform_fx, original.transform_fx);
        assert_eq!(target.motion_binding(id).unwrap().strength, strength);
        let motion_path = dir.path().join("transferred trajectory.mp4");
        let after = export(&tools, &target, &motion_path, canvas);
        check_clock(&tools, &base_path, &motion_path, canvas);
        let first = canvas.frame(START);
        let end = canvas.frame(START + SOURCE_OUT - SOURCE_IN);
        assert!(blob(frame(&after, canvas, first - 1), canvas, true).is_none());
        assert!(blob(frame(&after, canvas, end), canvas, true).is_none());
        // Both profiles below have end-start-1 divisible by 8, including
        // first/last and points strictly between the authored samples.
        for eighth in 0..=8 {
            let local = (end - first - 1) * eighth / 8;
            let n = first + local;
            let p = local as f64 / (end - first - 1) as f64;
            let (dx, dy) = expected(&PATH, p);
            let x = even(dx * f64::from(strength) * f64::from(canvas.w));
            let y = even(dy * f64::from(strength) * f64::from(canvas.h));
            let a = blob(frame(&before, canvas, n), canvas, true)
                .expect("authored green target exists");
            let b = blob(frame(&after, canvas, n), canvas, true).expect("DNA green target exists");
            let (mx, my) = (b.x - a.x, b.y - a.y);
            eprintln!("{}x{} @{}fps, animated={animated}, local={local}, P={p:.3}: centroid ({mx:+.2},{my:+.2}), expected ({x:+.0},{y:+.0})", canvas.w, canvas.h, canvas.fps);
            assert!(
                (mx - x).abs() <= 2.0 && (my - y).abs() <= 2.0,
                "motion follows quantized local time; before={a:?}, after={b:?}"
            );
            assert!(a.width.abs_diff(b.width) <= 2 && (0.92..=1.08).contains(&(b.pixels as f64/a.pixels as f64)), "moving the overlay must not change its scaled, masked, cropped or affine geometry: {a:?} vs {b:?}");
            assert!(
                (a.value - b.value).abs() < 4.0,
                "motion must not reassign the authored opacity"
            );
            let a_red = blob(frame(&before, canvas, n), canvas, false).unwrap();
            let b_red = blob(frame(&after, canvas, n), canvas, false).unwrap();
            assert!(
                (a_red.x - b_red.x).abs() < 0.7
                    && (a_red.y - b_red.y).abs() < 0.7
                    && a_red.width == b_red.width,
                "unbound V3 locator moved"
            );
        }
        if !animated {
            let mut off = target.clone();
            off.set_motion_binding(id, Some(binding(&PATH, 0.0)))
                .unwrap();
            let off_path = dir.path().join("zero-strength.mp4");
            assert_eq!(export(&tools, &off, &off_path, canvas), before);
            assert_eq!(
                fs::read(&base_path).unwrap(),
                fs::read(&off_path).unwrap(),
                "strength zero must preserve actual legacy MP4 bytes"
            );
            off.set_motion_binding(id, Some(binding(&[(0, 0.0, 0.0), (1000, 0.0, 0.0)], 1.0)))
                .unwrap();
            let flat = dir.path().join("measured but no displacement.mp4");
            assert_eq!(export(&tools, &off, &flat, canvas), before);
            assert_eq!(fs::read(&base_path).unwrap(), fs::read(flat).unwrap());
        }
    }
}

#[test]
fn near_edge_translation_clips_without_growing_legacy_fit_and_one_frame_uses_zero_anchor() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tools =
        MediaTools::discover().expect("FFmpeg/FFprobe are required for Motion DNA render tests");
    let dir = TempDir::new().unwrap();
    let c = Canvas {
        w: 320,
        h: 180,
        fps: 20,
    };
    let (mut plain, green, red) = base(&tools, dir.path(), c);
    let edge = put(
        &mut plain,
        &tools,
        &green,
        0,
        OverlayPlacement {
            start: 399,
            from: 100,
            to: 1150,
            x: 0.83,
            y: 0.26,
            width: 0.45,
            opacity: 1.0,
        },
    );
    let burst = put(
        &mut plain,
        &tools,
        &red,
        0,
        OverlayPlacement {
            start: 1100,
            from: 100,
            to: 150,
            x: 0.18,
            y: 0.70,
            width: 0.18,
            opacity: 1.0,
        },
    );
    let mut motion = plain.clone();
    motion
        .set_motion_binding(
            edge,
            Some(binding(
                &[(0, 0.0, 0.0), (500, 0.135, 0.0), (1000, -0.2, 0.0)],
                1.0,
            )),
        )
        .unwrap();
    motion
        .set_motion_binding(burst, Some(binding(&PATH, 1.0)))
        .unwrap();
    let a = export(&tools, &plain, &dir.path().join("edge ordinary.mp4"), c);
    let b = export(&tools, &motion, &dir.path().join("edge transferred.mp4"), c);
    let start = c.frame(399);
    let end = c.frame(1449);
    assert_eq!((start, end), (8, 29));
    let anchor = blob(frame(&a, c, start), c, true).unwrap();
    let cropped = blob(frame(&b, c, start + 10), c, true).unwrap();
    let moved_left = blob(frame(&b, c, end - 1), c, true).unwrap();
    eprintln!(
        "edge fit width {}px -> {}px clipped at right -> {}px after moving left",
        anchor.width, cropped.width, moved_left.width
    );
    assert!((50..=56).contains(&anchor.width));
    assert!(
        cropped.width < anchor.width / 3 && cropped.width > 4,
        "overlay should visibly clip, not shrink or clamp its position"
    );
    assert!(
        moved_left.width.abs_diff(anchor.width) <= 2
            && (moved_left.x - anchor.x + 64.0).abs() <= 2.0,
        "moving left must not recalculate static fit width"
    );
    let at = c.frame(1100);
    let before = blob(frame(&a, c, at), c, false).unwrap();
    let after = blob(frame(&b, c, at), c, false).unwrap();
    assert!(
        (before.x - after.x).abs() < 0.6
            && (before.y - after.y).abs() < 0.6
            && before.width == after.width
    );
    assert!(
        blob(frame(&b, c, at - 1), c, false).is_none()
            && blob(frame(&b, c, at + 1), c, false).is_none()
    );
}
