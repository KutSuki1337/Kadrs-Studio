//! CPU end-to-end checks for dynamic lanes, keyframed alpha/position, and masks.
//! Requires the same FFmpeg executable/codecs as export. All sources are synthetic.

use kadrs::{
    compose::render,
    effects::{Ease, Keyframe, Mask, MaskShape, VisualFx},
    media::MediaTools,
    timeline::{AudioClip, Overlay, Timeline, TrackKind},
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
const RED: [u8; 3] = [255, 0, 0];
const BLUE: [u8; 3] = [0, 0, 255];
const YELLOW: [u8; 3] = [255, 255, 0];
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

fn solid(tools: &MediaTools, path: &Path, color: &str, width: u32, height: u32, duration: u32) {
    let filter = format!("color={color}:s={width}x{height}:r={FPS}:d={duration}");
    run(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            &filter,
            "-an",
            "-c:v",
            "ffv1",
            "-threads:v",
            "1",
        ])
        .arg(path));
}

fn tone(tools: &MediaTools, path: &Path, frequency: u32) {
    let filter = format!("sine=frequency={frequency}:sample_rate={RATE}:duration=3");
    run(ffmpeg(tools)
        .args(["-f", "lavfi", "-i", &filter, "-c:a", "pcm_s16le"])
        .arg(path));
}

fn timeline(tools: &MediaTools, base: &Path) -> Timeline {
    let mut t = Timeline::default();
    t.base.width = W as u32;
    t.base.height = H as u32;
    t.base.fps = FPS;
    t.base.append(tools.probe(base).unwrap()).unwrap();
    t
}

fn overlay(
    t: &mut Timeline,
    tools: &MediaTools,
    source: &Path,
    track: u8,
    start_ms: u64,
    in_ms: u64,
    out_ms: u64,
    width: f32,
) -> u64 {
    let id = t.fresh_id().unwrap();
    t.overlays.push(Overlay {
        id,
        media: tools.probe(source).unwrap(),
        in_ms,
        out_ms,
        start_ms,
        x: 0.0,
        y: 0.0,
        width,
        opacity: 1.0,
    });
    t.set_overlay_track(id, track).unwrap();
    id
}

fn rendered(tools: &MediaTools, timeline: &Timeline, path: &Path) -> Vec<u8> {
    let mut progress = Vec::new();
    timeline.validate().unwrap();
    render(tools, timeline, path, |p| progress.push(p))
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
    let offset = frame * FRAME_LEN + 3 * (y * W + x);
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
fn masked_overlay_moves_and_fades_on_trimmed_clip_local_keys() {
    let _guard = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let tools =
        MediaTools::discover().expect("install FFmpeg and ffprobe for render integration tests");
    let dir = TempDir::new().unwrap();
    let blue = dir.path().join("blue base.mkv");
    let red = dir.path().join("красный overlay.mkv");
    solid(&tools, &blue, "blue", W as u32, H as u32, 4);
    solid(&tools, &red, "red", 160, 90, 3);

    let mut t = timeline(&tools, &blue);
    let track = t.add_track(TrackKind::Video, "Animation".into()).unwrap();
    // Start = 600 ms, timeline end = 3000 ms; media begins at 400 ms.
    // Key zero must correspond to timeline 600 ms, not to source timestamp zero.
    let id = overlay(&mut t, &tools, &red, track, 600, 400, 2800, 0.40);
    t.visual_fx.insert(
        id,
        VisualFx {
            keys: vec![
                Keyframe {
                    at_ms: 0,
                    x: 0.10,
                    y: 0.12,
                    opacity: 1.0,
                    ease: Ease::Linear,
                },
                Keyframe {
                    at_ms: 1600,
                    x: 0.50,
                    y: 0.45,
                    opacity: 0.40,
                    ease: Ease::Linear,
                },
            ],
            mask: Some(Mask {
                shape: MaskShape::Ellipse,
                center_x: 0.50,
                center_y: 0.50,
                width: 0.75,
                height: 0.70,
                feather: 0.20,
                invert: false,
            }),
        },
    );
    let saved = dir.path().join("animated ellipse.kadrs");
    t.save(&saved).unwrap();
    let doc: Value = serde_json::from_slice(&fs::read(&saved).unwrap()).unwrap();
    assert_eq!(doc["version"], 10);
    let t = Timeline::load(&saved).unwrap();
    assert_eq!(t.overlay_tracks[&id], track);
    let fx = &t.visual_fx[&id];
    assert_eq!(fx.keys.len(), 2);
    assert_eq!(fx.keys[1].at_ms, 1600);
    assert!(fx.mask.is_some());

    let out = dir.path().join("ellipse motion.mp4");
    let video = rendered(&tools, &t, &out);
    assert_eq!(video.len(), 80 * FRAME_LEN, "four seconds at 20 FPS");

    color(
        rgb(&video, 11, 96, 58),
        BLUE,
        16,
        "overlay absent immediately before start",
    );
    // 128x72 overlay starts at (32,22), so its mask center is (96,58).
    color(
        rgb(&video, 12, 96, 58),
        RED,
        23,
        "first key uses clip-local zero",
    );
    color(
        rgb(&video, 12, 63, 39),
        BLUE,
        24,
        "ellipse rejects an interior rectangle corner",
    );
    color(
        rgb(&video, 12, 144, 58),
        BLUE,
        26,
        "outside ellipse radius is transparent",
    );
    let partial = (115..145)
        .map(|x| rgb(&video, 12, x, 58))
        .filter(|&[r, g, b]| (33..223).contains(&r) && g < 45 && (26..223).contains(&b))
        .count();
    assert!(
        partial >= 3,
        "ellipse edge should have a feather ramp, found {partial} partially blended pixels"
    );

    // Midpoint local=800ms -> x=.30, y=.285, alpha=.70 -> center (160,87).
    color(
        rgb(&video, 28, 160, 87),
        [178, 0, 77],
        33,
        "position and opacity interpolate",
    );
    color(
        rgb(&video, 28, 96, 58),
        BLUE,
        24,
        "old mask position is empty",
    );
    color(
        rgb(&video, 28, 160, 53),
        BLUE,
        24,
        "animated y clips original vertical extent",
    );

    // Last key persists through the end of the composite layer.
    color(
        rgb(&video, 44, 224, 117),
        [102, 0, 153],
        27,
        "last key reaches target alpha/position",
    );
    color(
        rgb(&video, 56, 224, 117),
        [102, 0, 153],
        27,
        "last key persists",
    );
    color(
        rgb(&video, 56, 160, 87),
        BLUE,
        25,
        "overlay no longer occupies midpoint",
    );
    color(
        rgb(&video, 60, 224, 117),
        BLUE,
        25,
        "overlay out point is exclusive",
    );
}

#[test]
fn v2_overlay_migrates_and_dynamic_lane_order_visibility_and_mute_affect_output() {
    let _guard = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let tools =
        MediaTools::discover().expect("install FFmpeg and ffprobe for render integration tests");
    let dir = TempDir::new().unwrap();
    let blue = dir.path().join("blue.mkv");
    let red = dir.path().join("red.mkv");
    let yellow = dir.path().join("yellow.mkv");
    let cyan = dir.path().join("cyan.mkv");
    for (path, col) in [
        (&blue, "blue"),
        (&red, "red"),
        (&yellow, "yellow"),
        (&cyan, "cyan"),
    ] {
        solid(&tools, path, col, W as u32, H as u32, 3);
    }
    let low = dir.path().join("soft-480.wav");
    let hidden = dir.path().join("muted-960.wav");
    tone(&tools, &low, 480);
    tone(&tools, &hidden, 960);

    let t = timeline(&tools, &blue);
    let old_overlay = Overlay {
        id: 2,
        media: tools.probe(&red).unwrap(),
        in_ms: 0,
        out_ms: 3000,
        start_ms: 0,
        x: 0.0,
        y: 0.0,
        width: 1.0,
        opacity: 1.0,
    };
    let old = dir.path().join("version-two.kadrs");
    let mut v2 = json!({
        "version": 2,
        "timeline": { "base": t.base, "transitions": [], "audio": [], "overlays": [old_overlay], "titles": [] }
    });
    v2["timeline"]["base"]["clips"][0]["media"]["path"] = json!("blue.mkv");
    v2["timeline"]["overlays"][0]["media"]["path"] = json!("red.mkv");
    fs::write(&old, serde_json::to_vec_pretty(&v2).unwrap()).unwrap();

    let mut t = Timeline::load(&old).expect("migrate real version-two JSON");
    assert_eq!(t.overlays[0].id, 2);
    assert!(
        t.overlays[0].media.path.ends_with("red.mkv") && t.overlays[0].media.path.is_absolute()
    );
    assert!(t.visual_fx.is_empty());
    assert_eq!(t.video_tracks.len(), 1);
    assert_eq!(t.audio_tracks.len(), 2);
    let lower_track = t.add_track(TrackKind::Video, "Under".into()).unwrap();
    let upper_track = t
        .add_track(TrackKind::Video, "Inverted rectangle".into())
        .unwrap();
    let hidden_track = t.add_track(TrackKind::Video, "Hidden cyan".into()).unwrap();
    let audible = t.add_track(TrackKind::Audio, "480Hz bed".into()).unwrap();
    let muted = t.add_track(TrackKind::Audio, "Muted 960Hz".into()).unwrap();

    // Insert the top item first in storage, then keep the migrated item last.
    // Output must respect lane stacking, not chronological vector insertion.
    let upper = overlay(&mut t, &tools, &yellow, upper_track, 0, 0, 3000, 1.0);
    overlay(&mut t, &tools, &cyan, hidden_track, 0, 0, 3000, 1.0);
    t.set_overlay_track(2, lower_track).unwrap();
    let old_lower = t.overlays.remove(0);
    t.overlays.push(old_lower);
    t.set_track_enabled(TrackKind::Video, hidden_track, false)
        .unwrap();
    t.visual_fx.insert(
        upper,
        VisualFx {
            keys: Vec::new(),
            mask: Some(Mask {
                shape: MaskShape::Rectangle,
                center_x: 0.5,
                center_y: 0.5,
                width: 0.5,
                height: 0.5,
                feather: 0.0,
                invert: true,
            }),
        },
    );
    for (source, track, start_ms, out_ms) in [(&low, audible, 500, 1400), (&hidden, muted, 0, 3000)]
    {
        let id = t.fresh_id().unwrap();
        let (path, source_duration_ms) = tools.probe_audio(source).unwrap();
        t.audio.push(AudioClip {
            id,
            path,
            source_duration_ms,
            in_ms: 0,
            out_ms,
            start_ms,
            gain: 1.0,
            track,
        });
    }
    t.set_track_enabled(TrackKind::Audio, muted, false).unwrap();
    let saved = dir.path().join("dynamic tracks.kadrs");
    t.save(&saved).unwrap();
    let t = Timeline::load(&saved).unwrap();
    assert_eq!(t.video_tracks.len(), 4);
    assert_eq!(t.audio_tracks.len(), 4);
    assert_eq!(t.overlay_tracks[&upper], upper_track);
    assert_eq!(t.overlay_tracks[&2], lower_track);

    let out = dir.path().join("stacked inverted mask.mp4");
    let video = rendered(&tools, &t, &out);
    assert_eq!(video.len(), 60 * FRAME_LEN);
    for f in [0, 20, 59] {
        color(
            rgb(&video, f, 160, 90),
            RED,
            24,
            "inverted rectangle reveals lower red at center",
        );
        color(
            rgb(&video, f, 70, 90),
            YELLOW,
            24,
            "upper yellow wins outside the rectangular hole",
        );
        color(
            rgb(&video, f, 160, 28),
            YELLOW,
            24,
            "masked area preserves upper content on top edge",
        );
        color(
            rgb(&video, f, 95, 55),
            RED,
            24,
            "rectangle reveals corner within hole, unlike ellipse",
        );
    }
    let samples = audio(&tools, &out);
    assert!(
        samples.len().abs_diff(3 * RATE) <= 1024,
        "decoded length {}",
        samples.len()
    );
    assert!(
        band(&samples, 620, 920, 480.0) > 0.020,
        "new enabled audio track not audible"
    );
    assert!(
        band(&samples, 620, 920, 960.0) < 0.002,
        "muted tone leaks into active track"
    );
    assert!(
        band(&samples, 110, 410, 960.0) < 0.002,
        "muted audio leaks before active sound"
    );
    assert!(
        band(&samples, 110, 410, 480.0) < 0.002,
        "enabled audio starts too early"
    );
    assert!(
        band(&samples, 2100, 2400, 480.0) < 0.002,
        "enabled audio ends too late"
    );
}
