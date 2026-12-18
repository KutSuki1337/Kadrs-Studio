//! CPU end-to-end coverage of retime visuals, pitch and source clocks, actual color grade.
//! All image/audio fixtures are generated locally with the same FFmpeg as production export.

use kadrs::{
    compose::render,
    grade::ColorGrade,
    media::MediaTools,
    retime::Retime,
    timeline::{AudioClip, Overlay, Timeline, TransitionKind},
};
use serde_json::{json, Value};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::Mutex,
};
use tempfile::TempDir;

const W: usize = 320;
const H: usize = 180;
const FPS: u32 = 20;
const FRAME_LEN: usize = W * H * 3;
const RATE: usize = 48_000;
const BLACK: [u8; 3] = [0, 0, 0];
const RED: [u8; 3] = [255, 0, 0];
const BLUE: [u8; 3] = [0, 0, 255];
const LIME: [u8; 3] = [0, 255, 0];
const WHITE: [u8; 3] = [255, 255, 255];
static SERIAL: Mutex<()> = Mutex::new(());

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

fn video_fixture(tools: &MediaTools, path: &Path, image: &str, sound: Option<&str>) {
    let mut cmd = ffmpeg(tools);
    cmd.args(["-f", "lavfi", "-i", image]);
    if let Some(sound) = sound {
        cmd.args(["-f", "lavfi", "-i", sound, "-c:a", "pcm_s16le"]);
    } else {
        cmd.arg("-an");
    }
    run(cmd.args(["-c:v", "ffv1", "-threads:v", "1"]).arg(path));
}

fn tone(tools: &MediaTools, path: &Path, hz: u32, duration: &str) {
    let sine = format!("sine=frequency={hz}:sample_rate={RATE}:duration={duration}");
    run(ffmpeg(tools)
        .args(["-f", "lavfi", "-i", &sine, "-c:a", "pcm_s16le"])
        .arg(path));
}

fn canvas() -> Timeline {
    let mut t = Timeline::default();
    t.base.width = W as u32;
    t.base.height = H as u32;
    t.base.fps = FPS;
    t
}

fn render_ok(tools: &MediaTools, t: &Timeline, path: &Path) {
    let mut progress = Vec::new();
    t.validate().unwrap();
    render(tools, t, path, |p| progress.push(p))
        .unwrap_or_else(|err| panic!("render {} failed: {err:#}", path.display()));
    assert!(progress
        .iter()
        .all(|p| p.is_finite() && (0.0..=1.0).contains(p)));
    assert!(progress.windows(2).all(|pair| pair[0] <= pair[1]));
    assert_eq!(progress.last().copied(), Some(1.0));
}

fn video(tools: &MediaTools, path: &Path, filters: Option<&str>) -> Vec<u8> {
    let mut cmd = ffmpeg(tools);
    cmd.args(["-threads", "1", "-i"])
        .arg(path)
        .args(["-map", "0:v:0", "-an"]);
    if let Some(filters) = filters {
        cmd.args(["-vf", filters]);
    }
    run(cmd.args([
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
    .stdout
}

fn rgb(video: &[u8], frame: usize, x: usize, y: usize) -> [u8; 3] {
    assert!(x < W && y < H);
    let at = frame * FRAME_LEN + 3 * (y * W + x);
    video[at..at + 3].try_into().unwrap()
}

fn color(actual: [u8; 3], expected: [u8; 3], tolerance: u8, desc: &str) {
    assert!(
        actual
            .iter()
            .zip(expected)
            .all(|(got, expected)| got.abs_diff(expected) <= tolerance),
        "{desc}: expected ~{expected:?}, got {actual:?}"
    );
}

fn audio(tools: &MediaTools, path: &Path) -> Vec<f32> {
    let bytes = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map", "0:a:0", "-vn", "-f", "f32le", "-ac", "1", "-ar", "48000", "pipe:1",
    ]))
    .stdout;
    assert_eq!(bytes.len() % 4, 0);
    bytes
        .chunks_exact(4)
        .map(|p| f32::from_le_bytes(p.try_into().unwrap()))
        .collect()
}

fn band(samples: &[f32], from: usize, to: usize, hz: f64) -> f64 {
    let samples = &samples[from * RATE / 1000..to * RATE / 1000];
    let radians = std::f64::consts::TAU * hz / RATE as f64;
    let (a, b) = samples
        .iter()
        .enumerate()
        .fold((0., 0.), |(a, b), (i, &v)| {
            let (s, c) = (i as f64 * radians).sin_cos();
            (a + f64::from(v) * s, b + f64::from(v) * c)
        });
    a.hypot(b) / samples.len() as f64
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
    serde_json::from_slice(&run(Command::new(executable)
        .args(["-v", "error", "-show_entries",
            "stream=codec_name,time_base,avg_frame_rate,width,height,nb_frames,duration:format=duration",
            "-of", "json"])
        .arg(path)).stdout).unwrap()
}

#[test]
fn forward_reverse_freeze_keep_precise_picture_clock_pitch_and_independent_sound() {
    let _guard = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let tools =
        MediaTools::discover().expect("install FFmpeg and ffprobe for render integration tests");
    let dir = TempDir::new().unwrap();
    let source = dir.path().join("цвета с тремя тонами.mkv");
    let bed = dir.path().join("independent tone 1160Hz.wav");
    video_fixture(
        &tools,
        &source,
        concat!(
            "color=black:s=320x180:r=20:d=3,",
            "drawbox=x=0:y=0:w=iw:h=ih:c=red:t=fill:enable='lt(t,1)',",
            "drawbox=x=0:y=0:w=iw:h=ih:c=lime:t=fill:enable='between(t,1,1.999)',",
            "drawbox=x=0:y=0:w=iw:h=ih:c=blue:t=fill:enable='gte(t,2)',",
            "drawbox=x=240:y=16:w=54:h=36:c=white:t=fill:enable='between(t,1.75,1.799)'",
        ),
        Some("aevalsrc='0.12*if(lt(t,1),sin(2*PI*420*t),if(lt(t,2),sin(2*PI*610*t),sin(2*PI*900*t)))':s=48000:d=3"),
    );
    tone(&tools, &bed, 1160, "0.65");
    let media = tools.probe(&source).unwrap();
    let mut original = canvas();
    let first = original.append_video(media.clone()).unwrap();
    let second = original.append_video(media.clone()).unwrap();
    let third = original.append_video(media).unwrap();
    for index in 0..3 {
        original.base.trim(index, 500, 2500).unwrap();
    }
    let old = dir.path().join("actual old v4 project.kadrs");
    let doc = json!({
        "version":4,
        "timeline": { "base":original.base, "v1_gaps": { (first.to_string()):200, (second.to_string()):400 } }
    });
    fs::write(&old, serde_json::to_vec_pretty(&doc).unwrap()).unwrap();
    let mut t =
        Timeline::load(&old).expect("a v4 project should load without grade or retime fields");
    assert_eq!(t.gap_before(first), 200);
    assert_eq!(t.gap_before(second), 400);
    assert_eq!(t.duration_ms(), 6600);
    t.set_primary_retime(first, Retime::Forward { speed: 2.0 })
        .unwrap();
    t.set_primary_retime(second, Retime::Reverse { speed: 1.0 })
        .unwrap();
    t.set_primary_retime(
        third,
        Retime::Freeze {
            source_ms: 1750,
            duration_ms: 650,
        },
    )
    .unwrap();
    let id = t.fresh_id().unwrap();
    let (path, source_duration_ms) = tools.probe_audio(&bed).unwrap();
    assert_eq!(source_duration_ms, 650);
    t.audio.push(AudioClip {
        id,
        path,
        source_duration_ms,
        in_ms: 0,
        out_ms: 650,
        start_ms: 3800,
        gain: 1.0,
        track: 0,
    });
    assert_eq!(
        t.video_spans()
            .iter()
            .map(|s| (s.index, s.start_ms, s.end_ms))
            .collect::<Vec<_>>(),
        [(0, 200, 1200), (1, 1600, 3600), (2, 3600, 4250)]
    );
    assert_eq!(t.duration_ms(), 4450);

    let project = dir.path().join("retimed v5.kadrs");
    t.save(&project).unwrap();
    let doc: Value = serde_json::from_slice(&fs::read(&project).unwrap()).unwrap();
    assert_eq!(doc["version"], 10);
    let t = Timeline::load(&project).unwrap();
    let out = dir.path().join("retime proof.mp4");
    render_ok(&tools, &t, &out);
    let mux = probe(&tools, &out);
    assert_eq!(mux["streams"][0]["codec_name"], "h264");
    assert_eq!(mux["streams"][1]["codec_name"], "aac");
    assert_eq!(mux["streams"][0]["avg_frame_rate"], "20/1");
    assert_eq!(mux["streams"][0]["nb_frames"], "89");
    let duration: f64 = mux["format"]["duration"].as_str().unwrap().parse().unwrap();
    assert!(
        (duration - 4.45).abs() <= 0.02,
        "output duration {duration}s"
    );

    let picture = video(&tools, &out, None);
    assert_eq!(picture.len(), 89 * FRAME_LEN);
    for (frame, expected, label) in [
        (3, BLACK, "leading gap"),
        (4, RED, "forward first frame from trim"),
        (8, RED, "first accelerated segment"),
        (12, LIME, "accelerated middle"),
        (22, BLUE, "accelerated third segment"),
        (24, BLACK, "gap starts after accelerated clip"),
        (31, BLACK, "gap before reverse"),
        (32, BLUE, "reverse begins on last source color"),
        (39, BLUE, "reverse first segment"),
        (47, LIME, "reverse middle"),
        (67, RED, "reverse final segment"),
        (71, RED, "reverse last frame at source in point"),
        (85, BLACK, "audio-only tail"),
        (88, BLACK, "tail last frame"),
    ] {
        color(rgb(&picture, frame, 142, 90), expected, 20, label);
    }
    for frame in 72..85 {
        color(
            rgb(&picture, frame, 142, 90),
            LIME,
            20,
            "freeze repeats selected source color",
        );
        color(
            rgb(&picture, frame, 260, 30),
            WHITE,
            20,
            "freeze repeats marker that exists in exactly one source frame",
        );
    }

    let samples = audio(&tools, &out);
    assert!(samples.len().abs_diff(4450 * RATE / 1000) <= 1024);
    for (from, to, hz) in [
        (260, 380, 420.0),
        (600, 780, 610.0),
        (1030, 1150, 900.0),
        (1660, 1940, 900.0),
        (2190, 2680, 610.0),
        (3180, 3480, 420.0),
    ] {
        assert!(
            band(&samples, from, to, hz) > 0.015,
            "original {hz}Hz tone missing from {from}..{to}ms"
        );
    }
    assert!(
        band(&samples, 260, 380, 840.0) < 0.005,
        "2x forward should not double pitch"
    );
    assert!(
        band(&samples, 600, 780, 1220.0) < 0.005,
        "atempo should not shift original pitch"
    );
    for i in [420.0, 610.0, 900.0] {
        assert!(
            band(&samples, 1320, 1510, i) < 0.002,
            "original sound leaked into gap"
        );
        assert!(
            band(&samples, 3670, 3760, i) < 0.002,
            "original sound leaked into unaccompanied freeze"
        );
        assert!(
            band(&samples, 3930, 4160, i) < 0.002,
            "original sound leaked into accompanied freeze"
        );
    }
    assert!(
        band(&samples, 3930, 4160, 1160.0) > 0.016,
        "independent audio should continue through freeze"
    );
    assert!(
        band(&samples, 4290, 4400, 1160.0) > 0.016,
        "independent audio should continue on black tail"
    );
}

#[test]
fn primary_and_overlay_grade_match_actual_ffmpeg_color_controls_and_keep_geometry() {
    let _guard = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let tools =
        MediaTools::discover().expect("install FFmpeg and ffprobe for render integration tests");
    let dir = TempDir::new().unwrap();
    let base = dir.path().join("primary color.mkv");
    let source = dir.path().join("overlay color.mkv");
    video_fixture(
        &tools,
        &base,
        "color=0xc85828:s=320x180:r=20:d=2,drawbox=x=0:y=0:w=100:h=ih:c=0x594029:t=fill",
        None,
    );
    video_fixture(&tools, &source, "color=0x9d8040:s=320x180:r=20:d=1", None);

    let mut t = canvas();
    let id = t.append_video(tools.probe(&base).unwrap()).unwrap();
    let overlay_id = t.fresh_id().unwrap();
    t.overlays.push(Overlay {
        id: overlay_id,
        media: tools.probe(&source).unwrap(),
        in_ms: 0,
        out_ms: 1000,
        start_ms: 500,
        x: 0.52,
        y: 0.1,
        width: 0.43,
        opacity: 1.0,
    });

    let neutral = dir.path().join("ungraded.mp4");
    render_ok(&tools, &t, &neutral);
    let neutral = video(&tools, &neutral, None);
    let overlay_before = rgb(&neutral, 20, 220, 50);
    let primary_before = rgb(&neutral, 20, 135, 90);
    assert!(primary_before[0].abs_diff(primary_before[2]) > 75);
    assert!(overlay_before[0].abs_diff(overlay_before[2]) > 45);

    t.set_color_grade(
        id,
        ColorGrade {
            brightness: 0.12,
            contrast: 1.1,
            saturation: 0.0,
            gamma: 1.2,
        },
    )
    .unwrap();
    t.set_color_grade(
        overlay_id,
        ColorGrade {
            brightness: -0.02,
            contrast: 0.9,
            saturation: 0.0,
            gamma: 0.72,
        },
    )
    .unwrap();
    let project = dir.path().join("graded v5.kadrs");
    t.save(&project).unwrap();
    let t = Timeline::load(&project).unwrap();
    let graded_path = dir.path().join("graded.mp4");
    render_ok(&tools, &t, &graded_path);
    let graded = video(&tools, &graded_path, None);
    assert_eq!(graded.len(), 40 * FRAME_LEN);

    // Independent FFmpeg reference for each grade, avoiding shared app graph logic.
    let reference_primary = video(
        &tools,
        &base,
        Some("eq=brightness=0.12:contrast=1.1:saturation=0:gamma=1.2"),
    );
    let reference_overlay = video(
        &tools,
        &source,
        Some("eq=brightness=-0.02:contrast=0.9:saturation=0:gamma=0.72"),
    );
    let dark_ref = rgb(&reference_primary, 0, 60, 90);
    let bright_ref = rgb(&reference_primary, 0, 135, 90);
    let overlay_ref = rgb(&reference_overlay, 0, 150, 90);
    for (actual, expected, description) in [
        (
            rgb(&graded, 20, 60, 90),
            dark_ref,
            "primary dark patch grade",
        ),
        (
            rgb(&graded, 20, 135, 90),
            bright_ref,
            "primary bright patch grade",
        ),
        (
            rgb(&graded, 20, 220, 50),
            overlay_ref,
            "separate overlay grade",
        ),
        (rgb(&graded, 9, 220, 50), bright_ref, "before overlay start"),
        (rgb(&graded, 30, 220, 50), bright_ref, "after overlay end"),
        (
            rgb(&graded, 20, 220, 125),
            bright_ref,
            "grade does not expand overlay geometry",
        ),
    ] {
        color(actual, expected, 14, description);
        assert!(
            actual[0].abs_diff(actual[2]) < 8,
            "{description} not desaturated: {actual:?}"
        );
    }
    assert!(
        bright_ref[0].abs_diff(dark_ref[0]) > 23,
        "grade should retain visible tonal contrast"
    );
}

#[test]
fn transition_uses_retimed_clip_lengths_and_gap_still_has_black_frames() {
    let _guard = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let tools =
        MediaTools::discover().expect("install FFmpeg and ffprobe for render integration tests");
    let dir = TempDir::new().unwrap();
    let red = dir.path().join("transition-red.mkv");
    let blue = dir.path().join("transition-blue.mkv");
    let green = dir.path().join("transition-green.mkv");
    video_fixture(&tools, &red, "color=red:s=320x180:r=20:d=2", None);
    video_fixture(&tools, &blue, "color=blue:s=320x180:r=20:d=2", None);
    video_fixture(&tools, &green, "color=lime:s=320x180:r=20:d=0.4", None);
    let mut t = canvas();
    let a = t.append_video(tools.probe(&red).unwrap()).unwrap();
    let b = t.append_video(tools.probe(&blue).unwrap()).unwrap();
    let c = t.append_video(tools.probe(&green).unwrap()).unwrap();
    t.set_primary_retime(a, Retime::Forward { speed: 2.0 })
        .unwrap();
    t.set_primary_retime(b, Retime::Reverse { speed: 2.0 })
        .unwrap();
    t.set_gap_before(a, 200).unwrap();
    t.set_gap_before(c, 300).unwrap();
    t.set_transition(a, Some((TransitionKind::Dissolve, 400)))
        .unwrap();
    assert_eq!(
        t.video_spans()
            .iter()
            .map(|s| (s.index, s.start_ms, s.end_ms))
            .collect::<Vec<_>>(),
        [(0, 200, 1200), (1, 800, 1800), (2, 2100, 2500)]
    );
    let out = dir.path().join("transition among retimed clips.mp4");
    render_ok(&tools, &t, &out);
    let picture = video(&tools, &out, None);
    assert_eq!(picture.len(), 50 * FRAME_LEN);
    for (frame, expected, label) in [
        (3, BLACK, "leading gap"),
        (12, RED, "shortened first clip"),
        (20, [127, 0, 127], "retimed transition midpoint"),
        (26, BLUE, "shortened second clip"),
        (35, BLUE, "second clip end"),
        (36, BLACK, "following gap begins"),
        (41, BLACK, "gap lasts exact frame count"),
        (42, LIME, "third clip starts at fixed timeline time"),
        (49, LIME, "final frame"),
    ] {
        color(rgb(&picture, frame, 158, 88), expected, 29, label);
    }
}
