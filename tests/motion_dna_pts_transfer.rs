//! Independent consumer-clock oracle. Observed VFR timestamps are supplied
//! as authored input here; exact picture selection is a separate decoder test.
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    media::MediaTools,
    motion_dna::{
        MotionBinding, MotionProfile, MotionQuality, MotionSample, MotionSimilarity,
        MotionSourceClock, SimilaritySample,
    },
    motion_dna_transfer,
    motion_impact::motion_acceleration_peaks,
    timeline::{Overlay, Timeline},
};
use std::{path::Path, process::Command};

const WIDTH: usize = 320;
const HEIGHT: usize = 160;
const AREA: usize = WIDTH * HEIGHT;
const FRAME: usize = AREA * 3 / 2;
const START_MS: u64 = 375;
const DURATION_MS: u64 = 1250;
const ANCHOR_X: f64 = 100.0;

const TICKS: [u64; 17] = [
    0, 6807, 14809, 22533, 30194, 36963, 44843, 52428, 59862, 67472, 74636, 82628, 90083, 97869,
    105411, 112536, 120391,
];
const MARKED_X: [f32; 17] = [
    0.0, 0.04, -0.08, 0.13, -0.11, 0.07, 0.025, -0.065, 0.17, -0.12, 0.10, -0.16, 0.14, -0.096,
    0.15, -0.075, 0.11,
];

fn rounded(tick: u64) -> u64 {
    // The rational fixture is timebase 3/270000 = 1/90000 second.
    (tick + 45) / 90
}

fn binding(ticks: &[u64], x: &[f32]) -> MotionBinding {
    assert_eq!(ticks.len(), x.len());
    let points = ticks
        .iter()
        .zip(x)
        .enumerate()
        .map(|(i, (&tick, &x))| MotionSample {
            at_ms: rounded(tick) as u32,
            x,
            y: 0.0,
            confidence: 1.0,
            quality: if i == 0 {
                MotionQuality::Anchor
            } else {
                MotionQuality::Measured
            },
        })
        .collect();
    MotionBinding {
        profile: MotionProfile {
            samples: points,
            similarity: Some(MotionSimilarity {
                samples: vec![
                    SimilaritySample {
                        log2_zoom: 0.0,
                        roll_deg: 0.0
                    };
                    ticks.len()
                ],
                translation_enabled: true,
                zoom_enabled: false,
                roll_enabled: false,
                source_clock: Some(MotionSourceClock {
                    time_base_num: 3,
                    time_base_den: 270_000,
                    first_pts: 754,
                    ticks: ticks.to_vec(),
                }),
            }),
        },
        strength: 1.0,
    }
}

fn ordinary_ms(observed: &MotionBinding) -> MotionBinding {
    let mut legacy = observed.clone();
    legacy.profile.similarity.as_mut().unwrap().source_clock = None;
    legacy
}

fn independently_interpolate(ticks: &[u64], x: &[f32], n: usize, last_frame: usize) -> f64 {
    // Locate the neighboring source timestamp strictly in integer products.
    // Unlike the built Rust/AVExpr, interpolation does not use a normalized
    // floating time nor a f64 search criterion for this oracle.
    let point = ticks[ticks.len() - 1] * n as u64;
    let denom = last_frame as u64;
    for k in 1..ticks.len() {
        if point <= ticks[k] * denom {
            let start = ticks[k - 1] * denom;
            let end = ticks[k] * denom;
            return (f64::from(x[k - 1]) * (end - point) as f64
                + f64::from(x[k]) * (point - start) as f64)
                / (end - start) as f64;
        }
    }
    f64::from(x[x.len() - 1])
}

fn programme_span(fps: u32) -> (usize, usize) {
    let n = |ms| ((ms * u64::from(fps) + 500) / 1000) as usize;
    (n(START_MS), n(START_MS + DURATION_MS))
}

fn run(cmd: &mut Command) -> Vec<u8> {
    let result = cmd
        .output()
        .unwrap_or_else(|e| panic!("start {cmd:?}: {e}"));
    assert!(
        result.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    result.stdout
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut cmd = Command::new(tools.ffmpeg());
    cmd.args(["-nostdin", "-v", "error", "-filter_threads", "1"]);
    cmd
}

fn fixture(tools: &MediaTools, base: &Path, layer: &Path) {
    run(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            "color=c=0x101820:s=320x160:r=120:d=2",
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=exprs='0.17*sin(2*PI*491*t)|0.16*sin(2*PI*787*t)':s=48000:d=2:c=stereo",
            "-c:v",
            "libx264",
            "-crf",
            "0",
            "-threads:v",
            "1",
            "-c:a",
            "aac",
            "-video_track_timescale",
            "120",
        ])
        .arg(base));
    run(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            "color=c=lime:s=32x16:r=120:d=1.5",
            "-c:v",
            "libx264",
            "-crf",
            "0",
            "-threads:v",
            "1",
            "-video_track_timescale",
            "120",
        ])
        .arg(layer));
}

fn render(tools: &MediaTools, cut: &Timeline, out: &Path, fps: u32) {
    let settings = ExportSettings {
        fps,
        video_rate: VideoRate::Crf(0),
        ..ExportSettings::from_timeline(cut)
    };
    render_with_settings(tools, cut, out, &settings, |_| {})
        .unwrap_or_else(|e| panic!("{out:?}: {e:#}"));
}

fn decode(tools: &MediaTools, path: &Path, video: bool) -> Vec<u8> {
    let mut command = ffmpeg(tools);
    command.arg("-i").arg(path);
    if video {
        command.args([
            "-map",
            "0:v:0",
            "-c:v",
            "rawvideo",
            "-pix_fmt",
            "yuv420p",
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

fn assert_clocks(tools: &MediaTools, path: &Path, fps: u32) {
    let probe = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let output = run(Command::new(probe)
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_frames",
            "-show_entries",
            "stream=codec_type,time_base,duration_ts:frame=media_type,best_effort_timestamp",
            "-of",
            "json",
        ])
        .arg(path));
    let data: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(data["streams"][0]["time_base"], format!("1/{fps}"));
    assert_eq!(data["streams"][0]["duration_ts"], 2 * fps);
    assert_eq!(data["streams"][1]["time_base"], "1/48000");
    assert_eq!(data["streams"][1]["duration_ts"], 96_000);
    let frames = data["frames"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|frame| frame["media_type"] == "video")
        .collect::<Vec<_>>();
    assert_eq!(frames.len(), (2 * fps) as usize);
    for (i, f) in frames.into_iter().enumerate() {
        assert_eq!(f["best_effort_timestamp"], i);
    }
}

#[test]
fn source_pts_not_display_ms_drive_real_layer_positions_at_24_60_120() {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe");
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("known-programme-and-audio.mp4");
    let layer = dir.path().join("known-layer.mp4");
    fixture(&tools, &base, &layer);
    let mut cut = Timeline::default();
    cut.base.width = WIDTH as u32;
    cut.base.height = HEIGHT as u32;
    // Transfer progress respects actual export span at the passed FPS,
    // regardless of unchanged original project FPS.
    cut.base.fps = 120;
    cut.append_video(tools.probe(&base).unwrap()).unwrap();
    let id = cut.fresh_id().unwrap();
    cut.overlays.push(Overlay {
        id,
        media: tools.probe(&layer).unwrap(),
        in_ms: 125,
        out_ms: 125 + DURATION_MS,
        start_ms: START_MS,
        x: ANCHOR_X as f32 / WIDTH as f32,
        y: 32.0 / HEIGHT as f32,
        width: 32.0 / WIDTH as f32,
        opacity: 1.0,
    });
    let observed = binding(&TICKS, &MARKED_X);
    let legacy = ordinary_ms(&observed);
    cut.set_motion_binding(id, Some(observed.clone())).unwrap();
    let mut ms_cut = cut.clone();
    ms_cut.set_motion_binding(id, Some(legacy.clone())).unwrap();
    let display = TICKS.map(rounded);
    for fps in [24, 60, 120] {
        let new = dir.path().join(format!("ticks-{fps}.mp4"));
        let old = dir.path().join(format!("rounded-display-{fps}.mp4"));
        render(&tools, &cut, &new, fps);
        render(&tools, &ms_cut, &old, fps);
        assert_clocks(&tools, &old, fps);
        assert_clocks(&tools, &new, fps);
        let pcm = decode(&tools, &new, false);
        assert!(pcm.len() >= 96_000 * 8);
        assert!(pcm.iter().any(|&sample| sample != 0));
        assert_eq!(pcm, decode(&tools, &old, false));
        let before = decode(&tools, &old, true);
        let after = decode(&tools, &new, true);
        assert_eq!(before.len(), (2 * fps) as usize * FRAME);
        assert_eq!(before.len(), after.len());
        let (start, end) = programme_span(fps);
        let last = end - start - 1;
        let mut visibly_different = 0;
        for (n, (a, b)) in before
            .chunks_exact(FRAME)
            .zip(after.chunks_exact(FRAME))
            .enumerate()
        {
            fn line(f: &[u8]) -> &[u8] {
                &f[40 * WIDTH..41 * WIDTH]
            }
            if !(start..end).contains(&n) {
                assert_eq!(a, b, "outside layer {fps}/{n}");
                assert!(line(a).iter().all(|&y| y < 100));
                continue;
            }
            let k = n - start;
            let exact = independently_interpolate(&TICKS, &MARKED_X, k, last);
            let approximate = independently_interpolate(&display, &MARKED_X, k, last);
            for (binding, target) in [(&observed, exact), (&legacy, approximate)] {
                let out = motion_dna_transfer::sample(binding, k as f64 / last as f64);
                assert!((out[0] - target).abs() < 1e-12);
                assert_eq!(out[1], 0.0);
            }
            let left = |x: f64| 2 * (((ANCHOR_X + WIDTH as f64 * x).round() as usize) / 2);
            for (frame, x) in [(a, left(approximate)), (b, left(exact))] {
                let lit = line(frame)
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &y)| (y >= 100).then_some(i))
                    .collect::<Vec<_>>();
                assert_eq!(
                    lit,
                    (x..x + 32).collect::<Vec<_>>(),
                    "{fps}/{n} expected x{x}"
                );
            }
            visibly_different += usize::from(left(exact) != left(approximate));
        }
        assert!(
            visibly_different >= 3,
            "VFR chart must distinguish the old clock"
        );
        eprintln!("{fps}fps: {visibly_different} visibly different exact-PTS positions, exact PTS and unchanged decoded stereo");
    }
}

fn step(ticks: &[u64], center: usize) -> Vec<f32> {
    // Dyadic fractions from true source ticks with a discontinuity in
    // velocity, not position. Seven-point broad acceleration agrees.
    ticks
        .iter()
        .map(|&t| {
            let after = t.saturating_sub(ticks[center]);
            (t + 4 * after) as f32 / 524_288.0
        })
        .collect()
}

fn independent_peak(fps: u32, tick: u64, tail: u64) -> u64 {
    let (start, end) = programme_span(fps);
    let value = ((start as u64 * tail + (end - start - 1) as u64 * tick) as u128) * 48_000;
    let den = u128::from(fps) * u128::from(tail);
    ((value + den / 2) / den) as u64
}

#[test]
fn exact_impact_peak_and_gap_audit_never_use_nearest_display_ms() {
    let observed = binding(&TICKS, &step(&TICKS, 8));
    let ms = ordinary_ms(&observed);
    for fps in [24, 60, 120] {
        let scan =
            |p| motion_acceleration_peaks(p, START_MS, DURATION_MS, fps, 1.0, 14_400).unwrap();
        let peak = scan(&observed);
        assert_eq!(peak.peaks.len(), 1);
        let authored = peak.peaks[0];
        assert_eq!(authored.source_at_ms, rounded(TICKS[8]) as u32);
        assert_eq!(authored.sample, independent_peak(fps, TICKS[8], TICKS[16]));
        let rounded_peak = scan(&ms);
        assert_eq!(rounded_peak.peaks.len(), 1);
        assert_eq!(
            rounded_peak.peaks[0].sample,
            independent_peak(fps, rounded(TICKS[8]), rounded(TICKS[16]))
        );
        assert_ne!(authored.sample, rounded_peak.peaks[0].sample);
        eprintln!(
            "{fps}fps Impact sample exact={}, historical-ms={}",
            authored.sample, rounded_peak.peaks[0].sample
        );
    }

    // 11,251 ticks = 125.011... ms, though the displayed endpoints
    // read 400 and 525 ms. It lies inside the only meaningful peak's
    // seven adjacent-frame support and must be refused by real PTS.
    let gap = [
        0, 7400, 14800, 22200, 29600, 36000, 47251, 54800, 62000, 69000, 76800,
    ];
    let observed = binding(&gap, &step(&gap, 5));
    assert_eq!(
        observed.profile.samples[6].at_ms - observed.profile.samples[5].at_ms,
        125
    );
    let scan = |p| motion_acceleration_peaks(p, START_MS, DURATION_MS, 120, 1.0, 14_400).unwrap();
    let real = scan(&observed);
    let legacy = scan(&ordinary_ms(&observed));
    assert!(real.peaks.is_empty());
    assert!(real.insufficient_windows > legacy.insufficient_windows);
    assert_eq!(legacy.peaks.len(), 1);
}
