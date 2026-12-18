//! Independent, decoded evidence for V1 Motion Blur.
//! FFmpeg encodes/decodes sharp synthetic sources, but the exposure reference
//! integrates a known moving scene at 256 subframe poses without optical flow.

use kadrs::{
    compose::render,
    media::MediaTools,
    motion_blur::{BlurQuality, MotionBlur},
    retime::Retime,
    timeline::Timeline,
};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    fs,
    io::{BufWriter, Write},
    path::Path,
    process::{Command, Output},
    sync::Mutex,
};
use tempfile::TempDir;

const W: usize = 192;
const H: usize = 108;
const FPS: usize = 20;
const FRAME_LEN: usize = W * H * 3;
const TARGET_X: f64 = 20.0;
const TARGET_Y: f64 = 42.0;
const TARGET_W: f64 = 40.0;
const TARGET_H: f64 = 34.0;
const DARK: u8 = 28;
const LIGHT: u8 = 224;
static SERIAL: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy)]
struct Motion {
    dx: f64,
    dy: f64,
    occluder: bool,
}

impl Motion {
    fn left(self, pose: f64) -> f64 {
        TARGET_X + self.dx * pose
    }
    fn top(self, pose: f64) -> f64 {
        TARGET_Y + self.dy * pose
    }
}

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

fn pattern(x: usize, y: usize) -> u8 {
    // Uneven tiles promote identifiable block matches; stationary calibration
    // and the target's flat upper stripe use different spatial patterns.
    let m = ((x * 53 + y * 97 + x * y * 31 + (x ^ y) * 11) % 161) as u8;
    80 + m
}

fn gray_scene(motion: Motion, pose: f64, x: usize, y: usize) -> u8 {
    let at_x = x as f64 + 0.5 - motion.left(pose);
    let at_y = y as f64 + 0.5 - motion.top(pose);
    if motion.occluder && (113..125).contains(&x) && (38..83).contains(&y) {
        return 81 + ((x + y * 3) % 27) as u8;
    }
    if (0.0..TARGET_W).contains(&at_x) && (0.0..TARGET_H).contains(&at_y) {
        return if at_y < 11.0 {
            LIGHT
        } else {
            pattern(at_x as usize / 4, at_y as usize / 4)
        };
    }
    if (134..176).contains(&x) && (10..29).contains(&y) {
        return pattern(x / 4 + 8, y / 4);
    }
    DARK
}

fn write_rgb(
    tools: &MediaTools,
    path: &Path,
    count: usize,
    mut pixel: impl FnMut(usize, usize, usize) -> [u8; 3],
    tone: bool,
) {
    let raw = path.with_extension("rgb");
    {
        let mut writer = BufWriter::new(fs::File::create(&raw).unwrap());
        for frame in 0..count {
            for y in 0..H {
                for x in 0..W {
                    writer.write_all(&pixel(frame, x, y)).unwrap();
                }
            }
        }
        writer.flush().unwrap();
    }
    let size = format!("{W}x{H}");
    let rate = FPS.to_string();
    let mut cmd = ffmpeg(tools);
    cmd.args([
        "-f",
        "rawvideo",
        "-pixel_format",
        "rgb24",
        "-video_size",
        &size,
        "-framerate",
        &rate,
        "-i",
    ])
    .arg(&raw);
    if tone {
        let sine = format!(
            "sine=frequency=440:sample_rate=48000:duration={:.6}",
            count as f64 / FPS as f64
        );
        cmd.args(["-f", "lavfi", "-i", &sine, "-c:a", "pcm_s16le"]);
    } else {
        cmd.arg("-an");
    }
    run(cmd
        .args(["-c:v", "ffv1", "-threads:v", "1", "-pix_fmt", "bgr0"])
        .arg(path));
}

fn canvas() -> Timeline {
    let mut t = Timeline::default();
    t.base.width = W as u32;
    t.base.height = H as u32;
    t.base.fps = FPS as u32;
    t
}

fn settings(amount: u16, shutter_degrees: u16) -> MotionBlur {
    MotionBlur {
        amount,
        shutter_degrees,
        quality: BlurQuality::High,
    }
}

fn render_rgb(tools: &MediaTools, t: &Timeline, path: &Path) -> Vec<u8> {
    let mut progress = Vec::new();
    render(tools, t, path, |p| progress.push(p))
        .unwrap_or_else(|err| panic!("render {} failed: {err:#}", path.display()));
    assert!(progress
        .iter()
        .all(|p| p.is_finite() && (0.0..=1.0).contains(p)));
    assert!(progress.windows(2).all(|p| p[0] <= p[1]));
    assert_eq!(progress.last().copied(), Some(1.0));
    let bytes = run(ffmpeg(tools).args(["-threads", "1", "-i"]).arg(path).args([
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
    assert_eq!(bytes.len() % FRAME_LEN, 0);
    bytes
}

fn rgb(pic: &[u8], frame: usize, x: usize, y: usize) -> [u8; 3] {
    assert!(x < W && y < H);
    let i = frame * FRAME_LEN + 3 * (y * W + x);
    pic[i..i + 3].try_into().unwrap()
}

fn gray(pic: &[u8], frame: usize, x: usize, y: usize) -> f64 {
    let [r, g, b] = rgb(pic, frame, x, y);
    (f64::from(r) + f64::from(g) + f64::from(b)) / 3.0
}

fn frame_mae(a: &[u8], b: &[u8], frame: usize) -> f64 {
    let range = frame * FRAME_LEN..(frame + 1) * FRAME_LEN;
    a[range.clone()]
        .iter()
        .zip(&b[range])
        .map(|(x, y)| f64::from(x.abs_diff(*y)))
        .sum::<f64>()
        / FRAME_LEN as f64
}

fn static_patch_mae(clean: &[u8], rendered: &[u8], n: usize) -> f64 {
    let patch = (11..28).flat_map(|y| (137..174).map(move |x| (x, y)));
    patch
        .map(|(x, y)| (gray(clean, n, x, y) - gray(rendered, n, x, y)).abs())
        .sum::<f64>()
        / (17.0 * 37.0)
}

fn exposure(motion: Motion, pose: f64, x: usize, y: usize, shutter: f64) -> f64 {
    const SAMPLES: usize = 256;
    (0..SAMPLES)
        .map(|i| {
            let ago = shutter * (i as f64 + 0.5) / SAMPLES as f64;
            f64::from(gray_scene(motion, pose - ago, x, y))
        })
        .sum::<f64>()
        / SAMPLES as f64
}

fn front_stripe_profile(pic: &[u8], frame: usize, motion: Motion) -> Vec<f64> {
    let left = motion.left(frame as f64).round() as usize;
    let y = motion.top(frame as f64).round() as usize;
    (left.saturating_sub(13)..left + 4)
        .map(|x| (y + 5..y + 9).map(|y| gray(pic, frame, x, y)).sum::<f64>() / 4.0)
        .collect()
}

fn partial_bins(profile: &[f64]) -> (usize, usize) {
    let partial: Vec<_> = profile
        .iter()
        .copied()
        .filter(|&v| (51.0..201.0).contains(&v))
        .collect();
    let levels: BTreeSet<_> = partial.iter().map(|&v| (v / 13.0).round() as i32).collect();
    (partial.len(), levels.len())
}

fn stripe_reference_mae(pic: &[u8], frame: usize, motion: Motion, shutter: f64) -> f64 {
    let left = motion.left(frame as f64).round() as usize;
    let right = left + TARGET_W as usize;
    let y = motion.top(frame as f64).round() as usize;
    let points = (left - 10..left + 3)
        .chain(right - 10..right + 3)
        .flat_map(|x| (y + 5..y + 9).map(move |y| (x, y)));
    points
        .map(|(x, y)| {
            (exposure(motion, frame as f64, x, y, shutter) - gray(pic, frame, x, y)).abs()
        })
        .sum::<f64>()
        / (26.0 * 4.0)
}

#[test]
fn vector_blur_closer_to_true_causal_exposure_than_sharp_and_scales_with_shutter() {
    let _guard = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let tools =
        MediaTools::discover().expect("install FFmpeg and ffprobe for render integration tests");
    let dir = TempDir::new().unwrap();
    let source = dir.path().join("textured lateral target.mkv");
    let motion = Motion {
        dx: 8.0,
        dy: 0.0,
        occluder: false,
    };
    write_rgb(
        &tools,
        &source,
        15,
        |n, x, y| [gray_scene(motion, n as f64, x, y); 3],
        false,
    );

    let mut t = canvas();
    let id = t.append_video(tools.probe(&source).unwrap()).unwrap();
    // v6 projects did not carry Motion Blur settings; explicit zero stays off.
    let old = dir.path().join("legacy v6.kadrs");
    fs::write(
        &old,
        serde_json::to_vec_pretty(&json!({"version":6,"timeline":{"base":t.base}})).unwrap(),
    )
    .unwrap();
    let mut t = Timeline::load(&old).unwrap();
    assert!(t.motion_blur(id).is_none());
    let clean = render_rgb(&tools, &t, &dir.path().join("clean.mp4"));
    t.set_motion_blur(id, Some(settings(0, 360))).unwrap();
    let zero = render_rgb(&tools, &t, &dir.path().join("zero.mp4"));
    assert_eq!(zero.len(), clean.len());
    for n in [0, 8, 11, 14] {
        assert!(
            frame_mae(&clean, &zero, n) < 1.5,
            "amount zero changes frame {n}"
        );
    }

    t.set_motion_blur(id, Some(settings(100, 90))).unwrap();
    let narrow = render_rgb(&tools, &t, &dir.path().join("quarter shutter.mp4"));
    t.set_motion_blur(id, Some(settings(100, 360))).unwrap();
    let saved = dir.path().join("vector v7.kadrs");
    t.save(&saved).unwrap();
    let doc: Value = serde_json::from_slice(&fs::read(&saved).unwrap()).unwrap();
    assert_eq!(doc["version"], 10);
    let t = Timeline::load(&saved).unwrap();
    assert_eq!(t.motion_blur(id), Some(&settings(100, 360)));
    let wide = render_rgb(&tools, &t, &dir.path().join("full shutter.mp4"));
    assert_eq!(wide.len(), 15 * FRAME_LEN);
    assert_eq!(narrow.len(), wide.len());
    assert!(
        frame_mae(&clean, &wide, 0) < 3.5,
        "first frame should lack history"
    );

    let mut wider_count = 0;
    let mut nonblend_count = 0;
    let mut reference_off = 0.;
    let mut reference_on = 0.;
    for f in [6, 8, 10] {
        let narrow_profile = front_stripe_profile(&narrow, f, motion);
        let wide_profile = front_stripe_profile(&wide, f, motion);
        let (part_narrow, _) = partial_bins(&narrow_profile);
        let (part_wide, bins) = partial_bins(&wide_profile);
        let left = motion.left(f as f64).round() as usize;
        let y = motion.top(f as f64).round() as usize;
        let ahead = gray(&wide, f, left + TARGET_W as usize + 4, y + 6);
        assert!(
            ahead < f64::from(DARK) + 12.0,
            "blur should trail rather than add forward ghosting (pixel {ahead})"
        );
        let off = stripe_reference_mae(&clean, f, motion, 1.0);
        let on = stripe_reference_mae(&wide, f, motion, 1.0);
        reference_off += off;
        reference_on += on;
        wider_count += usize::from(part_wide >= part_narrow + 2);
        // A two-frame average makes one dominant intermediate level; several
        // separated bands along one flat stripe show spatial exposure sampling.
        nonblend_count += usize::from(part_wide >= 4 && bins >= 3);
        assert!(
            static_patch_mae(&clean, &wide, f) < 3.0,
            "stationary calibration is blurred"
        );
        eprintln!("frame {f}: 90° partial pixels {part_narrow}, 360° {part_wide} ({bins} separated intensity levels), exposure-ref MAE {off:.2} sharp → {on:.2} vector; wide profile {wide_profile:.0?}");
    }
    assert!(
        wider_count >= 2,
        "wider shutter did not measurably expand the causal path"
    );
    assert!(
        nonblend_count >= 2,
        "no distinct intermediate spatial samples along the motion path"
    );
    assert!(reference_on < reference_off*0.95,
        "moving edges not closer to physical causal exposure: accumulated MAE {reference_off:.2} sharp vs {reference_on:.2} vector");
}

fn scene_color(n: usize, x: usize, y: usize, palette: usize, moving: bool) -> [u8; 3] {
    let offset = if moving { (n * 7) as f64 } else { 0.0 };
    let (left, top) = if palette == 2 {
        (48.0 + offset, 56.0)
    } else {
        (22.0 + offset, 30.0)
    };
    let xx = x as f64 - left;
    let yy = y as f64 - top;
    let object = (0.0..28.0).contains(&xx) && (0.0..26.0).contains(&yy);
    let p = if object {
        35 + pattern(xx as usize / 3, yy as usize / 4) / 2
    } else {
        5 + ((x * 13 + y * 7 + (palette + 3) * x * y) % 35) as u8
    };
    match palette {
        0 => [130 + p / 2, 18 + p / 12, 24 + p / 15],
        1 => [22 + p / 12, 116 + p / 2, 24 + p / 15],
        _ => [20 + p / 16, 20 + p / 9, 133 + p / 2],
    }
}

fn mono(tools: &MediaTools, path: &Path) -> Vec<f32> {
    let bytes = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map", "0:a:0", "-vn", "-ac", "1", "-ar", "48000", "-f", "f32le", "pipe:1",
    ]))
    .stdout;
    assert_eq!(bytes.len() % 4, 0);
    bytes
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
        .collect()
}

fn band(samples: &[f32], start: usize, end: usize, hz: f64) -> f64 {
    let samples = &samples[start * 48..end * 48];
    let radians = std::f64::consts::TAU * hz / 48000.0;
    let (a, b) = samples
        .iter()
        .enumerate()
        .fold((0., 0.), |(a, b), (i, &x)| {
            let (s, c) = (i as f64 * radians).sin_cos();
            (a + f64::from(x) * s, b + f64::from(x) * c)
        });
    a.hypot(b) / samples.len() as f64
}

#[test]
fn vector_history_stops_at_clip_and_literal_scene_cuts_without_touching_audio() {
    let _guard = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let tools =
        MediaTools::discover().expect("install FFmpeg and ffprobe for render integration tests");
    let dir = TempDir::new().unwrap();
    let a = dir.path().join("red first.mkv");
    let b = dir.path().join("green then hard blue cut.mkv");
    let c = dir.path().join("static blue.mkv");
    write_rgb(
        &tools,
        &a,
        16,
        |n, x, y| scene_color(n, x, y, 0, true),
        true,
    );
    write_rgb(
        &tools,
        &b,
        16,
        |n, x, y| {
            if n < 8 {
                scene_color(n, x, y, 1, true)
            } else {
                scene_color(n - 8, x, y, 2, true)
            }
        },
        false,
    );
    write_rgb(
        &tools,
        &c,
        8,
        |n, x, y| scene_color(n, x, y, 2, false),
        false,
    );
    let mut t = canvas();
    let a = t.append_video(tools.probe(&a).unwrap()).unwrap();
    let b = t.append_video(tools.probe(&b).unwrap()).unwrap();
    let c = t.append_video(tools.probe(&c).unwrap()).unwrap();
    t.set_primary_retime(a, Retime::Forward { speed: 2.0 })
        .unwrap();
    let off_path = dir.path().join("cuts off.mp4");
    let clean = render_rgb(&tools, &t, &off_path);
    for id in [a, b, c] {
        t.set_motion_blur(id, Some(settings(100, 360))).unwrap();
    }
    let on_path = dir.path().join("cuts on.mp4");
    let output = render_rgb(&tools, &t, &on_path);
    assert_eq!(output.len(), 32 * FRAME_LEN);
    assert_eq!(output.len(), clean.len());
    for (f, desc) in [
        (0, "first frame"),
        (8, "direct cut"),
        (16, "internal hard cut"),
        (24, "next clip"),
        (27, "static interior"),
        (31, "static end"),
    ] {
        let error = frame_mae(&clean, &output, f);
        eprintln!("{desc}: mean absolute RGB change {error:.3}");
        assert!(
            error < 4.0,
            "{desc} differs from a clean frame by {error:.3} (history not reset?)"
        );
    }
    for (frame, prior_channel, desc) in [
        (8, 0, "red before green boundary"),
        (16, 1, "green before blue internal cut"),
    ] {
        let ghosts = (0..H)
            .flat_map(|y| (0..W).map(move |x| (x, y)))
            .filter(|&(x, y)| rgb(&output, frame, x, y)[prior_channel] > 75)
            .count();
        assert_eq!(ghosts, 0, "{desc}: {ghosts} ghost pixels");
    }

    let off_audio = mono(&tools, &off_path);
    let on_audio = mono(&tools, &on_path);
    assert_eq!(on_audio.len(), off_audio.len());
    let pitch = band(&on_audio, 105, 295, 440.0);
    let baseline = band(&off_audio, 105, 295, 440.0);
    assert!(
        pitch > 0.015 && (pitch - baseline).abs() < 0.004,
        "vector effect altered original tempo-adjusted sound: {baseline:.4} versus {pitch:.4}"
    );
    assert!(
        band(&on_audio, 105, 295, 880.0) < 0.004,
        "2x playback must retain pitch"
    );
    assert!(
        band(&on_audio, 565, 800, 440.0) < 0.004,
        "first clip's sound leaked after the cut"
    );
}

#[test]
fn record_vertical_diagonal_fast_and_occlusion_against_independent_exposures() {
    let _guard = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let tools =
        MediaTools::discover().expect("install FFmpeg and ffprobe for render integration tests");
    let dir = TempDir::new().unwrap();
    for (label, motion, test_frame, count) in [
        (
            "vertical",
            Motion {
                dx: 0.0,
                dy: 5.0,
                occluder: false,
            },
            5,
            7,
        ),
        (
            "diagonal",
            Motion {
                dx: 6.0,
                dy: 4.0,
                occluder: false,
            },
            6,
            8,
        ),
        (
            "fast",
            Motion {
                dx: 17.0,
                dy: 0.0,
                occluder: false,
            },
            6,
            8,
        ),
        (
            "occlusion",
            Motion {
                dx: 8.0,
                dy: 0.0,
                occluder: true,
            },
            10,
            14,
        ),
    ] {
        let source = dir.path().join(format!("{label}.mkv"));
        write_rgb(
            &tools,
            &source,
            count,
            |n, x, y| [gray_scene(motion, n as f64, x, y); 3],
            false,
        );
        let mut t = canvas();
        let id = t.append_video(tools.probe(&source).unwrap()).unwrap();
        let clean = render_rgb(&tools, &t, &dir.path().join(format!("{label}-clean.mp4")));
        t.set_motion_blur(
            id,
            Some(MotionBlur {
                amount: 100,
                shutter_degrees: 360,
                quality: BlurQuality::Balanced,
            }),
        )
        .unwrap();
        let output = render_rgb(&tools, &t, &dir.path().join(format!("{label}-blur.mp4")));
        assert_eq!(output.len(), count * FRAME_LEN);
        // Only report stress-case quality; exact occlusions/very fast motion
        // cannot be promised by a spatial estimator using one prior frame.
        let mut error_a = 0.;
        let mut error_b = 0.;
        let mut support = 0;
        for y in 32..H - 1 {
            for x in 5..W - 1 {
                let reference = exposure(motion, test_frame as f64, x, y, 1.0);
                let sharp = gray(&clean, test_frame, x, y);
                let actual = gray(&output, test_frame, x, y);
                if (reference - sharp).abs() > 12.0 {
                    support += 1;
                    error_a += (reference - sharp).abs();
                    error_b += (reference - actual).abs();
                }
            }
        }
        assert!(
            support > 20,
            "fixture {label} has no exposure-sensitive region"
        );
        eprintln!("{label}: compared {support} motion-sensitive pixels; mean luma error to 256-sample exposure sharp {:.2}, vector {:.2}; full-frame change {:.2}",
            error_a/f64::from(support),error_b/f64::from(support),frame_mae(&clean,&output,test_frame));
    }
}
