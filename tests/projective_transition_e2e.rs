//! Independent visual/PCM assertions on production FFmpeg exports. The two
//! source cards are planar images with known asymmetric landmark positions;
//! these tests never evaluate the renderer's projection equations.

use kadrs::{
    compose::render,
    media::MediaTools,
    projection_settings::{ProjectionDirection, ProjectionEase, TransitionProjection},
    timeline::{AudioClip, Timeline, TransitionKind},
};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::Mutex,
};
use tempfile::TempDir;

const WIDTH: usize = 240;
const HEIGHT: usize = 136;
const FPS: usize = 20;
const FRAME_BYTES: usize = WIDTH * HEIGHT * 3;
const FRAMES: usize = 44;
const SEAM_START: usize = 16;
const SEAM_END: usize = 32;
const RATE: usize = 48_000;
const BACKGROUNDS: [[u8; 3]; 2] = [[40, 43, 48], [88, 59, 39]];
const MARKS: [(usize, usize, usize, [u8; 3]); 5] = [
    (74, 35, 7, [240, 32, 35]),
    (165, 35, 6, [42, 236, 38]),
    (74, 100, 8, [30, 60, 242]),
    (165, 100, 7, [246, 30, 218]),
    (119, 68, 6, [24, 230, 232]),
];
static SERIAL: Mutex<()> = Mutex::new(());

fn run(cmd: &mut Command) -> Output {
    let result = cmd
        .output()
        .unwrap_or_else(|e| panic!("start {cmd:?}: {e}"));
    assert!(
        result.status.success(),
        "{cmd:?}: {}\n{}",
        result.status,
        String::from_utf8_lossy(&result.stderr)
    );
    result
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut cmd = Command::new(tools.ffmpeg());
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-filter_threads",
        "1",
    ]);
    cmd
}

fn sine(hz: usize, duration: &str) -> String {
    format!("sine=frequency={hz}:sample_rate={RATE}:duration={duration}")
}

fn card(side: usize, mirrored: bool) -> Vec<u8> {
    let mut ppm = format!("P6\n{WIDTH} {HEIGHT}\n255\n").into_bytes();
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let x = if mirrored { WIDTH - 1 - x } else { x };
            let mut px = BACKGROUNDS[side];
            // Low-saturation orthogonal grid, asymmetric fiducials, no motion
            // on either source: every geometric change is from the seam.
            if x % 20 == 6 || y % 16 == 4 {
                px = if side == 0 {
                    [71, 76, 80]
                } else {
                    [127, 95, 55]
                };
            }
            if (26..51).contains(&x) && (24..36).contains(&y) {
                px = if side == 0 {
                    [160, 162, 162]
                } else {
                    [208, 154, 86]
                };
            }
            if (182..211).contains(&x) && (97..120).contains(&y) {
                px = if side == 0 {
                    [112, 115, 116]
                } else {
                    [124, 96, 66]
                };
            }
            if side == 0 {
                for (mx, my, r, color) in MARKS {
                    if x.abs_diff(mx).pow(2) + y.abs_diff(my).pow(2) <= r * r {
                        px = color;
                    }
                }
            }
            ppm.extend(px);
        }
    }
    ppm
}

fn source(tools: &MediaTools, dir: &Path, side: usize, mirrored: bool) -> PathBuf {
    let stem = format!("card-{side}-{mirrored}");
    let ppm = dir.join(format!("{stem}.ppm"));
    let video = dir.join(format!("{stem}.mkv"));
    fs::write(&ppm, card(side, mirrored)).unwrap();
    run(ffmpeg(tools)
        .args(["-threads", "1", "-loop", "1", "-framerate", "20", "-i"])
        .arg(&ppm)
        .args([
            "-f",
            "lavfi",
            "-i",
            &sine(if side == 0 { 440 } else { 700 }, "2"),
            "-t",
            "2",
            "-c:v",
            "ffv1",
            "-threads:v",
            "1",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(&video));
    video
}

fn fixture(tools: &MediaTools, dir: &Path, mirror: bool) -> (Timeline, u64) {
    let a = source(tools, dir, 0, mirror);
    let b = source(tools, dir, 1, mirror);
    let bed = dir.join(format!("bed-{mirror}.wav"));
    run(ffmpeg(tools)
        .args(["-f", "lavfi", "-i", &sine(1160, "1.7"), "-c:a", "pcm_s16le"])
        .arg(&bed));
    let mut t = Timeline::default();
    t.base.width = WIDTH as u32;
    t.base.height = HEIGHT as u32;
    t.base.fps = FPS as u32;
    let left = t.append_video(tools.probe(&a).unwrap()).unwrap();
    t.append_video(tools.probe(&b).unwrap()).unwrap();
    t.base.trim(0, 200, 1700).unwrap();
    t.base.trim(1, 300, 1700).unwrap();
    t.set_gap_before(left, 100).unwrap();
    let (path, source_duration_ms) = tools.probe_audio(&bed).unwrap();
    let bed_id = t.fresh_id().unwrap();
    t.audio.push(AudioClip {
        id: bed_id,
        path,
        source_duration_ms,
        in_ms: 0,
        out_ms: 1700,
        start_ms: 400,
        gain: 0.6,
        track: 0,
    });
    (t, left)
}

fn projected(
    t: &Timeline,
    left: u64,
    kind: TransitionKind,
    direction: ProjectionDirection,
    ease: ProjectionEase,
    strength: u16,
) -> Timeline {
    let mut t = t.clone();
    t.set_transition_with_projection(
        left,
        Some((
            kind,
            800,
            TransitionProjection {
                direction,
                ease,
                strength,
            },
        )),
    )
    .unwrap();
    t
}

fn export(tools: &MediaTools, timeline: &Timeline, path: &Path) -> Vec<u8> {
    assert_eq!(timeline.duration_ms(), 2200);
    let placement: Vec<_> = timeline
        .video_spans()
        .iter()
        .map(|s| (s.start_ms, s.end_ms))
        .collect();
    assert_eq!(placement, [(100, 1600), (800, 2200)]);
    let mut progress = Vec::new();
    render(tools, timeline, path, |p| progress.push(p))
        .unwrap_or_else(|e| panic!("export {}: {e:#}", path.display()));
    assert_eq!(progress.last().copied(), Some(1.0));
    assert!(progress
        .iter()
        .all(|p| p.is_finite() && (0.0..=1.0).contains(p)));
    assert!(progress.windows(2).all(|pair| pair[0] <= pair[1]));
    let frames = run(ffmpeg(tools).args(["-threads", "1", "-i"]).arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-threads:v",
        "1",
        "-c:v",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "-fps_mode",
        "passthrough",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
    .stdout;
    assert_eq!(
        frames.len(),
        FRAME_BYTES * FRAMES,
        "{} frame count",
        path.display()
    );
    frames
}

fn frame(frames: &[u8], n: usize) -> &[u8] {
    &frames[n * FRAME_BYTES..(n + 1) * FRAME_BYTES]
}

fn mae(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b)
        .map(|(&a, &b)| f64::from(a.abs_diff(b)))
        .sum::<f64>()
        / a.len() as f64
}

fn mirror(frame: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(FRAME_BYTES);
    for line in frame.chunks_exact(3 * WIDTH) {
        for px in line.chunks_exact(3).rev() {
            result.extend(px);
        }
    }
    result
}

#[derive(Clone, Copy, Debug)]
struct Point {
    x: f64,
    y: f64,
}

fn locations(frame: &[u8]) -> [Option<Point>; 5] {
    let mut sums = [(0usize, 0usize, 0usize); 5];
    for (i, p) in frame.chunks_exact(3).enumerate() {
        let [r, g, b] = [p[0], p[1], p[2]];
        let class = if r > 154 && g < 95 && b < 90 {
            Some(0)
        } else if g > 155 && r < 100 && b < 105 {
            Some(1)
        } else if b > 155 && r < 100 && g < 115 {
            Some(2)
        } else if r > 154 && b > 140 && g < 95 {
            Some(3)
        } else if g > 150 && b > 150 && r < 100 {
            Some(4)
        } else {
            None
        };
        if let Some(class) = class {
            sums[class].0 += i % WIDTH;
            sums[class].1 += i / WIDTH;
            sums[class].2 += 1;
        }
    }
    sums.map(|(x, y, n)| {
        (n >= 9).then_some(Point {
            x: x as f64 / n as f64,
            y: y as f64 / n as f64,
        })
    })
}

fn edge_lengths(locations: &[Option<Point>; 5]) -> Option<(f64, f64)> {
    let [a, b, c, d, _] = *locations;
    let (a, b, c, d) = (a?, b?, c?, d?);
    Some(((a.x - c.x).hypot(a.y - c.y), (b.x - d.x).hypot(b.y - d.y)))
}

fn edge_asymmetry(locations: &[Option<Point>; 5]) -> Option<f64> {
    edge_lengths(locations).map(|(a, b)| (a - b).abs() / a.max(b))
}

fn ffprobe(tools: &MediaTools, path: &Path) -> Value {
    let adjacent = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let probe = if adjacent.is_file() {
        adjacent
    } else {
        PathBuf::from("ffprobe")
    };
    serde_json::from_slice(&run(Command::new(probe)
        .args(["-v", "error", "-show_entries", "stream=codec_name,avg_frame_rate,nb_frames,width,height:frame=media_type,best_effort_timestamp_time:format=duration", "-of", "json"])
        .arg(path)).stdout).unwrap()
}

fn audio(tools: &MediaTools, path: &Path) -> Vec<f32> {
    run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map", "0:a:0", "-vn", "-f", "f32le", "-ac", "1", "-ar", "48000", "pipe:1",
    ]))
    .stdout
    .chunks_exact(4)
    .map(|p| f32::from_le_bytes(p.try_into().unwrap()))
    .collect()
}

fn band(samples: &[f32], from: usize, to: usize, hz: usize) -> f64 {
    let samples = &samples[from * RATE / 1000..to * RATE / 1000];
    let w = std::f64::consts::TAU * hz as f64 / RATE as f64;
    let (a, b) = samples
        .iter()
        .enumerate()
        .fold((0., 0.), |(a, b), (i, &v)| {
            let (s, c) = (i as f64 * w).sin_cos();
            (a + f64::from(v) * s, b + f64::from(v) * c)
        });
    a.hypot(b) / samples.len() as f64
}

#[test]
fn all_three_transitions_project_a_true_plane_and_mirror_direction() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for render E2E");
    let dir = TempDir::new().unwrap();
    let (base, left) = fixture(&tools, dir.path(), false);
    let (flipped, flipped_left) = fixture(&tools, dir.path(), true);
    let kinds = [
        TransitionKind::PerspectiveFlip,
        TransitionKind::PerspectiveSwing,
        TransitionKind::PerspectivePush,
    ];
    let mut variants = Vec::new();
    for kind in kinds {
        let lhs = projected(
            &base,
            left,
            kind,
            ProjectionDirection::Left,
            ProjectionEase::Linear,
            100,
        );
        let rhs = projected(
            &flipped,
            flipped_left,
            kind,
            ProjectionDirection::Right,
            ProjectionEase::Linear,
            100,
        );
        let lhs = export(&tools, &lhs, &dir.path().join(format!("{kind:?}-left.mp4")));
        let rhs = export(
            &tools,
            &rhs,
            &dir.path().join(format!("{kind:?}-right.mp4")),
        );
        let outset = locations(frame(&lhs, SEAM_START - 1));
        assert!(
            edge_asymmetry(&outset).unwrap() < 0.025,
            "flat source grid has parallel, equal vertical edges"
        );
        assert!(
            mae(frame(&lhs, SEAM_START - 1), frame(&lhs, SEAM_START)) < 2.5,
            "{kind:?} must start exactly on A"
        );
        assert!(
            mae(frame(&lhs, SEAM_END), frame(&lhs, FRAMES - 1)) < 2.5,
            "{kind:?} must end exactly on B"
        );
        let mut perspective_frames = 0;
        for step in [2, 4, 6, 8, 12, 14] {
            let index = SEAM_START + step;
            let left = frame(&lhs, index);
            let right = frame(&rhs, index);
            let mirror_error = mae(left, &mirror(right));
            let positions = locations(left);
            let depth = edge_asymmetry(&positions);
            eprintln!("{kind:?} P={:.3}: lengths={:?}, asymmetry={depth:?}, mirrored MAE={mirror_error:.2}", step as f64 / 16.0, edge_lengths(&positions));
            assert!(mirror_error < 8.0, "{kind:?} step {step}: direction does not mirror source plane: MAE={mirror_error:.2}");
            if depth.is_some_and(|ratio| ratio > 0.05) {
                perspective_frames += 1;
            }
        }
        assert!(perspective_frames >= 2, "{kind:?}: need at least two interior frames with >5% edge-length asymmetry; planar XY scale/translation cannot satisfy this");
        variants.push(lhs);
    }
    for (a, b) in [(0, 1), (0, 2), (1, 2)] {
        let differences: Vec<_> = [4, 8, 12]
            .map(|step| {
                mae(
                    frame(&variants[a], SEAM_START + step),
                    frame(&variants[b], SEAM_START + step),
                )
            })
            .to_vec();
        eprintln!(
            "variant profiles {:?}/{:?}, MAE {differences:?}",
            kinds[a], kinds[b]
        );
        assert!(
            differences.iter().filter(|&&e| e > 4.0).count() >= 2,
            "perspective variant outputs too similar: {differences:?}"
        );
    }
}

#[test]
fn controls_change_exposure_but_not_exact_seam_clock_or_audio_and_v7_still_opens() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for render E2E");
    let dir = TempDir::new().unwrap();
    let (base, left) = fixture(&tools, dir.path(), false);
    let original = projected(
        &base,
        left,
        TransitionKind::PerspectiveFlip,
        ProjectionDirection::Left,
        ProjectionEase::Linear,
        100,
    );
    let save_path = dir.path().join("v8-project.kadrs");
    original.save(&save_path).unwrap();
    let v8 = Timeline::load(&save_path).unwrap();
    assert_eq!(v8, original);
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(save_path).unwrap()).unwrap()["version"],
        10
    );
    let strong_mp4 = dir.path().join("strong.mp4");
    let strong = export(&tools, &v8, &strong_mp4);
    let weak_t = projected(
        &base,
        left,
        TransitionKind::PerspectiveFlip,
        ProjectionDirection::Left,
        ProjectionEase::Linear,
        25,
    );
    let weak_mp4 = dir.path().join("weak.mp4");
    let weak = export(&tools, &weak_t, &weak_mp4);
    let eased_t = projected(
        &base,
        left,
        TransitionKind::PerspectiveFlip,
        ProjectionDirection::Left,
        ProjectionEase::Smooth,
        100,
    );
    let eased_mp4 = dir.path().join("eased.mp4");
    let eased = export(&tools, &eased_t, &eased_mp4);
    let flat = frame(&strong, SEAM_START - 1);
    let first_quarter = SEAM_START + 4;
    let last_quarter = SEAM_START + 12;
    let early_linear = mae(flat, frame(&strong, first_quarter));
    let early_smooth = mae(flat, frame(&eased, first_quarter));
    let late_linear = mae(frame(&strong, SEAM_END), frame(&strong, last_quarter));
    let late_smooth = mae(frame(&strong, SEAM_END), frame(&eased, last_quarter));
    let strength_shift = mae(frame(&strong, first_quarter), frame(&weak, first_quarter));
    eprintln!("quarter-frame smooth vs linear early distance {early_smooth:.2}/{early_linear:.2}, late {late_smooth:.2}/{late_linear:.2}; strength 25→100 MAE {strength_shift:.2}");
    assert!(
        early_linear > early_smooth + 1.5 && late_linear > late_smooth + 1.5,
        "Smooth must leave A slower and arrive at B sooner at the same timestamps"
    );
    assert!(
        strength_shift > 4.0,
        "strength must change the projected picture at identical phase"
    );
    let zero = vec![0; FRAME_BYTES];
    for frames in [&strong, &weak, &eased] {
        assert!(mae(frame(frames, 0), &zero) < 1.0 && mae(frame(frames, 1), &zero) < 1.0);
        assert!(
            mae(frame(frames, 2), &zero) > 25.0,
            "first clip begins at exactly 100 ms"
        );
        assert!(
            mae(frame(frames, 15), frame(frames, 16)) < 2.5,
            "transition starts at exactly 800 ms"
        );
        assert!(
            mae(frame(frames, 32), frame(frames, 43)) < 2.5,
            "only clip B remains at exactly 1600 ms"
        );
    }
    let metadata = ffprobe(&tools, &strong_mp4);
    assert_eq!(metadata["streams"][0]["codec_name"], "h264");
    assert_eq!(metadata["streams"][0]["width"], WIDTH);
    assert_eq!(metadata["streams"][0]["height"], HEIGHT);
    assert_eq!(metadata["streams"][0]["avg_frame_rate"], "20/1");
    assert_eq!(metadata["streams"][1]["codec_name"], "aac");
    assert_eq!(metadata["format"]["duration"], "2.200000");
    let pts: Vec<f64> = metadata["frames"]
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
    assert_eq!(pts.len(), FRAMES);
    for (i, timestamp) in pts.iter().enumerate() {
        assert!(
            (timestamp - i as f64 / FPS as f64).abs() < 1e-5,
            "wrong frame {i} PTS: {timestamp}"
        );
    }
    let mut legacy = base;
    legacy
        .set_transition(left, Some((TransitionKind::WipeLeft, 800)))
        .unwrap();
    let mut v7 = json!({"version":7,"timeline":&legacy});
    v7["timeline"]
        .as_object_mut()
        .unwrap()
        .remove("transition_projections");
    let file = dir.path().join("legacy-v7.kadrs");
    // Real v7 projects resolve relative video assets from their own parent.
    v7["timeline"]["base"]["clips"][0]["media"]["path"] = json!("card-0-false.mkv");
    fs::write(&file, serde_json::to_vec_pretty(&v7).unwrap()).unwrap();
    let migrated = Timeline::load(&file).expect("v7 Wipe Left project must migrate");
    assert_eq!(legacy, migrated);
    let saved_legacy = dir.path().join("legacy-resaved-v8.kadrs");
    migrated.save(&saved_legacy).unwrap();
    let migrated = Timeline::load(&saved_legacy).unwrap();
    let legacy_mp4 = dir.path().join("legacy-v7.mp4");
    let a = export(&tools, &legacy, &dir.path().join("old-wipe-original.mp4"));
    let b = export(&tools, &migrated, &legacy_mp4);
    assert_eq!(
        a, b,
        "legacy Wipe Left pixels changed after migration and resave"
    );
    assert!(
        mae(frame(&b, 24), frame(&strong, 24)) > 6.0,
        "legacy planar wipe unexpectedly renders as a perspective transition"
    );
    let samples = audio(&tools, &strong_mp4);
    for path in [&weak_mp4, &eased_mp4, &legacy_mp4] {
        let comparison = audio(&tools, path);
        assert_eq!(samples.len(), comparison.len());
        let rms = (samples
            .iter()
            .zip(comparison)
            .map(|(&a, b)| f64::from(a - b).powi(2))
            .sum::<f64>()
            / samples.len() as f64)
            .sqrt();
        assert!(
            rms < 0.0003,
            "visual options changed PCM for {} (RMS {rms})",
            path.display()
        );
    }
    let signal = |from, to| [440, 700, 1160].map(|hz| band(&samples, from, to, hz));
    let gap = signal(20, 80);
    let only_a = signal(180, 340);
    let a_bed = signal(500, 700);
    let mixed = signal(1100, 1300);
    let b_bed = signal(1690, 1890);
    let only_b = signal(2120, 2190);
    eprintln!("FFT magnitudes A/B/bed: gap {gap:?}, A {only_a:?}, A+bed {a_bed:?}, overlap {mixed:?}, B+bed {b_bed:?}, B {only_b:?}");
    assert!(gap.iter().all(|x| *x < 0.002));
    assert!(only_a[0] > 0.03 && only_a[1] < 0.003 && only_a[2] < 0.003);
    assert!(only_b[1] > 0.03 && only_b[0] < 0.003 && only_b[2] < 0.003);
    assert!(a_bed[0] > 0.03 && a_bed[1] < 0.003 && a_bed[2] > 0.02);
    assert!(b_bed[1] > 0.03 && b_bed[0] < 0.003 && b_bed[2] > 0.02);
    assert!(
        (0.3..0.7).contains(&(mixed[0] / a_bed[0])) && (0.3..0.7).contains(&(mixed[1] / b_bed[1]))
    );
    assert!(
        (0.8..1.2).contains(&(mixed[2] / a_bed[2])) && (0.8..1.2).contains(&(b_bed[2] / a_bed[2])),
        "absolute-time bed must not be faded by the primary video seam"
    );
}
