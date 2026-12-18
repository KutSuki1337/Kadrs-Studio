//! CPU end-to-end coverage: storyline gaps/move, compositing order, and transforms.
//! All media is created locally with FFmpeg's lavfi generators.

use kadrs::{
    compose::render,
    effects::Ease,
    media::MediaTools,
    timeline::{AudioClip, Overlay, Timeline, TrackKind},
    transform::{Crop, TransformFx, TransformKey},
};
use serde_json::{json, Value};
use std::{
    fs,
    path::Path,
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
const YELLOW: [u8; 3] = [255, 255, 0];
const LIME: [u8; 3] = [0, 255, 0];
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

fn video_fixture(tools: &MediaTools, path: &Path, lavfi: &str, audio: Option<(u32, &str)>) {
    let mut cmd = ffmpeg(tools);
    cmd.args(["-f", "lavfi", "-i", lavfi]);
    if let Some((hz, duration)) = audio {
        let sine = format!("sine=frequency={hz}:sample_rate={RATE}:duration={duration}");
        cmd.args(["-f", "lavfi", "-i", &sine, "-c:a", "pcm_s16le"]);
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

fn overlay(
    t: &mut Timeline,
    tools: &MediaTools,
    path: &Path,
    lane: u8,
    start_ms: u64,
    in_ms: u64,
    out_ms: u64,
    x: f32,
    y: f32,
) -> u64 {
    let id = t.fresh_id().unwrap();
    t.overlays.push(Overlay {
        id,
        media: tools.probe(path).unwrap(),
        in_ms,
        out_ms,
        start_ms,
        x,
        y,
        width: 0.5,
        opacity: 1.0,
    });
    t.set_overlay_track(id, lane).unwrap();
    id
}

fn rendered(tools: &MediaTools, t: &Timeline, path: &Path) -> Vec<u8> {
    let mut progress = Vec::new();
    t.validate().unwrap();
    render(tools, t, path, |p| progress.push(p))
        .unwrap_or_else(|err| panic!("render {} failed: {err:#}", path.display()));
    assert!(progress
        .iter()
        .all(|p| p.is_finite() && (0.0..=1.0).contains(p)));
    assert!(progress.windows(2).all(|pair| pair[0] <= pair[1]));
    assert_eq!(progress.last().copied(), Some(1.0));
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

#[test]
fn storyline_keeps_black_gaps_independent_audio_and_new_overlay_z_order() {
    let _guard = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let tools =
        MediaTools::discover().expect("install FFmpeg and ffprobe for render integration tests");
    let dir = TempDir::new().unwrap();
    let a = dir.path().join("red.480Hz.mkv");
    let b = dir.path().join("blue.720Hz.mkv");
    let c = dir.path().join("cyan.silent.mkv");
    let low = dir.path().join("lime.mkv");
    let top = dir.path().join("yellow.mkv");
    let middle_audio = dir.path().join("gap.1240Hz.wav");
    let late_audio = dir.path().join("late.960Hz.wav");
    video_fixture(&tools, &a, "color=red:s=320x180:r=20:d=1", Some((480, "1")));
    video_fixture(
        &tools,
        &b,
        "color=blue:s=320x180:r=20:d=1",
        Some((720, "1")),
    );
    video_fixture(&tools, &c, "color=cyan:s=320x180:r=20:d=0.5", None);
    video_fixture(&tools, &low, "color=lime:s=160x90:r=20:d=1", None);
    video_fixture(&tools, &top, "color=yellow:s=160x90:r=20:d=1", None);
    tone(&tools, &middle_audio, 1240, "0.5");
    tone(&tools, &late_audio, 960, "1.2");

    let mut t = canvas();
    let id_a = t.append_video(tools.probe(&a).unwrap()).unwrap();
    let id_b = t.append_video(tools.probe(&b).unwrap()).unwrap();
    let id_c = t.append_video(tools.probe(&c).unwrap()).unwrap();

    // A real v3 schema has neither field yet, but already includes tracks and alpha effects.
    let old = dir.path().join("old-v3.kadrs");
    let mut previous = json!({"version":3,"timeline": t});
    previous["timeline"]
        .as_object_mut()
        .unwrap()
        .remove("v1_gaps");
    previous["timeline"]
        .as_object_mut()
        .unwrap()
        .remove("transform_fx");
    previous["timeline"]["base"]["clips"][1]["media"]["path"] = json!("blue.720Hz.mkv");
    fs::write(&old, serde_json::to_vec_pretty(&previous).unwrap()).unwrap();
    let mut t = Timeline::load(&old).expect("v3 timeline should migrate with zero gaps");
    assert!(t.v1_gaps.is_empty() && t.transform_fx.is_empty());
    assert_eq!(t.base.clips[1].media.path, tools.probe(&b).unwrap().path);

    t.set_gap_before(id_a, 500).unwrap();
    t.set_gap_before(id_b, 500).unwrap();
    t.set_gap_before(id_c, 800).unwrap();
    t.move_primary(id_b, 2400)
        .expect("the middle clip has free space on both sides");
    assert_eq!(
        t.video_spans()
            .iter()
            .map(|s| (s.index, s.start_ms, s.end_ms))
            .collect::<Vec<_>>(),
        [(0, 500, 1500), (1, 2400, 3400), (2, 3800, 4300)]
    );

    let lower = t.add_track(TrackKind::Video, "Lower lime".into()).unwrap();
    let upper = t
        .add_track(TrackKind::Video, "Upper yellow".into())
        .unwrap();
    overlay(&mut t, &tools, &low, lower, 1600, 0, 300, 0.10, 0.10);
    overlay(&mut t, &tools, &top, upper, 1600, 0, 300, 0.10, 0.10);
    for (path, track, start_ms) in [(&middle_audio, 0, 1700), (&late_audio, 1, 3250)] {
        let (path, source_duration_ms) = tools.probe_audio(path).unwrap();
        let id = t.fresh_id().unwrap();
        t.audio.push(AudioClip {
            id,
            path,
            source_duration_ms,
            in_ms: 0,
            out_ms: source_duration_ms,
            start_ms,
            gain: 1.0,
            track,
        });
    }
    assert_eq!(t.duration_ms(), 4450);
    let before = dir.path().join("before reorder.mp4");
    let before = rendered(&tools, &t, &before);
    color(
        rgb(&before, 35, 91, 62),
        YELLOW,
        22,
        "upper lane draws over lower lane",
    );

    t.reorder_track(TrackKind::Video, upper, 0).unwrap();
    let project = dir.path().join("v4 gap demo.kadrs");
    t.save(&project).unwrap();
    let version: Value = serde_json::from_slice(&fs::read(&project).unwrap()).unwrap();
    assert_eq!(version["version"], 10);
    let t = Timeline::load(&project).unwrap();
    let after = dir.path().join("after reorder.mp4");
    let video = rendered(&tools, &t, &after);
    assert_eq!(
        video.len(),
        89 * FRAME_LEN,
        "late external audio extends output by 150 ms"
    );
    for (frame, expected, description) in [
        (0, BLACK, "leading black"),
        (9, BLACK, "final leading frame"),
        (10, RED, "first red frame"),
        (29, RED, "final red frame"),
        (30, BLACK, "black after red"),
        (31, BLACK, "before independent overlay"),
        (32, LIME, "first overlay frame after reordering"),
        (37, LIME, "last overlay frame after reordering"),
        (38, BLACK, "overlay ends before base gap"),
        (47, BLACK, "last frame before moved clip"),
        (48, BLUE, "first frame of moved blue clip"),
        (67, BLUE, "last frame of moved blue clip"),
        (68, BLACK, "black after moved clip"),
        (75, BLACK, "black immediately before unchanged successor"),
        (76, CYAN, "unchanged successor start"),
        (85, CYAN, "unchanged successor end"),
        (86, BLACK, "audio tail begins over black"),
        (88, BLACK, "last tail frame is black"),
    ] {
        color(rgb(&video, frame, 91, 62), expected, 24, description);
    }
    color(
        rgb(&video, 35, 270, 155),
        BLACK,
        24,
        "no fill outside overlay in gap",
    );

    let samples = audio(&tools, &after);
    assert!(samples.len().abs_diff(4450 * RATE / 1000) <= 1024);
    assert!(
        band(&samples, 110, 380, 480.0) < 0.002,
        "first source leaks into leading gap"
    );
    assert!(
        band(&samples, 640, 1110, 480.0) > 0.016,
        "first source audio missing"
    );
    assert!(
        band(&samples, 1550, 1670, 480.0) < 0.002,
        "first source leaks into interior gap"
    );
    assert!(
        band(&samples, 1900, 2110, 1240.0) > 0.016,
        "independent cue missing over black frames"
    );
    assert!(
        band(&samples, 1980, 2170, 720.0) < 0.002,
        "moved source starts too early"
    );
    assert!(
        band(&samples, 2550, 3070, 720.0) > 0.016,
        "moved source lost its audio"
    );
    assert!(
        band(&samples, 3280, 3380, 720.0) > 0.012 && band(&samples, 3280, 3380, 960.0) > 0.012,
        "late external cue and moved source should overlap"
    );
    assert!(
        band(&samples, 3480, 3710, 720.0) < 0.002,
        "moved source leaks after its out point"
    );
    assert!(
        band(&samples, 3480, 3710, 960.0) > 0.016,
        "late external cue missing over gap"
    );
    assert!(
        band(&samples, 4320, 4420, 960.0) > 0.016,
        "black tail should retain late audio"
    );
}

#[test]
fn transform_keys_hold_then_scale_rotate_and_crop_an_asymmetric_overlay_in_place() {
    let _guard = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let tools =
        MediaTools::discover().expect("install FFmpeg and ffprobe for render integration tests");
    let dir = TempDir::new().unwrap();
    let blue = dir.path().join("blue base.mkv");
    let quad = dir.path().join("four quadrant overlay.mkv");
    video_fixture(&tools, &blue, "color=blue:s=320x180:r=20:d=4", None);
    video_fixture(
        &tools,
        &quad,
        concat!(
            "color=black:s=160x90:r=20:d=4,",
            "drawbox=x=0:y=0:w=80:h=44:c=red:t=fill,",
            "drawbox=x=80:y=0:w=80:h=44:c=yellow:t=fill,",
            "drawbox=x=0:y=44:w=80:h=46:c=lime:t=fill,",
            "drawbox=x=80:y=44:w=80:h=46:c=cyan:t=fill",
        ),
        None,
    );
    let mut t = canvas();
    t.append_video(tools.probe(&blue).unwrap()).unwrap();
    let lane = t
        .add_track(TrackKind::Video, "Transform marker".into())
        .unwrap();
    let id = overlay(&mut t, &tools, &quad, lane, 500, 250, 3250, 0.25, 0.25);
    t.transform_fx.insert(
        id,
        TransformFx {
            keys: vec![
                TransformKey {
                    at_ms: 0,
                    scale: 1.0,
                    rotation_deg: 0.0,
                    crop: Crop::default(),
                    ease: Ease::Hold,
                },
                TransformKey {
                    at_ms: 700,
                    scale: 0.5,
                    rotation_deg: 0.0,
                    crop: Crop::default(),
                    ease: Ease::Linear,
                },
                TransformKey {
                    at_ms: 1500,
                    scale: 1.0,
                    rotation_deg: 90.0,
                    crop: Crop {
                        left: 0.5,
                        top: 0.0,
                        right: 0.0,
                        bottom: 0.0,
                    },
                    ease: Ease::Linear,
                },
            ],
        },
    );
    let project = dir.path().join("v4 transform.kadrs");
    t.save(&project).unwrap();
    let t = Timeline::load(&project).unwrap();
    assert_eq!(t.transform_fx[&id].keys.len(), 3);
    assert_eq!(t.transform_fx[&id].keys[2].rotation_deg, 90.0);
    let out = dir.path().join("asymmetric motion.mp4");
    let video = rendered(&tools, &t, &out);
    assert_eq!(video.len(), 80 * FRAME_LEN);
    color(rgb(&video, 9, 109, 60), BLUE, 20, "overlay has not started");

    // Center remains (160,90); before the second key, Hold keeps original size.
    for frame in [10, 18, 23] {
        color(
            rgb(&video, frame, 109, 60),
            RED,
            23,
            "original red quadrant/Hold",
        );
        color(
            rgb(&video, frame, 209, 60),
            YELLOW,
            23,
            "original yellow quadrant/Hold",
        );
        color(
            rgb(&video, frame, 109, 119),
            LIME,
            23,
            "original green quadrant/Hold",
        );
        color(
            rgb(&video, frame, 209, 119),
            CYAN,
            23,
            "original cyan quadrant/Hold",
        );
    }
    // Local 700ms (1200ms global = frame 24) shrinks about the same center.
    for (x, y, expected) in [
        (137, 77, RED),
        (183, 77, YELLOW),
        (137, 102, LIME),
        (183, 102, CYAN),
    ] {
        color(
            rgb(&video, 24, x, y),
            expected,
            24,
            "scale 0.5 retains the four quadrants at the center",
        );
    }
    color(
        rgb(&video, 24, 109, 77),
        BLUE,
        24,
        "scale 0.5 reveals former left extent",
    );
    color(
        rgb(&video, 24, 209, 104),
        BLUE,
        24,
        "scale 0.5 reveals former right extent",
    );

    // Local 1100ms is between the second and third keys. Projected points
    // are 0.75x scale and +45deg; the crop has removed the source's left 25%.
    color(
        rgb(&video, 32, 197, 101),
        YELLOW,
        28,
        "interpolated rotation/scale moves source upper right",
    );
    color(
        rgb(&video, 32, 163, 67),
        RED,
        28,
        "interpolated crop retains a red strip",
    );
    color(
        rgb(&video, 32, 143, 49),
        BLUE,
        28,
        "interpolated crop clears source left quarter",
    );

    // At local 1500ms, positive rotation is clockwise. The right half of the source
    // becomes the lower half of the transformed image without recentering the crop.
    for frame in [40, 56, 69] {
        color(
            rgb(&video, frame, 136, 121),
            CYAN,
            27,
            "rotated lower-left retains source cyan",
        );
        color(
            rgb(&video, frame, 184, 121),
            YELLOW,
            27,
            "rotated lower-right retains source yellow",
        );
        color(
            rgb(&video, frame, 136, 58),
            BLUE,
            26,
            "crop removed upper-left red/green",
        );
        color(
            rgb(&video, frame, 184, 58),
            BLUE,
            26,
            "crop removed upper-right red/green",
        );
        color(
            rgb(&video, frame, 105, 121),
            BLUE,
            26,
            "rotated width follows portrait extent",
        );
        color(
            rgb(&video, frame, 212, 121),
            BLUE,
            26,
            "rotated width follows portrait extent",
        );
    }
    color(
        rgb(&video, 70, 136, 121),
        BLUE,
        20,
        "transform stops at overlay's exclusive end",
    );
}
