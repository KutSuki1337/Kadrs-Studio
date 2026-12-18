//! CPU integration checks against actual FFmpeg media and the public v0.2 renderer.
//! No external assets, network, GPU, screenshot AI, or GUI test hooks are used.

use kadrs::{
    compose::render,
    media::MediaTools,
    model::Project,
    timeline::{AudioClip, Overlay, Timeline, Title, Transition, TransitionKind},
};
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
const FRAME_BYTES: usize = W * H * 3;
const RATE: usize = 48_000;
const RED: [u8; 3] = [255, 0, 0];
const BLUE: [u8; 3] = [0, 0, 255];
const YELLOW: [u8; 3] = [255, 255, 0];
const CYAN: [u8; 3] = [0, 255, 255];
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

fn video_fixture(tools: &MediaTools, path: &Path, lavfi: &str, with_audio: bool) {
    let mut cmd = ffmpeg(tools);
    cmd.args(["-f", "lavfi", "-i", lavfi]);
    if with_audio {
        cmd.args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=480:sample_rate=48000:duration=2",
            "-c:a",
            "pcm_s16le",
        ]);
    } else {
        cmd.arg("-an");
    }
    run(cmd.args(["-c:v", "ffv1", "-threads:v", "1"]).arg(path));
}

fn audio_fixture(tools: &MediaTools, path: &Path) {
    // At 200 ms, the first frequency gives way to the one that must survive trim.
    run(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            "aevalsrc='if(lt(t,0.2),0.12*sin(2*PI*1350*t),0.12*sin(2*PI*960*t))':s=48000:d=2",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(path));
}

fn new_base(tools: &MediaTools, a: &Path, b: &Path) -> Project {
    let mut base = Project::default();
    base.width = W as u32;
    base.height = H as u32;
    base.fps = FPS;
    base.append(tools.probe(a).expect("probe red clip"))
        .unwrap();
    base.append(tools.probe(b).expect("probe blue clip"))
        .unwrap();
    base
}

fn timeline(base: Project, kind: TransitionKind) -> Timeline {
    let after_id = base.clips[0].id;
    Timeline {
        base,
        transitions: vec![Transition {
            after_id,
            kind,
            duration_ms: 500,
        }],
        ..Timeline::default()
    }
}

fn render_ok(tools: &MediaTools, t: &Timeline, path: &Path) {
    let mut progress = Vec::new();
    render(tools, t, path, |p| progress.push(p))
        .unwrap_or_else(|err| panic!("render {} failed: {err:#}", path.display()));
    assert!(path.metadata().unwrap().len() > 0);
    assert!(
        progress
            .iter()
            .all(|p| p.is_finite() && (0.0..=1.0).contains(p))
            && progress.windows(2).all(|pair| pair[0] <= pair[1])
            && progress.last().is_some_and(|p| (p - 1.0).abs() < 0.0001),
        "invalid progress: {progress:?}"
    );
}

fn decoded_video(tools: &MediaTools, path: &Path) -> Vec<u8> {
    run(ffmpeg(tools).args(["-threads", "1", "-i"]).arg(path).args([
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
    .stdout
}

fn decoded_audio(tools: &MediaTools, path: &Path) -> Vec<f32> {
    let bytes = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map", "0:a:0", "-vn", "-f", "f32le", "-ac", "1", "-ar", "48000", "pipe:1",
    ]))
    .stdout;
    assert_eq!(bytes.len() % 4, 0);
    bytes
        .chunks_exact(4)
        .map(|x| f32::from_le_bytes(x.try_into().unwrap()))
        .collect()
}

fn rgb(video: &[u8], frame: usize, x: usize, y: usize) -> [u8; 3] {
    assert!(x < W && y < H);
    let offset = frame * FRAME_BYTES + 3 * (y * W + x);
    video[offset..offset + 3].try_into().unwrap()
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

fn white_pixels(video: &[u8], frame: usize) -> usize {
    (15..78)
        .flat_map(|y| (8..310).map(move |x| (x, y)))
        .filter(|&(x, y)| rgb(video, frame, x, y).into_iter().all(|v| v > 200))
        .count()
}

fn sample_range(samples: &[f32], start_ms: usize, end_ms: usize) -> &[f32] {
    &samples[start_ms * RATE / 1000..end_ms * RATE / 1000]
}

fn magnitude(samples: &[f32], hz: f64) -> f64 {
    let factor = std::f64::consts::TAU * hz / RATE as f64;
    let (a, b) = samples
        .iter()
        .enumerate()
        .fold((0., 0.), |(a, b), (i, &v)| {
            let (s, c) = (factor * i as f64).sin_cos();
            (a + f64::from(v) * s, b + f64::from(v) * c)
        });
    a.hypot(b) / samples.len() as f64
}

fn verify_mp4(tools: &MediaTools, path: &Path) {
    let sibling = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", env::consts::EXE_SUFFIX));
    let executable = if sibling.is_file() {
        sibling
    } else {
        PathBuf::from("ffprobe")
    };
    let output = run(Command::new(executable)
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name,width,height,avg_frame_rate,pix_fmt:format=format_name,duration",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path));
    let meta = String::from_utf8(output.stdout).unwrap();
    let codecs: Vec<_> = meta
        .lines()
        .filter_map(|s| s.strip_prefix("codec_name="))
        .collect();
    assert_eq!(codecs, ["h264", "aac"], "mux:\n{meta}");
    for expected in [
        "width=320",
        "height=180",
        "avg_frame_rate=20/1",
        "pix_fmt=yuv420p",
    ] {
        assert!(
            meta.lines().any(|line| line == expected),
            "missing {expected}:\n{meta}"
        );
    }
    assert!(meta.lines().any(|s| s
        .strip_prefix("format_name=")
        .is_some_and(|names| names.split(',').any(|n| n == "mp4"))));
    let duration: f64 = meta
        .lines()
        .find_map(|s| s.strip_prefix("duration="))
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        (duration - 3.5).abs() <= 0.025,
        "MP4 duration {duration}s, expected 3.5s:\n{meta}"
    );
}

#[test]
fn composed_roundtrip_exports_dissolve_overlay_literal_title_and_positioned_audio() {
    let _guard = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let tools =
        MediaTools::discover().expect("install FFmpeg and ffprobe for render integration tests");
    let dir = TempDir::new().unwrap();
    let file = |name| dir.path().join(name);
    let a = file("Красный clip.mkv");
    let b = file("Синий clip.mkv");
    let overlay_path = file("Жёлтый PiP.mkv");
    let wav_path = file("Вторая дорожка.wav");
    let wav_a2_path = file("Дорожка A2.wav");
    video_fixture(&tools, &a, "color=red:s=320x180:r=20:d=2", true);
    video_fixture(&tools, &b, "color=blue:s=320x180:r=20:d=2", false);
    video_fixture(
        &tools,
        &overlay_path,
        "color=yellow:s=160x90:r=20:d=1",
        false,
    );
    audio_fixture(&tools, &wav_path);
    run(ffmpeg(&tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=720:sample_rate=48000:duration=1",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(&wav_a2_path));

    let project = new_base(&tools, &a, &b);
    // Verify that a genuine v1 file, not just a default version-two state, migrates.
    let old = file("старый проект.kadrs");
    project.save(&old).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&fs::read(&old).unwrap()).unwrap()["version"],
        1
    );
    let migrated = Timeline::load(&old).expect("load version 1 in the version 2 model");
    assert_eq!(migrated.base.clips.len(), 2);
    assert_eq!(migrated.duration_ms(), 4_000);
    assert!(migrated.transitions.is_empty());
    assert!(
        migrated.audio.is_empty() && migrated.overlays.is_empty() && migrated.titles.is_empty()
    );
    assert_eq!(
        migrated.base.clips[0].media.path,
        project.clips[0].media.path
    );

    let mut t = timeline(migrated.base, TransitionKind::Dissolve);
    let (path, source_duration_ms) = tools.probe_audio(&wav_path).unwrap();
    assert_eq!(source_duration_ms, 2_000);
    t.audio.push(AudioClip {
        id: 101,
        path,
        source_duration_ms,
        in_ms: 200,
        out_ms: 2_000,
        start_ms: 900,
        gain: 0.6,
        track: 0,
    });
    let (a2_path, source_duration_ms) = tools.probe_audio(&wav_a2_path).unwrap();
    t.audio.push(AudioClip {
        id: 104,
        path: a2_path,
        source_duration_ms,
        in_ms: 0,
        out_ms: 700,
        start_ms: 2200,
        gain: 0.75,
        track: 1,
    });
    t.overlays.push(Overlay {
        id: 102,
        media: tools.probe(&overlay_path).unwrap(),
        in_ms: 0,
        out_ms: 1000,
        start_ms: 2_200,
        x: 0.55,
        y: 0.6,
        width: 0.30,
        opacity: 1.0,
    });
    let text = "Тест: 100% ['x'] \\ %{badfunc}";
    t.titles.push(Title {
        id: 103,
        text: text.into(),
        start_ms: 250,
        end_ms: 750,
        x: 0.05,
        y: 0.1,
        size: 0.14,
        color: [255; 3],
    });
    t.validate().unwrap();
    assert_eq!(t.duration_ms(), 3_500);
    assert_eq!(
        t.video_spans()
            .iter()
            .map(|s| (s.index, s.start_ms, s.end_ms))
            .collect::<Vec<_>>(),
        [(0, 0, 2_000), (1, 1_500, 3_500)]
    );

    let saved = file("новый проект.kadrs");
    t.save(&saved).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&fs::read(&saved).unwrap()).unwrap()["version"],
        10
    );
    let t = Timeline::load(&saved).unwrap();
    assert_eq!(t.titles[0].text, text);
    assert_eq!(t.titles[0].end_ms, 750);
    assert_eq!(t.audio[0].start_ms, 900);
    assert_eq!(t.audio[0].in_ms, 200);
    assert_eq!(t.audio[0].gain, 0.6);
    assert_eq!((t.audio[1].track, t.audio[1].start_ms), (1, 2_200));
    assert_eq!(
        t.overlays[0].media.path,
        tools.probe(&overlay_path).unwrap().path
    );
    assert_eq!(t.overlays[0].width, 0.30);
    assert_eq!(t.transitions[0].kind, TransitionKind::Dissolve);

    let out = file("Композит с титрами.mp4");
    render_ok(&tools, &t, &out);
    verify_mp4(&tools, &out);
    let video = decoded_video(&tools, &out);
    assert_eq!(
        video.len(),
        70 * FRAME_BYTES,
        "500 ms overlapping 20 FPS clips give 70 frames"
    );
    color(rgb(&video, 27, 150, 100), RED, 18, "before dissolve");
    color(
        rgb(&video, 35, 150, 100),
        [127, 0, 127],
        35,
        "dissolve midpoint",
    );
    color(
        rgb(&video, 40, 150, 100),
        BLUE,
        18,
        "at first blue-only frame",
    );

    assert_eq!(white_pixels(&video, 4), 0, "title appears before 250 ms");
    assert!(
        white_pixels(&video, 5) > 90,
        "literal title did not render at its inclusive start"
    );
    assert!(
        white_pixels(&video, 14) > 90,
        "literal title did not render at its last frame"
    );
    assert_eq!(white_pixels(&video, 15), 0, "title end should be exclusive");
    color(
        rgb(&video, 9, 100, 100),
        RED,
        18,
        "title does not spill into lower frame",
    );

    color(
        rgb(&video, 43, 210, 135),
        BLUE,
        18,
        "overlay starts at 2.2 s, not earlier",
    );
    color(
        rgb(&video, 44, 210, 135),
        YELLOW,
        18,
        "PiP at its independent start",
    );
    color(
        rgb(&video, 63, 210, 135),
        YELLOW,
        18,
        "PiP final visible frame",
    );
    color(
        rgb(&video, 64, 210, 135),
        BLUE,
        18,
        "PiP out-point is exclusive",
    );
    for (x, y) in [(165, 135), (210, 100), (285, 135), (210, 171)] {
        color(
            rgb(&video, 52, x, y),
            BLUE,
            18,
            "outside positioned PiP border",
        );
    }

    let audio = decoded_audio(&tools, &out);
    assert!(
        audio.len().abs_diff(7 * RATE / 2) <= 1024,
        "wrong decoded audio length: {}",
        audio.len()
    );
    let before = sample_range(&audio, 720, 870);
    let together = sample_range(&audio, 930, 1030);
    let auxiliary_only = sample_range(&audio, 2_040, 2_140);
    let both_auxiliary = sample_range(&audio, 2_250, 2_500);
    let a2_only = sample_range(&audio, 2_750, 2_850);
    let after = sample_range(&audio, 3_000, 3_350);
    assert!(
        magnitude(before, 480.0) > 0.012,
        "original sound missing before independent layer"
    );
    assert!(
        magnitude(before, 960.0) < 0.0015,
        "independent layer leaked before placement"
    );
    assert!(
        magnitude(together, 480.0) > 0.012 && magnitude(together, 960.0) > 0.012,
        "tracks should overlap: 480={}, 960={}",
        magnitude(together, 480.0),
        magnitude(together, 960.0)
    );
    assert!(
        magnitude(together, 1350.0) < 0.006,
        "trimmed-out first tone leaked"
    );
    assert!(
        magnitude(auxiliary_only, 960.0) > 0.012,
        "audio layer gone when base has no audio"
    );
    assert!(
        magnitude(auxiliary_only, 480.0) < 0.002,
        "base tone continued after transition"
    );
    assert!(
        magnitude(auxiliary_only, 720.0) < 0.002,
        "A2 leaked before its 2.2 s start"
    );
    assert!(
        magnitude(both_auxiliary, 720.0) > 0.012 && magnitude(both_auxiliary, 960.0) > 0.012,
        "A1 and A2 were not mixed during overlap"
    );
    assert!(
        magnitude(a2_only, 720.0) > 0.012 && magnitude(a2_only, 960.0) < 0.002,
        "A1 did not stop at 2.7 s while A2 remained active"
    );
    assert!(
        after.iter().all(|s| s.abs() < 0.005),
        "sound did not stop after the final auxiliary lane ended at 2.9 s"
    );
}

#[test]
fn dip_wipe_and_slide_have_distinct_geometry_at_transition_midpoint() {
    let _guard = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let tools =
        MediaTools::discover().expect("install FFmpeg and ffprobe for render integration tests");
    let dir = TempDir::new().unwrap();
    let a = dir.path().join("red-yellow-marker.mkv");
    let b = dir.path().join("blue-cyan-marker.mkv");
    video_fixture(
        &tools,
        &a,
        "color=red:s=320x180:r=20:d=2,drawbox=x=224:y=0:w=38:h=ih:c=yellow:t=fill",
        false,
    );
    video_fixture(
        &tools,
        &b,
        "color=blue:s=320x180:r=20:d=2,drawbox=x=58:y=0:w=38:h=ih:c=cyan:t=fill",
        false,
    );
    let base = new_base(&tools, &a, &b);
    for (name, kind, left, right) in [
        ("dip", TransitionKind::DipToBlack, [0; 3], [0; 3]),
        ("wipe", TransitionKind::WipeLeft, RED, BLUE),
        ("slide", TransitionKind::SlideLeft, YELLOW, CYAN),
    ] {
        let out = dir.path().join(format!("{name}.mp4"));
        let t = timeline(base.clone(), kind);
        render_ok(&tools, &t, &out);
        let video = decoded_video(&tools, &out);
        assert_eq!(
            video.len(),
            70 * FRAME_BYTES,
            "{name} shortened or lengthened timeline"
        );
        color(
            rgb(&video, 26, 80, 95),
            RED,
            18,
            &format!("{name} stable pre-cut"),
        );
        color(
            rgb(&video, 43, 240, 95),
            BLUE,
            18,
            &format!("{name} stable post-cut"),
        );
        // fadeblack's easing depends on the FFmpeg version; look for actual
        // black inside the overlap, not a particular sample of its easing curve.
        let sample = if name == "dip" {
            (31..40)
                .min_by_key(|&frame| {
                    [80, 240]
                        .into_iter()
                        .flat_map(|x| rgb(&video, frame, x, 95))
                        .max()
                        .unwrap()
                })
                .unwrap()
        } else {
            35
        };
        color(
            rgb(&video, sample, 80, 95),
            left,
            28,
            &format!("{name} midpoint left"),
        );
        color(
            rgb(&video, sample, 240, 95),
            right,
            28,
            &format!("{name} midpoint right"),
        );
    }
}
