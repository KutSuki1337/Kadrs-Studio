//! Numerical Twin Drift oracle through the actual common programme
//! compositor. Source evidence is supplied here, not tested as a fit.
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    foundation::graph::TransitionPreset,
    impact_preview::render_motion_transition_ab,
    media::MediaTools,
    motion_dna::MotionSourceClock,
    motion_transition::{MotionTransition, MotionTransitionSide, SourceStamp},
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const W: usize = 160;
const H: usize = 90;
const AREA: usize = W * H;
const FRAME: usize = AREA * 3 / 2;
const OVERLAP_MS: u64 = 750;
const TRIM_IN: u64 = 125;
const TRIM_OUT: u64 = 1125;
const VELOCITY_A: [f32; 2] = [0.22, -0.04];
const VELOCITY_B: [f32; 2] = [-0.14, 0.20];
const PHASE: [f32; 2] = [0.038, -0.031];
const STRENGTH: f32 = 0.82;

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut command = Command::new(tools.ffmpeg());
    command.args(["-v", "error", "-filter_threads", "1"]);
    command
}

fn run(command: &mut Command) -> Vec<u8> {
    let output = command
        .output()
        .unwrap_or_else(|e| panic!("start {command:?}: {e}"));
    assert!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn make_source(tools: &MediaTools, path: &Path, w: usize, fps: u32, right: bool) {
    let clock = fps.to_string();
    let size = format!("{w}x{H}");
    let tone = if right { 701 } else { 409 };
    let stereo = format!(
        "aevalsrc=exprs='0.13*sin(2*PI*{tone}*t)|0.19*sin(2*PI*{}*t)':s=48000:d=1.25:c=stereo",
        tone + 131
    );
    let mut command = ffmpeg(tools);
    let mut child = command
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            &size,
            "-framerate",
            &clock,
            "-i",
            "pipe:0",
            "-f",
            "lavfi",
            "-i",
            &stereo,
            "-c:v",
            "libx264",
            "-crf",
            "0",
            "-threads:v",
            "1",
            "-c:a",
            "aac",
            "-video_track_timescale",
            &clock,
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut writer = child.stdin.take().unwrap();
    let length = w * H;
    let mut yuv = vec![128_u8; length * 3 / 2];
    for n in 0..fps as usize * 5 / 4 {
        for (p, y) in yuv[..length].iter_mut().enumerate() {
            let (x, row) = (p % w, p / w);
            // Unequal spatial slopes/periods and picture IDs on both
            // sources prove transformed geometry, not a mere blend.
            *y = if right {
                84 + ((x + row * 3 + n * 11) % 101) as u8
            } else {
                29 + ((x * 2 + row + n * 7) % 140) as u8
            };
        }
        writer.write_all(&yuv).unwrap();
    }
    drop(writer);
    let signal = child.wait_with_output().unwrap();
    assert!(
        signal.status.success(),
        "{}",
        String::from_utf8_lossy(&signal.stderr)
    );
}

fn material(path: &Path, id: u64, right: bool) -> MotionTransitionSide {
    let v = if right { VELOCITY_B } else { VELOCITY_A };
    MotionTransitionSide {
        clip_id: id,
        in_ms: TRIM_IN,
        out_ms: TRIM_OUT,
        seek_ms: if right {
            TRIM_IN
        } else {
            TRIM_OUT - OVERLAP_MS
        },
        window_ms: OVERLAP_MS,
        fit_width: if right { 240 } else { 320 },
        fit_height: 180,
        vx: v[0],
        vy: v[1],
        confidence: 0.94,
        residual: 0.0003,
        observed: MotionSourceClock {
            first_pts: 573,
            time_base_num: 1,
            time_base_den: 90_000,
            ticks: (0..=8).map(|i| i * 7500).collect(),
        },
        stamp: SourceStamp::read(path).unwrap(),
    }
}

fn project(tools: &MediaTools, dir: &Path, fps: u32) -> (Timeline, Timeline, Timeline, u64) {
    let a = dir.join(format!("a-{fps}-wide.mp4"));
    let b = dir.join(format!("b-{fps}-std.mp4"));
    make_source(tools, &a, W, fps, false);
    make_source(tools, &b, 120, fps, true);
    let mut sources = Timeline::default();
    sources.base.width = W as u32;
    sources.base.height = H as u32;
    sources.base.fps = fps;
    let a_id = sources.append_video(tools.probe(&a).unwrap()).unwrap();
    let b_id = sources.append_video(tools.probe(&b).unwrap()).unwrap();
    for clip in &mut sources.base.clips {
        clip.in_ms = TRIM_IN;
        clip.out_ms = TRIM_OUT;
    }
    sources.validate().unwrap();
    let mut ordinary = sources.clone();
    ordinary
        .set_transition_graph(a_id, OVERLAP_MS, TransitionPreset::twin_drift())
        .unwrap();
    let mut active = ordinary.clone();
    active
        .set_motion_transition(
            a_id,
            Some(MotionTransition {
                fps,
                overlap_ms: OVERLAP_MS,
                a: material(&a, a_id, false),
                b: material(&b, b_id, true),
                strength: STRENGTH,
                phase_x: PHASE[0],
                phase_y: PHASE[1],
            }),
        )
        .unwrap();
    (sources, ordinary, active, a_id)
}

fn settings(t: &Timeline) -> ExportSettings {
    ExportSettings {
        audio_kbps: 320,
        video_rate: VideoRate::Crf(0),
        ..ExportSettings::from_timeline(t)
    }
}

fn render(tools: &MediaTools, t: &Timeline, p: &Path, export: ExportSettings) {
    render_with_settings(tools, t, p, &export, |_| {}).unwrap_or_else(|e| panic!("{p:?}: {e:#}"));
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

fn check_clock(tools: &MediaTools, path: &Path, fps: u32) {
    let probe = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let raw = run(Command::new(probe)
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_frames",
            "-show_entries",
            "stream=time_base,duration_ts:frame=media_type,best_effort_timestamp",
            "-of",
            "json",
        ])
        .arg(path));
    let data: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(data["streams"][0]["time_base"], format!("1/{fps}"));
    assert_eq!(data["streams"][0]["duration_ts"], fps * 5 / 4);
    assert_eq!(data["streams"][1]["time_base"], "1/48000");
    assert_eq!(data["streams"][1]["duration_ts"], 60_000);
    for (n, p) in data["frames"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["media_type"] == "video")
        .enumerate()
    {
        assert_eq!(p["best_effort_timestamp"], n);
    }
}

fn fetch(s: &[u8], x: usize, y: usize, dx: f64, dy: f64) -> f64 {
    let coord = |p: usize, d: f64, max: usize| {
        ((p as f64 - d + 0.5).floor() as isize).clamp(0, max as isize - 1) as usize
    };
    f64::from(s[coord(y, dy, H) * W + coord(x, dx, W)])
}

#[test]
fn real_normalized_graph_motion_at_24_60_120_keeps_exact_pts_and_pcm() {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe");
    let dir = tempfile::tempdir().unwrap();
    for fps in [24, 60, 120] {
        let (source, ordinary, active, id) = project(&tools, dir.path(), fps);
        let pp = dir.path().join(format!("source-{fps}.mp4"));
        let op = dir.path().join(format!("ordinary-{fps}.mp4"));
        let ap = dir.path().join(format!("active-{fps}.mp4"));
        render(&tools, &source, &pp, settings(&source));
        render(&tools, &ordinary, &op, settings(&ordinary));
        render(&tools, &active, &ap, settings(&active));
        check_clock(&tools, &op, fps);
        check_clock(&tools, &ap, fps);
        let pcm = decode(&tools, &op, false);
        assert!(pcm.len() >= 60_000 * 8);
        assert!(pcm.iter().any(|&sample| sample != 0));
        assert_eq!(
            pcm,
            decode(&tools, &ap, false),
            "seam altered live crossfade audio"
        );
        let unjoined = decode(&tools, &pp, true);
        let manual = decode(&tools, &op, true);
        let drift = decode(&tools, &ap, true);
        let fps = fps as usize;
        let (start, overlap) = (fps / 4, 3 * fps / 4);
        assert_eq!(unjoined.len(), 2 * fps * FRAME);
        assert_eq!(drift.len(), (fps + start) * FRAME);
        assert_eq!(drift.len(), manual.len());
        assert_eq!(&drift[..start * FRAME], &manual[..start * FRAME]);
        assert_eq!(&drift[fps * FRAME..], &manual[fps * FRAME..]);
        assert_eq!(
            &drift[start * FRAME..(start + 1) * FRAME],
            &manual[start * FRAME..(start + 1) * FRAME]
        );
        let dt = overlap as f64 / fps as f64;
        let (diff_x, diff_y) = (
            f64::from(VELOCITY_B[0]) * 120.0 - f64::from(VELOCITY_A[0]) * W as f64,
            (f64::from(VELOCITY_B[1]) - f64::from(VELOCITY_A[1])) * H as f64,
        );
        let half = 0.5 * f64::from(STRENGTH);
        let mut changed = 0usize;
        let mut error = 0u8;
        for k in 0..overlap {
            let p = k as f64 / overlap as f64;
            let g = 16.0 * (p * (1.0 - p)).powi(2);
            let f = (p - 0.5) * g;
            let dx = half * (f64::from(PHASE[0]) * W as f64 * g + dt * diff_x * f);
            let dy = half * (f64::from(PHASE[1]) * H as f64 * g + dt * diff_y * f);
            let alpha = p * p * (3.0 - 2.0 * p);
            let output = (start + k) * FRAME;
            let left = &unjoined[output..output + AREA];
            let right = &unjoined[(fps + k) * FRAME..(fps + k) * FRAME + AREA];
            for i in 0..AREA {
                let (x, y) = (i % W, i / W);
                let (a, b) = (fetch(left, x, y, dx, dy), fetch(right, x, y, -dx, -dy));
                let expected = (a + (b - a) * alpha).round() as u8;
                let actual = drift[output + i];
                error = error.max(actual.abs_diff(expected));
                changed += usize::from(actual != manual[output + i]);
            }
        }
        assert!(error <= 1, "{fps}fps max independent sample error {error}");
        assert!(
            changed > AREA / 2,
            "{fps}fps did not apply visible motion: {changed}"
        );
        let still =
            render_motion_transition_ab(&tools, &ordinary, &active, id, &AtomicBool::new(false))
                .unwrap();
        assert_eq!(
            (still.width, still.height, still.fps),
            (W as u32, H as u32, fps as u32)
        );
        assert_eq!(still.frame, (start + (overlap + 2) / 4) as u64);
        assert_ne!(still.before, still.after);
        assert_eq!(still.after.len(), AREA * 4);
        eprintln!("{fps} fps: {changed} altered seam luma pixels, max absolute sample error {error}, same decoded PCM");
    }
}

fn append_free(path: &Path) {
    // A valid trailing MOV free box changes the sampled file identity
    // without changing its decoded A/V contents.
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(b"\0\0\0\x10freeCONTENTS").unwrap();
    file.sync_all().unwrap();
}

#[test]
fn zero_stale_fps_no_resurrection_stamp_changes_and_budget_are_guarded() {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe");
    let dir = tempfile::tempdir().unwrap();
    let (_, ordinary, active, id) = project(&tools, dir.path(), 24);
    let control = dir.path().join("ordinary.mp4");
    let export = settings(&ordinary);
    render(&tools, &ordinary, &control, export);
    let bytes = fs::read(&control).unwrap();

    let mut zero = active.clone();
    let mut motion = zero.motion_transition(id).unwrap().clone();
    motion.strength = 0.0;
    zero.set_motion_transition(id, Some(motion)).unwrap();
    let target = dir.path().join("disabled.mp4");
    render(&tools, &zero, &target, export);
    assert_eq!(bytes, fs::read(target).unwrap());

    // Default measured phase=0 moves away from midpoint only. The
    // real review uses the first quarter and must show the velocity.
    let mut default_phase = active.clone();
    let mut measured = default_phase.motion_transition(id).unwrap().clone();
    measured.phase_x = 0.0;
    measured.phase_y = 0.0;
    default_phase
        .set_motion_transition(id, Some(measured))
        .unwrap();
    let proof = render_motion_transition_ab(
        &tools,
        &ordinary,
        &default_phase,
        id,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(proof.frame, 11);
    assert_ne!(
        proof.before, proof.after,
        "quarter poster lost default velocity-only drift"
    );

    let mut moved_fps = active.clone();
    moved_fps.base.fps = 60;
    let resurrect = dir.path().join("custom-export-not-resurrected.mp4");
    render(&tools, &moved_fps, &resurrect, export);
    assert_eq!(bytes, fs::read(resurrect).unwrap());

    let mut unrelated = active.clone();
    unrelated.base.clips[0].volume = 0.5;
    assert!(render_motion_transition_ab(
        &tools,
        &ordinary,
        &unrelated,
        id,
        &AtomicBool::new(false)
    )
    .is_err());

    let heavy = dir.path().join("over-budget.mp4");
    let error = render_with_settings(
        &tools,
        &active,
        &heavy,
        &ExportSettings {
            width: 2560,
            height: 1440,
            ..export
        },
        |_| {},
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("64 million overlap pixel-frames"),
        "{error:#}"
    );
    assert!(!heavy.exists());

    let original = &active.base.clips[0].media.path;
    let racing = dir.path().join("racing.mp4");
    let mut changed = false;
    let error = render_with_settings(&tools, &active, &racing, &export, |p| {
        if p == 0.0 && !changed {
            append_free(original);
            changed = true;
        }
    })
    .unwrap_err();
    assert!(changed);
    assert!(
        format!("{error:#}").contains("sources changed during render"),
        "{error:#}"
    );
    assert!(!racing.exists());

    let stale = dir.path().join("stale-original.mp4");
    render(&tools, &active, &stale, export);
    assert_eq!(bytes, fs::read(stale).unwrap());
    assert!(
        render_motion_transition_ab(&tools, &ordinary, &active, id, &AtomicBool::new(false))
            .is_err()
    );
}
