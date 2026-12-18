//! Compatibility of the real v7 renderer with simultaneous v6 timing and v1 effects.
use kadrs::compose::render;
use kadrs::media::MediaTools;
use kadrs::motion_blur::{BlurQuality, MotionBlur};
use kadrs::speed_curve::{CurveEase, SpeedCurve, SpeedKey};
use kadrs::timeline::{AudioClip, Overlay, Timeline, TransitionKind};
use serde_json::Value;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const WIDTH: usize = 96;
const HEIGHT: usize = 64;
const FPS: usize = 20;
const FRAME_BYTES: usize = WIDTH * HEIGHT * 3;
const AUDIO_RATE: usize = 48_000;
const RED: [u8; 3] = [210, 35, 36];
const BLUE: [u8; 3] = [38, 42, 213];
const GREEN: [u8; 3] = [32, 215, 43];

fn run(command: &mut Command) -> Output {
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("start {command:?}: {error}"));
    assert!(
        output.status.success(),
        "{command:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut command = Command::new(tools.ffmpeg());
    command.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-filter_threads",
        "1",
    ]);
    command
}

fn rgb_fixture(
    tools: &MediaTools,
    path: &Path,
    frame_count: usize,
    mut pixel: impl FnMut(usize, usize, usize) -> [u8; 3],
) {
    let raw = path.with_extension("rgb");
    {
        let mut writer = BufWriter::new(File::create(&raw).unwrap());
        for frame in 0..frame_count {
            for y in 0..HEIGHT {
                for x in 0..WIDTH {
                    writer.write_all(&pixel(frame, x, y)).unwrap();
                }
            }
        }
        writer.flush().unwrap();
    }
    run(ffmpeg(tools)
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgb24",
            "-video_size",
            "96x64",
            "-framerate",
            "20",
            "-i",
        ])
        .arg(&raw)
        .args(["-an", "-threads:v", "1", "-c:v", "ffv1", "-pix_fmt", "bgr0"])
        .arg(path));
}

fn first_scene(frame: usize, x: usize, y: usize) -> [u8; 3] {
    if (65..84).contains(&x) && (5..19).contains(&y) {
        // A small 400 ms source-clock indicator, well away from the xfade
        // and overlay probes. A 0.5x head must keep yellow on screen longer.
        return if frame < 8 {
            [242, 197, 28]
        } else {
            [36, 208, 226]
        };
    }
    let left = 2 + frame * 2 % 30;
    if (left..left + 14).contains(&x) && (7..25).contains(&y) {
        let luma = (55 + ((x - left) * 51 + y * 31 + (x - left) * y * 7) % 180) as u8;
        return [luma; 3];
    }
    RED
}

fn probe_pts(tools: &MediaTools, path: &Path) -> Value {
    let sibling = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let executable = if sibling.is_file() {
        sibling
    } else {
        PathBuf::from("ffprobe")
    };
    serde_json::from_slice(
        &run(Command::new(executable)
            .args([
                "-v", "error", "-select_streams", "v:0", "-show_frames", "-show_streams",
                "-show_entries",
                "stream=codec_name,width,height,avg_frame_rate,duration:frame=best_effort_timestamp_time",
                "-of", "json",
            ])
            .arg(path))
        .stdout,
    )
    .unwrap()
}

fn rgb_at(video: &[u8], ms: usize, x: usize, y: usize) -> [u8; 3] {
    let frame = ms * FPS / 1_000;
    let offset = frame * FRAME_BYTES + (y * WIDTH + x) * 3;
    video[offset..offset + 3].try_into().unwrap()
}

fn rms(samples: &[f32], from_ms: usize, to_ms: usize) -> f64 {
    let values = &samples[from_ms * AUDIO_RATE / 1_000..to_ms * AUDIO_RATE / 1_000];
    (values
        .iter()
        .map(|value| f64::from(*value).powi(2))
        .sum::<f64>()
        / values.len() as f64)
        .sqrt()
}

#[test]
fn vector_blur_with_speed_curve_trail_xfade_and_independent_media_keeps_one_clock() {
    let tools =
        MediaTools::discover().expect("install FFmpeg and ffprobe for render integration tests");
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first retimed V1.mkv");
    let second = dir.path().join("following V1.mkv");
    let pip = dir.path().join("anchored V2.mkv");
    let tone = dir.path().join("anchored A1.wav");
    let output = dir.path().join("combined vector.mp4");
    rgb_fixture(&tools, &first, 32, first_scene);
    rgb_fixture(&tools, &second, 20, |_, _, _| BLUE);
    rgb_fixture(&tools, &pip, 6, |_, _, _| GREEN);
    run(ffmpeg(&tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=997:sample_rate=48000:duration=0.35",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(&tone));

    let mut timeline = Timeline::default();
    timeline.base.width = WIDTH as u32;
    timeline.base.height = HEIGHT as u32;
    timeline.base.fps = FPS as u32;
    let a = timeline.append_video(tools.probe(&first).unwrap()).unwrap();
    let b = timeline
        .append_video(tools.probe(&second).unwrap())
        .unwrap();
    timeline.base.clips[0].blur_frames = 3;
    timeline
        .set_motion_blur(
            a,
            Some(MotionBlur {
                amount: 80,
                shutter_degrees: 180,
                quality: BlurQuality::Fast,
            }),
        )
        .unwrap();
    timeline
        .set_speed_curve(
            a,
            Some(SpeedCurve {
                keys: vec![
                    SpeedKey {
                        source_ms: 0,
                        speed: 0.5,
                        ease: CurveEase::Hold,
                    },
                    SpeedKey {
                        source_ms: 400,
                        speed: 2.0,
                        ease: CurveEase::Hold,
                    },
                ],
            }),
        )
        .unwrap();
    timeline.set_gap_before(a, 150).unwrap();
    timeline
        .set_transition(a, Some((TransitionKind::Dissolve, 350)))
        .unwrap();
    let pip_id = timeline.fresh_id().unwrap();
    timeline.overlays.push(Overlay {
        id: pip_id,
        media: tools.probe(&pip).unwrap(),
        in_ms: 0,
        out_ms: 300,
        start_ms: 850,
        x: 0.68,
        y: 0.59,
        width: 0.25,
        opacity: 1.0,
    });
    let tone_id = timeline.fresh_id().unwrap();
    let (path, duration) = tools.probe_audio(&tone).unwrap();
    timeline.audio.push(AudioClip {
        id: tone_id,
        path,
        source_duration_ms: duration,
        in_ms: 0,
        out_ms: 350,
        start_ms: 750,
        gain: 1.0,
        track: 0,
    });
    assert_eq!(timeline.primary_duration_ms(a), Some(1_400));
    assert_eq!(timeline.primary_duration_ms(b), Some(1_000));
    assert_eq!(timeline.duration_ms(), 2_200);
    assert_eq!(
        timeline
            .video_spans()
            .into_iter()
            .map(|s| (s.start_ms, s.end_ms))
            .collect::<Vec<_>>(),
        vec![(150, 1_550), (1_200, 2_200)]
    );
    timeline.validate().unwrap();
    render(&tools, &timeline, &output, |_| {})
        .unwrap_or_else(|error| panic!("combined V1/V2/A1 render: {error:#}"));

    let probe = probe_pts(&tools, &output);
    let video_stream = &probe["streams"][0];
    assert_eq!(video_stream["codec_name"], "h264");
    assert_eq!(video_stream["width"], WIDTH);
    assert_eq!(video_stream["height"], HEIGHT);
    assert_eq!(video_stream["avg_frame_rate"], "20/1");
    let duration: f64 = video_stream["duration"].as_str().unwrap().parse().unwrap();
    assert!((duration - 2.2).abs() < 0.000_1, "duration {duration}");
    let pts = probe["frames"].as_array().unwrap();
    assert_eq!(pts.len(), 44);
    for (index, frame) in pts.iter().enumerate() {
        let timestamp: f64 = frame["best_effort_timestamp_time"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            (timestamp - index as f64 / FPS as f64).abs() < 0.000_01,
            "frame {index} PTS: {timestamp}"
        );
    }

    let rgb = run(ffmpeg(&tools)
        .args(["-threads", "1", "-i"])
        .arg(&output)
        .args([
            "-map",
            "0:v:0",
            "-an",
            "-threads:v",
            "1",
            "-c:v",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-f",
            "rawvideo",
            "pipe:1",
        ]))
    .stdout;
    assert_eq!(rgb.len(), 44 * FRAME_BYTES);
    let black = rgb_at(&rgb, 50, 48, 35);
    assert!(
        black.into_iter().max().unwrap() < 16,
        "leading gap: {black:?}"
    );
    let yellow = rgb_at(&rgb, 850, 74, 12);
    let cyan = rgb_at(&rgb, 1_100, 74, 12);
    assert!(
        yellow[0] > 170 && yellow[2] < 95,
        "speed curve's held yellow head: {yellow:?}"
    );
    assert!(
        cyan[0] < 100 && cyan[2] > 150,
        "speed curve's cyan tail: {cyan:?}"
    );
    let before_pip = rgb_at(&rgb, 800, 73, 45);
    let pip_pixel = rgb_at(&rgb, 850, 73, 45);
    let after_pip = rgb_at(&rgb, 1_150, 73, 45);
    assert!(
        before_pip[0] > 165 && before_pip[1] < 85,
        "before PiP: {before_pip:?}"
    );
    assert!(
        pip_pixel[1] > 150 && pip_pixel[0] < 90,
        "anchored PiP: {pip_pixel:?}"
    );
    assert!(
        after_pip[0] > 165 && after_pip[1] < 85,
        "after PiP: {after_pip:?}"
    );
    let blend = rgb_at(&rgb, 1_350, 48, 35);
    assert!(
        (75..=185).contains(&blend[0]) && (75..=185).contains(&blend[2]),
        "not a real cross-fade: {blend:?}"
    );
    let last = rgb_at(&rgb, 2_150, 48, 35);
    assert!(last[2] > 170 && last[0] < 90, "trailing clip: {last:?}");

    let audio_bytes = run(ffmpeg(&tools).arg("-i").arg(&output).args([
        "-map", "0:a:0", "-vn", "-ac", "1", "-ar", "48000", "-f", "f32le", "pipe:1",
    ]))
    .stdout;
    let samples: Vec<f32> = audio_bytes
        .chunks_exact(4)
        .map(|p| f32::from_le_bytes(p.try_into().unwrap()))
        .collect();
    assert!(
        (105_600..=106_624).contains(&samples.len()),
        "expected AAC length near 105600 samples, got {}",
        samples.len()
    );
    let before = rms(&samples, 600, 700);
    let anchored = rms(&samples, 800, 1_050);
    let after = rms(&samples, 1_150, 1_250);
    assert!(
        anchored > 0.045 && before < 0.01 && after < 0.01,
        "independent A1 timing: {before:.5} / {anchored:.5} / {after:.5}"
    );
}
