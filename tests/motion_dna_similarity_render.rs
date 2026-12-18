//! Real composed Motion DNA similarity checked against independent 2-D
//! landmark geometry. Tests use genuine local FFmpeg sources and export.
use kadrs::{
    compose::render_with_settings,
    effects::Ease,
    export_settings::{ExportSettings, VideoRate},
    media::MediaTools,
    model::Media,
    motion_dna::{
        MotionBinding, MotionProfile, MotionQuality, MotionSample, MotionSimilarity,
        SimilaritySample,
    },
    timeline::{Overlay, Timeline},
    transform::{Crop, TransformFx, TransformKey},
};
use std::{fs, path::Path, process::Command};

const W: usize = 224;
const H: usize = 144;
const FRAME: usize = W * H * 3;
const TOP_LEFT: [f64; 2] = [80.0, 42.0];
const MARKS: [[f64; 2]; 4] = [[18.5, 12.5], [45.5, 12.5], [45.5, 32.5], [18.5, 32.5]];
const ANGLE: f64 = 11.0;
const SCALE: f32 = 0.9;
const STRENGTH: f32 = 1.2;

fn run(cmd: &mut Command) -> Vec<u8> {
    let output = cmd.output().unwrap_or_else(|e| panic!("{cmd:?}: {e}"));
    assert!(
        output.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut command = Command::new(tools.ffmpeg());
    command.args([
        "-hide_banner",
        "-v",
        "error",
        "-nostdin",
        "-filter_threads",
        "1",
    ]);
    command
}

fn sources(tools: &MediaTools, base: &Path, overlay: &Path) {
    run(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            "color=c=0x20262d:s=224x144:r=120:d=1",
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=exprs='0.18*sin(2*PI*421*t)|0.25*sin(2*PI*733*t)':s=48000:d=1:c=stereo",
            "-c:v",
            "libx264",
            "-crf",
            "0",
            "-threads:v",
            "1",
            "-video_track_timescale",
            "120",
            "-c:a",
            "aac",
        ])
        .arg(base));
    let chart="color=c=0x141921:s=64x44:r=120:d=1,drawbox=x=16:y=10:w=6:h=6:c=red:t=fill,drawbox=x=43:y=10:w=6:h=6:c=lime:t=fill,drawbox=x=43:y=30:w=6:h=6:c=blue:t=fill,drawbox=x=16:y=30:w=6:h=6:c=yellow:t=fill";
    run(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            chart,
            "-c:v",
            "libx264",
            "-crf",
            "0",
            "-threads:v",
            "1",
            "-video_track_timescale",
            "120",
        ])
        .arg(overlay));
}

fn binding(
    strength: f32,
    translation_enabled: bool,
    zoom_enabled: bool,
    roll_enabled: bool,
    stationary: bool,
) -> MotionBinding {
    let base = [
        (0, 0.0, 0.0, MotionQuality::Anchor),
        (300, 0.17, -0.14, MotionQuality::Measured),
        (1000, 0.09, 0.2, MotionQuality::Measured),
    ];
    let samples = base
        .into_iter()
        .map(|(at_ms, x, y, quality)| MotionSample {
            at_ms,
            x: if stationary { 0.0 } else { x },
            y: if stationary { 0.0 } else { y },
            confidence: 1.0,
            quality,
        })
        .collect();
    let similarity = [(0.0, 0.0), (-0.225, -18.0), (0.55, 45.0)]
        .into_iter()
        .map(|(log2_zoom, roll_deg)| SimilaritySample {
            log2_zoom: if stationary { 0.0 } else { log2_zoom },
            roll_deg: if stationary { 0.0 } else { roll_deg },
        })
        .collect();
    MotionBinding {
        strength,
        profile: MotionProfile {
            samples,
            similarity: Some(MotionSimilarity {
                source_clock: None,
                samples: similarity,
                translation_enabled,
                zoom_enabled,
                roll_enabled,
            }),
        },
    }
}

fn output(tools: &MediaTools, cut: &Timeline, p: &Path, fps: u32) {
    let settings = ExportSettings {
        fps,
        video_rate: VideoRate::Crf(0),
        ..ExportSettings::from_timeline(cut)
    };
    render_with_settings(tools, cut, p, &settings, |_| {})
        .unwrap_or_else(|e| panic!("{p:?}: {e:#}"));
}

fn load(tools: &MediaTools, p: &Path, video: bool) -> Vec<u8> {
    let mut command = ffmpeg(tools);
    command.arg("-i").arg(p);
    if video {
        command.args([
            "-map",
            "0:v:0",
            "-pix_fmt",
            "rgb24",
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-f",
            "rawvideo",
        ]);
    } else {
        command.args(["-map", "0:a:0", "-c:a", "pcm_f32le", "-f", "f32le"]);
    }
    run(command.arg("pipe:1"))
}

fn assert_pts(tools: &MediaTools, p: &Path, fps: u32) {
    let ffprobe = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let data = run(Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_streams",
            "-show_frames",
            "-show_entries",
            "stream=time_base,duration_ts:frame=best_effort_timestamp",
            "-of",
            "json",
        ])
        .arg(p));
    let json: serde_json::Value = serde_json::from_slice(&data).unwrap();
    assert_eq!(json["streams"][0]["time_base"], format!("1/{fps}"));
    assert_eq!(json["streams"][0]["duration_ts"], fps);
    let frames = json["frames"].as_array().unwrap();
    assert_eq!(frames.len(), fps as usize);
    for (i, f) in frames.iter().enumerate() {
        assert_eq!(f["best_effort_timestamp"], i as u64);
    }
}

fn centroids(rgb: &[u8]) -> [[f64; 2]; 4] {
    let mut votes = [[0_u64; 3]; 4];
    for (i, p) in rgb.chunks_exact(3).enumerate() {
        let cat = match p {
            [r, g, b] if *r > 145 && *g < 105 && *b < 105 => 0,
            [r, g, b] if *g > 145 && *r < 105 && *b < 105 => 1,
            [r, g, b] if *b > 145 && *r < 105 && *g < 105 => 2,
            [r, g, b] if *r > 145 && *g > 145 && *b < 105 => 3,
            _ => continue,
        };
        votes[cat][0] += (i % W) as u64;
        votes[cat][1] += (i / W) as u64;
        votes[cat][2] += 1;
    }
    votes.map(|[x, y, n]| {
        assert!(n >= 8, "missing colored landmark: {votes:?}");
        [x as f64 / n as f64, y as f64 / n as f64]
    })
}

fn points_at(progress: f64) -> [[f64; 2]; 4] {
    let interpolate = |mid: f32, end: f32| {
        let (mid, end) = (f64::from(mid), f64::from(end));
        if progress <= 0.3 {
            mid * progress / 0.3
        } else {
            mid + (end - mid) * (progress - 0.3) / 0.7
        }
    };
    let roll = (ANGLE + f64::from(STRENGTH) * interpolate(-18.0, 45.0)).to_radians();
    let (sin, cos) = roll.sin_cos();
    let gain = f64::from(SCALE) * (f64::from(STRENGTH) * interpolate(-0.225, 0.55)).exp2();
    MARKS.map(|[x, y]| {
        let (x, y) = (x - 32.0, y - 22.0);
        [
            TOP_LEFT[0] + 32.0 + gain * (cos * x - sin * y),
            TOP_LEFT[1] + 22.0 + gain * (sin * x + cos * y),
        ]
    })
}

#[test]
fn true_clockwise_roll_and_log_zoom_preserve_center_pts_and_pcm_in_native_composer() {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe");
    let dir = tempfile::tempdir().unwrap();
    let picture = dir.path().join("ordinary-h264-and-stereo.mp4");
    let overlay = dir.path().join("original-quad-landmarks.mp4");
    sources(&tools, &picture, &overlay);
    let mut cut = Timeline::default();
    cut.base.width = W as u32;
    cut.base.height = H as u32;
    cut.base.fps = 120;
    cut.append_video(tools.probe(&picture).unwrap()).unwrap();
    let id = cut.fresh_id().unwrap();
    cut.overlays.push(Overlay {
        id,
        media: tools.probe(&overlay).unwrap(),
        in_ms: 125,
        out_ms: 625,
        start_ms: 250,
        x: TOP_LEFT[0] as f32 / W as f32,
        y: TOP_LEFT[1] as f32 / H as f32,
        width: 64.0 / W as f32,
        opacity: 1.0,
    });
    cut.transform_fx.insert(
        id,
        TransformFx {
            keys: vec![TransformKey {
                at_ms: 0,
                scale: SCALE,
                rotation_deg: ANGLE as f32,
                crop: Crop {
                    left: 0.04,
                    ..Crop::default()
                },
                ease: Ease::Linear,
            }],
        },
    );
    let mut moved = cut.clone();
    moved
        .set_motion_binding(id, Some(binding(STRENGTH, false, true, true, false)))
        .unwrap();
    for fps in [24, 60, 120] {
        let flat = dir.path().join(format!("ordinary-{fps}.mp4"));
        let shifted = dir.path().join(format!("similarity-{fps}.mp4"));
        output(&tools, &cut, &flat, fps);
        output(&tools, &moved, &shifted, fps);
        for p in [&flat, &shifted] {
            assert_pts(&tools, p, fps);
        }
        assert_eq!(load(&tools, &flat, false), load(&tools, &shifted, false));
        let flat = load(&tools, &flat, true);
        let shifted = load(&tools, &shifted, true);
        assert_eq!(flat.len(), FRAME * fps as usize);
        assert_eq!(shifted.len(), flat.len());
        let start = fps as usize / 4;
        let len = fps as usize / 2;
        assert_eq!(shifted[..start * FRAME], flat[..start * FRAME]);
        assert_eq!(
            shifted[(start + len) * FRAME..],
            flat[(start + len) * FRAME..]
        );
        for k in [0, 1, len / 3, len / 2, len - 2, len - 1] {
            let n = start + k;
            let current = centroids(&shifted[n * FRAME..(n + 1) * FRAME]);
            let expected = points_at(k as f64 / (len - 1) as f64);
            for (actual, expected) in current.into_iter().zip(expected) {
                assert!(
                    (actual[0] - expected[0]).hypot(actual[1] - expected[1]) <= 2.3,
                    "{fps}fps local={k}/{len}: {actual:?} vs {expected:?}"
                );
            }
        }
        let n = start + len - 1;
        assert_ne!(
            &shifted[n * FRAME..(n + 1) * FRAME],
            &flat[n * FRAME..(n + 1) * FRAME]
        );
    }
    let reference = dir.path().join("ordinary-24.mp4");
    for (i, profile) in [
        binding(STRENGTH, false, false, false, false), // all flags off, raw retained
        binding(0.0, true, true, true, false),         // zero strength
        binding(STRENGTH, true, true, true, true),     // no signed movement anywhere
    ]
    .into_iter()
    .enumerate()
    {
        let mut off = cut.clone();
        off.set_motion_binding(id, Some(profile)).unwrap();
        let p = dir.path().join(format!("no-op-{i}.mp4"));
        output(&tools, &off, &p, 24);
        assert_eq!(
            fs::read(&p).unwrap(),
            fs::read(&reference).unwrap(),
            "no-op path added a stage"
        );
    }

    // At 24p this 10ms placement occupies a single frame, so even a
    // genuinely changing profile only samples its neutral fixed anchor.
    let mut single = cut;
    single.overlays[0].out_ms = 135;
    assert_eq!(single.overlays[0].out_ms - single.overlays[0].in_ms, 10);
    let mut bound_single = single.clone();
    bound_single
        .set_motion_binding(id, Some(binding(STRENGTH, false, true, true, false)))
        .unwrap();
    let p = dir.path().join("one-frame-ordinary.mp4");
    let q = dir.path().join("one-frame-bound.mp4");
    output(&tools, &single, &p, 24);
    output(&tools, &bound_single, &q, 24);
    assert_eq!(fs::read(&p).unwrap(), fs::read(&q).unwrap());
}

#[test]
fn oversized_geometry_and_aggregate_fail_before_media_or_output() {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe");
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("never-exists.mp4");
    let out = dir.path().join("should-not-exist.mp4");
    let cut = |width: u32, height: u32, out_ms: u64| {
        let mut cut = Timeline::default();
        cut.base.width = width;
        cut.base.height = height;
        cut.base.fps = 120;
        cut.overlays.push(Overlay {
            id: 1,
            media: Media {
                path: missing.clone(),
                duration_ms: out_ms,
                has_audio: false,
            },
            in_ms: 0,
            out_ms,
            start_ms: 0,
            x: 0.0,
            y: 0.0,
            width: 1.0,
            opacity: 1.0,
        });
        cut.set_motion_binding(1, Some(binding(2.0, false, true, true, false)))
            .unwrap();
        cut
    };
    for (test, message) in [
        (cut(8192, 4608, 500), "working pixels per frame"),
        (cut(960, 540, 20_000), "working pixel-frames"),
    ] {
        let error = kadrs::compose::render(&tools, &test, &out, |_| {}).unwrap_err();
        assert!(format!("{error:#}").contains(message), "{error:#}");
        assert!(!out.exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
