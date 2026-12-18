use kadrs::compose::render_with_settings;
use kadrs::export_settings::{ExportSettings, VideoRate};
use kadrs::foundation::clock::{FrameIndex, FrameRate};
use kadrs::media::MediaTools;
use kadrs::precision_edit::{plan, Operation};
use kadrs::precision_probe::verify_media;
use kadrs::timeline::Timeline;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;

const RATE: u64 = 48_000;
const BARCODE_STRIDE: u64 = 1_024;
const SOURCE_SIZE: &str = "192x108";
const MAX_AAC_CUT_ERROR: i64 = 96; // two ms, not an entire frame or AAC block
type Stereo = [f32; 2];
type SourceRange = [u64; 2];

fn run(command: &mut Command) -> Vec<u8> {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

/// Three genuinely different originals. Picture gives the source role
/// and exact native frame ordinal. Independent stereo chirps vary with
/// source time and by role; a wrong donor/seek can't match by amplitude.
fn make_source(tools: &MediaTools, fps: u32, role: usize, path: &Path) {
    let base = BARCODE_STRIDE * role as u64;
    let picture = format!(
        "nullsrc=s={SOURCE_SIZE}:r={fps}:d=4,geq=lum='42+175*mod(floor((N+{base})/pow(2,floor(X/16))),2)':cb=109:cr=153"
    );
    let a = 211 + role * 181;
    let b = 839 + role * 203;
    let c = 397 + role * 133;
    let d = 1_079 + role * 107;
    let e = 32 + role * 13;
    let f = 41 + role * 9;
    let sound = format!(
        "aevalsrc=0.17*sin(2*PI*({a}*t+{e}*t*t))+0.075*cos(2*PI*{b}*t)|0.145*sin(2*PI*({c}*t+{f}*t*t))+0.085*sin(2*PI*{d}*t):s=48000:d=4"
    );
    run(Command::new(tools.ffmpeg())
        .args([
            "-nostdin",
            "-v",
            "error",
            "-filter_threads",
            "1",
            "-f",
            "lavfi",
            "-i",
            &picture,
            "-f",
            "lavfi",
            "-i",
            &sound,
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "libx264",
            "-qp",
            "0",
            "-preset",
            "ultrafast",
            "-threads:v",
            "1",
            "-video_track_timescale",
            "120000",
            "-c:a",
            "aac",
            "-b:a",
            "320k",
        ])
        .arg(path));
}

fn probe(tools: &MediaTools, path: &Path, args: &[&str]) -> Value {
    let ffprobe = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    serde_json::from_slice(&run(Command::new(ffprobe)
        .args(["-v", "error"])
        .args(args)
        .arg(path)))
    .unwrap()
}

fn video_ids(tools: &MediaTools, path: &Path) -> Vec<u64> {
    let pixels = run(Command::new(tools.ffmpeg())
        .args([
            "-nostdin",
            "-v",
            "error",
            "-filter_threads",
            "1",
            "-threads",
            "1",
            "-i",
        ])
        .arg(path)
        .args([
            "-map",
            "0:v:0",
            "-an",
            "-vf",
            "scale=96:2:flags=area,format=gray",
            "-fps_mode",
            "passthrough",
            "-pix_fmt",
            "gray",
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ]));
    assert_eq!(pixels.len() % 192, 0);
    pixels
        .chunks_exact(192)
        .map(|p| (0..12).fold(0, |id, bit| id | (u64::from(p[4 + bit * 8] >= 124) << bit)))
        .collect()
}

fn audio(tools: &MediaTools, path: &Path) -> Vec<Stereo> {
    let pcm = run(Command::new(tools.ffmpeg())
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args([
            "-map",
            "0:a:0",
            "-c:a",
            "pcm_f32le",
            "-f",
            "f32le",
            "pipe:1",
        ]));
    assert_eq!(pcm.len() % 8, 0);
    pcm.chunks_exact(8)
        .map(|p| {
            [
                f32::from_le_bytes(p[..4].try_into().unwrap()),
                f32::from_le_bytes(p[4..].try_into().unwrap()),
            ]
        })
        .collect()
}

struct Fixture {
    _home: tempfile::TempDir,
    cut: Timeline,
    media: [PathBuf; 3],
    sources: [Vec<Stereo>; 3],
    ranges: [SourceRange; 3],
}

fn fixture(tools: &MediaTools, fps: u32, step_ms: u64) -> Fixture {
    let home = tempfile::tempdir().unwrap();
    let mut cut = Timeline::default();
    cut.base.width = 192;
    cut.base.height = 108;
    cut.base.fps = fps;
    let media = ["donor A.mp4", "selected B.mp4", "donor C.mp4"].map(|p| home.path().join(p));
    // Every authored endpoint is exactly representable in integer ms
    // and coincides with a native frame. Source in-points exceed the
    // two-second seek preroll, instead of testing only a file's start.
    let on_grid = |ms| ms / step_ms * step_ms;
    let ranges = [2_180, 2_625, 2_305].map(|start| {
        let start = on_grid(start);
        [start, start + on_grid(700)]
    });
    let rate = FrameRate::new(fps, 1).unwrap();
    let cancel = AtomicBool::new(false);
    for role in 0..3 {
        make_source(tools, fps, role, &media[role]);
        let source = tools.probe(&media[role]).unwrap();
        assert!(source.has_audio);
        verify_media(tools, &source, rate, &cancel).unwrap();
        cut.append_video(source).unwrap();
        let [start, end] = ranges[role];
        cut.trim_video(role, start, end).unwrap();
    }
    let sources = media.each_ref().map(|p| audio(tools, p));
    for raw in &sources {
        assert!(raw.len() >= (RATE * 4) as usize);
    }
    Fixture {
        _home: home,
        cut,
        media,
        sources,
        ranges,
    }
}

fn ms_to_frame(ms: u64, fps: u32) -> u64 {
    let product = ms * u64::from(fps);
    assert_eq!(
        product % 1_000,
        0,
        "fixture chose a non-frame-aligned millisecond"
    );
    product / 1_000
}

fn correlation(actual: &[Stereo], expected: &[Stereo]) -> f64 {
    assert_eq!(actual.len(), expected.len());
    let (a2, b2, ab) = actual
        .iter()
        .zip(expected)
        .fold((0., 0., 0.), |(a2, b2, ab), (a, b)| {
            let (al, ar, bl, br) = (a[0] as f64, a[1] as f64, b[0] as f64, b[1] as f64);
            (
                a2 + al * al + ar * ar,
                b2 + bl * bl + br * br,
                ab + al * bl + ar * br,
            )
        });
    assert!(a2 > 1., "decoded audio unexpectedly silent");
    ab / (a2 * b2).sqrt()
}

fn mismatch(actual: Stereo, expected: Stereo) -> f64 {
    actual
        .into_iter()
        .zip(expected)
        .map(|(a, b)| (f64::from(a) - f64::from(b)).powi(2))
        .sum()
}

/// Find the best A→B switch near the expected sample independently
/// of the muxer's audio-duration metadata. AAC is lossy at sharp seams;
/// this window is ±256 samples, with a much tighter accepted residual.
fn cut_error(
    actual: &[Stereo],
    sample: usize,
    left: &[Stereo],
    left_out: usize,
    right: &[Stereo],
    right_in: usize,
) -> i64 {
    const RADIUS: usize = 256;
    let mut left_prefix = vec![0.0];
    let mut right_prefix = vec![0.0];
    for i in 0..2 * RADIUS {
        let displacement = sample - RADIUS + i;
        let a = actual[displacement];
        left_prefix.push(left_prefix[i] + mismatch(a, left[left_out - RADIUS + i]));
        right_prefix.push(right_prefix[i] + mismatch(a, right[right_in - RADIUS + i]));
    }
    let at = (0..=2 * RADIUS)
        .min_by(|&x, &y| {
            // Both candidate costs share the total right-window error.
            (left_prefix[x] - right_prefix[x]).total_cmp(&(left_prefix[y] - right_prefix[y]))
        })
        .unwrap();
    at as i64 - RADIUS as i64
}

fn assert_export(
    tools: &MediaTools,
    fixture: &Fixture,
    cut: &Timeline,
    ranges: [SourceRange; 3],
    label: &str,
) {
    let fps = cut.base.fps;
    let frames = ranges.map(|[s, e]| ms_to_frame(e - s, fps));
    let out = fixture._home.path().join(format!("{label}.mp4"));
    let mut settings = ExportSettings::from_timeline(cut);
    settings.video_rate = VideoRate::Crf(0);
    render_with_settings(tools, cut, &out, &settings, |_| {}).unwrap();
    let expected_ids = ranges
        .into_iter()
        .enumerate()
        .flat_map(|(role, [s, e])| {
            (ms_to_frame(s, fps)..ms_to_frame(e, fps))
                .map(move |n| n + role as u64 * BARCODE_STRIDE)
        })
        .collect::<Vec<_>>();
    let actual_ids = video_ids(tools, &out);
    assert_eq!(
        actual_ids.len(),
        expected_ids.len(),
        "{fps} {label}: program frame count"
    );
    for (i, (a, e)) in actual_ids.iter().zip(&expected_ids).enumerate() {
        assert_eq!(a, e, "{fps} {label}: rendered program frame {i}");
    }
    let video = probe(
        tools,
        &out,
        &[
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=time_base:frame=best_effort_timestamp",
            "-of",
            "json",
        ],
    );
    assert_eq!(video["streams"][0]["time_base"], format!("1/{fps}"));
    let pts = video["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["best_effort_timestamp"].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        pts,
        (0..frames.into_iter().sum::<u64>()).collect::<Vec<_>>(),
        "{fps} {label}: CFR PTS"
    );

    let count = FrameRate::new(fps, 1)
        .unwrap()
        .first_audio_sample(FrameIndex::new(frames.into_iter().sum()), RATE as u32)
        .unwrap();
    let track = probe(
        tools,
        &out,
        &[
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=codec_name,time_base,duration_ts,sample_rate,channels",
            "-of",
            "json",
        ],
    );
    let a = &track["streams"][0];
    assert_eq!(a["codec_name"], "aac");
    assert_eq!(a["channels"], 2);
    assert_eq!(a["sample_rate"], "48000");
    assert_eq!(a["time_base"], "1/48000");
    assert_eq!(
        a["duration_ts"].as_u64(),
        Some(count),
        "{fps} {label}: exact PCM presentation length"
    );
    let actual = audio(tools, &out);
    assert!((count as usize..count as usize + 1024).contains(&actual.len()));

    let mut position = 0_usize;
    let mut worst: f64 = 1.0;
    let mut seams = vec![];
    for (role, [start, end]) in ranges.into_iter().enumerate() {
        let source_in = (start * 48) as usize;
        let length = ((end - start) * 48) as usize;
        let tail = length - 2048;
        assert!(tail > 2048);
        let reference = &fixture.sources[role];
        let interior = &actual[position + 2048..position + tail];
        let (lag, best) = (-8_i64..=8)
            .map(|lag| {
                let at = (source_in as i64 + 2048 + lag) as usize;
                (
                    lag,
                    correlation(interior, &reference[at..at + interior.len()]),
                )
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap();
        let unshifted = correlation(interior, &reference[source_in + 2048..source_in + tail]);
        assert!(unshifted > 0.975 && lag.abs() <= 4,
            "{fps} {label} role {role}: incorrect donor or sample phase: {unshifted:.5}, lag {lag}, best {best:.5}");
        worst = worst.min(unshifted);
        if role > 0 {
            let previous_out = (ranges[role - 1][1] * 48) as usize;
            let error = cut_error(
                &actual,
                position,
                &fixture.sources[role - 1],
                previous_out,
                reference,
                source_in,
            );
            assert!(
                error.abs() <= MAX_AAC_CUT_ERROR,
                "{fps} {label} role {role}: measured AAC seam offset {error} samples"
            );
            seams.push(error);
        }
        position += length;
    }
    assert_eq!(position, count as usize);
    eprintln!("{fps} {label}: {} exact source IDs / CFR PTS, {count} authored PCM samples, min interior corr {worst:.5}, decoded seam residuals {seams:?} samples", expected_ids.len());
}

fn check_rate(fps: u32) {
    let tools =
        MediaTools::discover().expect("FFmpeg/FFprobe are required for precision A/V tests");
    let delta = if matches!(fps, 25 | 50) { 1 } else { 3 };
    let step = (delta as u64) * 1_000 / u64::from(fps);
    let fixture = fixture(&tools, fps, step);
    let baseline = fixture.cut.clone();
    let ids = fixture
        .cut
        .base
        .clips
        .iter()
        .map(|clip| clip.id)
        .collect::<Vec<_>>();
    assert_export(&tools, &fixture, &fixture.cut, fixture.ranges, "baseline");
    for (operation, label) in [
        (Operation::RippleHead, "ripple head"),
        (Operation::RippleTail, "ripple tail"),
        (Operation::Slip, "slip"),
        (Operation::Slide, "slide"),
    ] {
        let mut expected = fixture.ranges;
        match operation {
            Operation::RippleHead => expected[1][0] += step,
            Operation::RippleTail => expected[1][1] += step,
            Operation::Slip => {
                expected[1][0] += step;
                expected[1][1] += step;
            }
            Operation::Slide => {
                expected[0][1] += step;
                expected[2][0] += step;
            }
            Operation::Roll => unreachable!("legacy operation table excludes native Roll"),
        }
        let result = plan(&fixture.cut, ids[1], operation, delta, false)
            .unwrap()
            .unwrap();
        assert_eq!(
            fixture.cut, baseline,
            "planning must not mutate authored input"
        );
        assert!(result.proof_ids.contains(&ids[1]));
        if operation == Operation::Slide {
            assert!(result.proof_ids.contains(&ids[0]) && result.proof_ids.contains(&ids[2]));
        }
        let observed = result
            .timeline
            .base
            .clips
            .iter()
            .map(|c| [c.in_ms, c.out_ms])
            .collect::<Vec<_>>();
        assert_eq!(observed, expected);
        for (i, c) in result.timeline.base.clips.iter().enumerate() {
            assert_eq!(c.media.path, fixture.media[i]);
            assert_eq!(c.volume, 1.0);
        }
        assert_export(&tools, &fixture, &result.timeline, expected, label);
    }
}

#[test]
fn exact_native_24_fps() {
    check_rate(24);
}

#[test]
fn exact_native_25_fps_one_frame() {
    check_rate(25);
}

#[test]
fn exact_native_50_fps_one_frame() {
    check_rate(50);
}

#[test]
fn exact_native_60_fps() {
    check_rate(60);
}

#[test]
fn exact_native_120_fps() {
    check_rate(120);
}
