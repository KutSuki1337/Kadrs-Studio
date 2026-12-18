//! Independent, physically decoded evidence for speed-curve video cadence and audio sync.
//! The source has a one-pixel-per-source-frame marker and isolated known-frequency events.

use kadrs::{
    compose::render,
    media::MediaTools,
    speed_curve::{CurveEase, SpeedCurve, SpeedKey},
    timeline::{AudioClip, Timeline},
};
use serde_json::{json, Value};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use tempfile::TempDir;

const W: usize = 320;
const H: usize = 180;
const SOURCE_FPS: f64 = 60.0;
const FPS: f64 = 30.0;
const RATE: usize = 48_000;
const SOURCE_IN: u64 = 250;
const SOURCE_LEN: u64 = 4250;
const LEAD: f64 = 200.0;
const EVENTS: [(u64, f64); 4] = [(850, 440.0), (1650, 660.0), (2650, 830.0), (3450, 1040.0)];

fn run(cmd: &mut Command) -> Output {
    let output = cmd
        .output()
        .unwrap_or_else(|err| panic!("start {cmd:?}: {err}"));
    assert!(
        output.status.success(),
        "{cmd:?} returned {}:\n{}",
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
        "-filter_threads",
        "1",
    ]);
    cmd
}

fn media_fixture(tools: &MediaTools, path: &Path) {
    // At source frame N the left edge of the white marker is exactly x=16+N.
    // 60 input fps vs 30 export fps separates source sampling from output PTS.
    let marker = concat!(
        "nullsrc=s=320x180:r=60:d=5,",
        "geq=lum='if(between(Y,62,113)*between(X,16+N,22+N),235,16)':cb=128:cr=128",
    );
    // Source onsets are exactly on a source-frame boundary; tones are chosen
    // far enough apart for separate spectral windows after tempo adjustment.
    let sound = concat!(
        "aevalsrc='0.14*(",
        "between(t,0.85,1.12)*sin(2*PI*440*t)+",
        "between(t,1.65,1.91)*sin(2*PI*660*t)+",
        "between(t,2.65,2.95)*sin(2*PI*830*t)+",
        "between(t,3.45,3.72)*sin(2*PI*1040*t))':s=48000:d=5",
    );
    run(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            marker,
            "-f",
            "lavfi",
            "-i",
            sound,
            "-c:v",
            "ffv1",
            "-threads:v",
            "1",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(path));
}

fn tone(tools: &MediaTools, path: &Path) {
    run(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=1370:sample_rate=48000:duration=0.45",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(path));
}

fn probe(tools: &MediaTools, path: &Path) -> Value {
    let sibling = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", env::consts::EXE_SUFFIX));
    let executable = if sibling.is_file() {
        sibling
    } else {
        PathBuf::from("ffprobe")
    };
    serde_json::from_slice(
        &run(Command::new(executable)
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_name,avg_frame_rate,width,height,nb_frames:format=duration",
                "-of",
                "json",
            ])
            .arg(path))
        .stdout,
    )
    .unwrap()
}

fn decoded_markers(tools: &MediaTools, path: &Path) -> Vec<Option<usize>> {
    let bytes = run(ffmpeg(tools).args(["-threads", "1", "-i"]).arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-threads:v",
        "1",
        "-c:v",
        "rawvideo",
        "-pix_fmt",
        "gray",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
    .stdout;
    assert_eq!(bytes.len() % (W * H), 0);
    bytes
        .chunks_exact(W * H)
        .map(|frame| {
            let line = &frame[90 * W..91 * W];
            let left = line.iter().position(|&y| y > 172)?;
            let right = line.iter().rposition(|&y| y > 172)?;
            assert!(
                (5..=9).contains(&(right - left + 1)),
                "malformed marker at {left}..{right}"
            );
            assert!(left >= 16, "marker left of origin: {left}");
            Some(left - 16)
        })
        .collect()
}

fn audio(tools: &MediaTools, path: &Path) -> Vec<f32> {
    let pcm = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map", "0:a:0", "-vn", "-f", "f32le", "-ac", "1", "-ar", "48000", "pipe:1",
    ]))
    .stdout;
    assert_eq!(pcm.len() % 4, 0);
    pcm.chunks_exact(4)
        .map(|p| f32::from_le_bytes(p.try_into().unwrap()))
        .collect()
}

fn band(samples: &[f32], from: f64, to: f64, hz: f64) -> f64 {
    let from = (from * RATE as f64 / 1000.0).round() as usize;
    let to = ((to * RATE as f64 / 1000.0).round() as usize).min(samples.len());
    let samples = &samples[from..to];
    let radians = std::f64::consts::TAU * hz / RATE as f64;
    let periods = std::f64::consts::TAU / samples.len() as f64;
    let (a, b, weight) =
        samples
            .iter()
            .enumerate()
            .fold((0., 0., 0.), |(a, b, weight), (i, &v)| {
                let w = 0.5 - 0.5 * (periods * i as f64).cos();
                let (s, c) = (i as f64 * radians).sin_cos();
                (
                    a + f64::from(v) * w * s,
                    b + f64::from(v) * w * c,
                    weight + w,
                )
            });
    a.hypot(b) / weight
}

fn measured_onset(samples: &[f32], expected: f64, hz: f64) -> f64 {
    let start = (expected - 145.0).max(15.0);
    let series: Vec<_> = (0..145)
        .map(|n| {
            let t = start + f64::from(n) * 2.0;
            (t, band(samples, t - 12.0, t + 12.0, hz))
        })
        .collect();
    let peak = series.iter().map(|(_, x)| *x).fold(0.0_f64, f64::max);
    assert!(
        peak > 0.025,
        "tone {hz}Hz not found around {expected}ms (peak {peak:.4})"
    );
    let threshold = (0.50 * peak).max(0.012);
    series
        .windows(3)
        .find(|points| points.iter().all(|(_, v)| *v >= threshold))
        .unwrap_or_else(|| panic!("no persistent onset near {expected}ms for {hz}Hz"))[0]
        .0
}

fn reference_speed(source: f64) -> f64 {
    // Independent midpoint quadrature of the user-facing source-domain curve.
    // Deliberately not based on production plan internals or its generated PTS expression.
    if source < 1500.0 {
        let u = source / 1500.0;
        0.65 + (1.65 - 0.65) * u * u * (3.0 - 2.0 * u)
    } else if source < 2650.0 {
        1.65 + (0.72 - 1.65) * (source - 1500.0) / 1150.0
    } else {
        0.72 + (1.35 - 0.72) * (source - 2650.0) / 1600.0
    }
}

fn reference_clock() -> Vec<f64> {
    let mut clock = vec![0.0];
    for ms in 0..SOURCE_LEN {
        let elapsed = clock[clock.len() - 1] + 1.0 / reference_speed(ms as f64 + 0.5);
        clock.push(elapsed);
    }
    clock
}

fn reference_source_at(clock: &[f64], output_ms: f64) -> f64 {
    let n = clock.partition_point(|&ms| ms <= output_ms);
    if n == 0 {
        return 0.0;
    }
    if n == clock.len() {
        return SOURCE_LEN as f64;
    }
    (n - 1) as f64 + (output_ms - clock[n - 1]) / (clock[n] - clock[n - 1])
}

#[test]
fn continuous_curve_export_tracks_analytic_video_clock_and_preserves_audible_events() {
    let tools =
        MediaTools::discover().expect("install FFmpeg and ffprobe for render integration tests");
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("маркер и четыре звуковых события.mkv");
    let bed = dir.path().join("independent 1370Hz.wav");
    media_fixture(&tools, &src);
    tone(&tools, &bed);
    let mut base = Timeline::default();
    base.base.width = W as u32;
    base.base.height = H as u32;
    base.base.fps = FPS as u32;
    let id = base.append_video(tools.probe(&src).unwrap()).unwrap();
    base.base
        .trim(0, SOURCE_IN, SOURCE_IN + SOURCE_LEN)
        .unwrap();
    let v5 = dir.path().join("legacy v5.kadrs");
    fs::write(
        &v5,
        serde_json::to_vec_pretty(&json!({
            "version": 5,
            "timeline": { "base": base.base, "v1_gaps": { (id.to_string()): LEAD as u64 } }
        }))
        .unwrap(),
    )
    .unwrap();
    let mut t = Timeline::load(&v5).expect("v5 timeline migrates without a curve");
    assert!(t.speed_curve(id).is_none());
    assert_eq!(t.gap_before(id), LEAD as u64);
    assert_eq!(t.duration_ms(), SOURCE_LEN + LEAD as u64);

    let curve = SpeedCurve {
        keys: vec![
            SpeedKey {
                source_ms: 0,
                speed: 0.65,
                ease: CurveEase::Smooth,
            },
            SpeedKey {
                source_ms: 1500,
                speed: 1.65,
                ease: CurveEase::Linear,
            },
            SpeedKey {
                source_ms: 2650,
                speed: 0.72,
                ease: CurveEase::Linear,
            },
            SpeedKey {
                source_ms: 4250,
                speed: 1.35,
                ease: CurveEase::Linear,
            },
        ],
    };
    let mathematical = reference_clock();
    let shared = curve.plan(SOURCE_LEN).unwrap();
    let expected_ms = shared.duration_ms();
    assert!((expected_ms as f64 - mathematical[4250]).abs() < 1.5);
    for source in [
        0, 213, 600, 830, 1400, 1500, 1870, 2400, 2650, 3200, 4040, 4250,
    ] {
        let expected = mathematical[source];
        assert!(
            (shared.output_at(source as f64) - expected).abs() < 1.5,
            "shared plan's output clock differs at {source}ms"
        );
        assert!(
            (shared.source_at(expected) - source as f64).abs() < 2.0,
            "shared plan's inverse differs at {source}ms"
        );
    }
    t.set_speed_curve(id, Some(curve)).unwrap();
    let cue = t.fresh_id().unwrap();
    let (path, source_duration_ms) = tools.probe_audio(&bed).unwrap();
    assert_eq!(source_duration_ms, 450);
    t.audio.push(AudioClip {
        id: cue,
        path,
        source_duration_ms,
        in_ms: 0,
        out_ms: 450,
        start_ms: 650,
        gain: 1.0,
        track: 0,
    });
    assert_eq!(t.duration_ms(), expected_ms + LEAD as u64);
    let project = dir.path().join("smooth then linear v6.kadrs");
    t.save(&project).unwrap();
    let doc: Value = serde_json::from_slice(&fs::read(&project).unwrap()).unwrap();
    assert_eq!(doc["version"], 10);
    let t = Timeline::load(&project).unwrap();
    assert_eq!(t.speed_curve(id).unwrap().keys.len(), 4);
    let out = dir.path().join("source-marker evidence.mp4");
    let mut progress = Vec::new();
    render(&tools, &t, &out, |p| progress.push(p)).unwrap();
    assert!(progress.windows(2).all(|pair| pair[0] <= pair[1]));
    assert_eq!(progress.last().copied(), Some(1.0));

    let mux = probe(&tools, &out);
    let expected_frames = ((expected_ms as f64 + LEAD) * FPS / 1000.0).round() as usize;
    assert_eq!(mux["streams"][0]["codec_name"], "h264");
    assert_eq!(mux["streams"][1]["codec_name"], "aac");
    assert_eq!(mux["streams"][0]["avg_frame_rate"], "30/1");
    assert_eq!(
        mux["streams"][0]["nb_frames"]
            .as_str()
            .unwrap()
            .parse::<usize>()
            .unwrap(),
        expected_frames
    );
    let duration: f64 = mux["format"]["duration"].as_str().unwrap().parse().unwrap();
    assert!((duration * 1000.0 - expected_frames as f64 * 1000.0 / FPS).abs() <= 7.0);

    let markers = decoded_markers(&tools, &out);
    let leading = (LEAD * FPS / 1000.0).round() as usize;
    assert_eq!(markers.len(), expected_frames);
    assert!(
        markers[..leading].iter().all(Option::is_none),
        "leading black contained a marker"
    );
    let frames: Vec<_> = markers[leading..]
        .iter()
        .map(|p| p.expect("missing source marker inside the retimed clip"))
        .collect();
    assert_eq!(
        frames[0], 15,
        "first frame should align to source trim at 250ms"
    );
    assert!(
        frames.last().copied().unwrap() >= 264 && frames.last().copied().unwrap() < 270,
        "last decoded source frame must approach exclusive out point: {:?}",
        frames.last()
    );
    assert!(
        frames.windows(2).all(|w| w[0] <= w[1] && w[1] - w[0] <= 5),
        "mapping must move smoothly and monotonically at the output cadence"
    );
    let repeated = frames.windows(2).filter(|w| w[0] == w[1]).count();
    assert!(
        repeated < frames.len() / 20 + 1,
        "too many held frames for this source/target fps: {repeated}"
    );
    let mut worst_video = 0.0_f64;
    let mut video_error_sum = 0.0_f64;
    for (n, &source_frame) in frames.iter().enumerate() {
        let output_ms = n as f64 * 1000.0 / FPS;
        let reference_ms = SOURCE_IN as f64 + reference_source_at(&mathematical, output_ms);
        let sampled_ms = source_frame as f64 * 1000.0 / SOURCE_FPS;
        let error = (reference_ms - sampled_ms).abs();
        worst_video = worst_video.max(error);
        video_error_sum += error;
    }
    assert!(
        worst_video <= 48.0 && video_error_sum / frames.len() as f64 <= 22.0,
        "frame cadence is not following continuous curve: max {worst_video:.1}ms, average {:.1}ms",
        video_error_sum / frames.len() as f64
    );
    let average_step = |from: usize, to: usize| {
        let first = ((mathematical[from] * FPS / 1000.0).ceil() as usize).min(frames.len() - 2);
        let last = ((mathematical[to] * FPS / 1000.0).floor() as usize).min(frames.len() - 1);
        assert!(last > first);
        (frames[last] - frames[first]) as f64 / (last - first) as f64
    };
    let slow = average_step(100, 430);
    let fast = average_step(1180, 1500);
    assert!(
        slow < 1.9 && fast > 2.7 && fast - slow > 0.95,
        "interior slope failed to increase continuously: slow {slow:.2}, fast {fast:.2}"
    );

    let pcm = audio(&tools, &out);
    let expected_audio_samples = expected_frames * RATE / FPS as usize;
    assert!(pcm.len().abs_diff(expected_audio_samples) <= 1024);
    let mut max_av = 0.0_f64;
    let mut max_audio_error = 0.0_f64;
    for (source_ms, hz) in EVENTS {
        let expected = LEAD + mathematical[(source_ms - SOURCE_IN) as usize];
        let source_frame = (source_ms as f64 * SOURCE_FPS / 1000.0).round() as usize;
        let crossed_at = frames
            .iter()
            .position(|&frame| frame >= source_frame)
            .unwrap()
            + leading;
        let video_onset = crossed_at as f64 * 1000.0 / FPS;
        let audio_onset = measured_onset(&pcm, expected, hz);
        max_av = max_av.max((audio_onset - video_onset).abs());
        max_audio_error = max_audio_error.max((audio_onset - expected).abs());
        let target = band(&pcm, audio_onset + 40.0, audio_onset + 95.0, hz);
        let neighbors = band(&pcm, audio_onset + 40.0, audio_onset + 95.0, hz - 100.0).max(band(
            &pcm,
            audio_onset + 40.0,
            audio_onset + 95.0,
            hz + 100.0,
        ));
        assert!(target > 0.016 && target > 3.0 * neighbors.max(0.001),
            "tempo shifted or erased original {hz}Hz tone (target {target:.4}, nearby {neighbors:.4})");
        eprintln!("source event {source_ms} ms / {hz} Hz: plan {expected:.1} ms, video {video_onset:.1} ms, audio {audio_onset:.1} ms, audio-video {:+.1} ms",audio_onset-video_onset);
    }
    eprintln!(
        "continuous PTS test: max frame-map error {worst_video:.1} ms, mean {:.1} ms, slope {slow:.2}→{fast:.2} source frames per output frame; max A/V onset shift {max_av:.1} ms, max audio-vs-plan {max_audio_error:.1} ms",
        video_error_sum / frames.len() as f64
    );
    assert!(
        max_av <= 70.0 && max_audio_error <= 58.0,
        "tempo audio drifted from curve: A/V {max_av:.1} ms, audio/plan {max_audio_error:.1} ms"
    );

    let independent_onset = measured_onset(&pcm, 650.0, 1370.0);
    assert!((independent_onset - 650.0).abs() < 21.0,
        "independent lane should stay at absolute timeline position: measured {independent_onset:.1} ms");
    assert!(band(&pcm, 700.0, 1060.0, 1370.0) > 0.02);
    assert!(
        band(&pcm, 530.0, 605.0, 1370.0) < 0.002,
        "independent tone starts early"
    );
    assert!(
        band(&pcm, 1160.0, 1280.0, 1370.0) < 0.002,
        "independent tone ends late"
    );
}
