//! Compat: the v7 clip prepass must survive a v8 seam with a masked V2 layer.
use kadrs::compose::render;
use kadrs::effects::{Mask, MaskShape, VisualFx};
use kadrs::media::MediaTools;
use kadrs::motion_blur::{BlurQuality, MotionBlur};
use kadrs::projection_settings::{ProjectionDirection, ProjectionEase, TransitionProjection};
use kadrs::timeline::{Overlay, Timeline, TransitionKind};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::process::{Command, Output};

const W: usize = 96;
const H: usize = 64;
const RATE: usize = 20;
const FRAME_BYTES: usize = W * H * 3;
const RED: [u8; 3] = [220, 32, 39];
const BLUE: [u8; 3] = [36, 44, 219];
const GREEN: [u8; 3] = [30, 226, 47];

fn run(command: &mut Command) -> Output {
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("start {command:?}: {error}"));
    assert!(
        output.status.success(),
        "{command:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut command = Command::new(tools.ffmpeg());
    command.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-filter_threads",
        "1",
    ]);
    command
}

fn fixture(
    tools: &MediaTools,
    path: &Path,
    frames: usize,
    tone: bool,
    mut pixel: impl FnMut(usize, usize, usize) -> [u8; 3],
) {
    let raw = path.with_extension("rgb");
    {
        let mut writer = BufWriter::new(File::create(&raw).unwrap());
        for frame in 0..frames {
            for y in 0..H {
                for x in 0..W {
                    writer.write_all(&pixel(frame, x, y)).unwrap();
                }
            }
        }
        writer.flush().unwrap();
    }
    let mut command = ffmpeg(tools);
    command
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgb24",
            "-video_size",
            "96x64",
            "-framerate",
            "20",
            "-i",
        ])
        .arg(&raw);
    if tone {
        command.args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=523:sample_rate=48000:duration=1",
            "-c:a",
            "pcm_s16le",
            "-shortest",
        ]);
    } else {
        command.arg("-an");
    }
    run(command
        .args(["-threads:v", "1", "-c:v", "ffv1", "-pix_fmt", "bgr0"])
        .arg(path));
}

fn first_scene(frame: usize, x: usize, y: usize) -> [u8; 3] {
    let left = 4 + 2 * frame;
    if (left..left + 21).contains(&x) && (9..31).contains(&y) {
        let local_x = x - left;
        let luma =
            (55 + (local_x * 53 + y * 97 + local_x * y * 31 + (local_x ^ y) * 11) % 161) as u8;
        [luma; 3]
    } else {
        RED
    }
}

fn output_rgb(tools: &MediaTools, timeline: &Timeline, path: &Path) -> Vec<u8> {
    render(tools, timeline, path, |_| {}).unwrap_or_else(|error| panic!("render: {error:#}"));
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
    let offset = frame * FRAME_BYTES + (y * W + x) * 3;
    video[offset..offset + 3].try_into().unwrap()
}

fn green_dominant(pixel: [u8; 3]) -> bool {
    pixel[1] > 170 && pixel[1].saturating_sub(pixel[0].max(pixel[2])) > 90
}

fn rms(samples: &[f32], from_ms: usize, to_ms: usize) -> f64 {
    let samples = &samples[from_ms * 48..to_ms * 48];
    (samples
        .iter()
        .map(|sample| f64::from(*sample).powi(2))
        .sum::<f64>()
        / samples.len() as f64)
        .sqrt()
}

#[test]
fn old_vector_blur_and_trail_compose_with_3d_seam_beneath_anchored_mask() {
    let tools =
        MediaTools::discover().expect("install FFmpeg and ffprobe for render integration tests");
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("red motion.mkv");
    let following = dir.path().join("blue successor.mkv");
    let overlay_path = dir.path().join("green mask.mkv");
    let output = dir.path().join("projective vector.mp4");
    let trail_only = dir.path().join("projective trail only.mp4");
    fixture(&tools, &first, 20, true, first_scene);
    fixture(&tools, &following, 18, false, |_, _, _| BLUE);
    fixture(&tools, &overlay_path, 4, false, |_, _, _| GREEN);

    let mut timeline = Timeline::default();
    timeline.base.width = W as u32;
    timeline.base.height = H as u32;
    timeline.base.fps = RATE as u32;
    let a = timeline.append_video(tools.probe(&first).unwrap()).unwrap();
    let b = timeline
        .append_video(tools.probe(&following).unwrap())
        .unwrap();
    timeline.base.clips[0].blur_frames = 3;
    timeline
        .set_motion_blur(
            a,
            Some(MotionBlur {
                amount: 100,
                shutter_degrees: 360,
                quality: BlurQuality::Balanced,
            }),
        )
        .unwrap();
    timeline
        .set_transition_with_projection(
            a,
            Some((
                TransitionKind::PerspectiveSwing,
                400,
                TransitionProjection {
                    direction: ProjectionDirection::Left,
                    ease: ProjectionEase::Linear,
                    strength: 80,
                },
            )),
        )
        .unwrap();

    let pip = timeline.fresh_id().unwrap();
    timeline.overlays.push(Overlay {
        id: pip,
        media: tools.probe(&overlay_path).unwrap(),
        in_ms: 0,
        out_ms: 200,
        start_ms: 700,
        x: 0.625,
        y: 0.5,
        width: 0.375,
        opacity: 1.0,
    });
    timeline.visual_fx.insert(
        pip,
        VisualFx {
            keys: Vec::new(),
            mask: Some(Mask {
                shape: MaskShape::Rectangle,
                center_x: 0.5,
                center_y: 0.5,
                width: 0.50,
                height: 0.50,
                feather: 0.0,
                invert: false,
            }),
        },
    );
    timeline.validate().unwrap();
    assert_eq!(timeline.duration_ms(), 1_500);
    assert_eq!(
        timeline
            .video_spans()
            .into_iter()
            .map(|v| (v.start_ms, v.end_ms))
            .collect::<Vec<_>>(),
        vec![(0, 1_000), (600, 1_500)]
    );
    assert!(timeline.motion_blur(b).is_none());
    let frames = output_rgb(&tools, &timeline, &output);
    assert_eq!(frames.len(), 30 * FRAME_BYTES);

    timeline.set_motion_blur(a, None).unwrap();
    assert_eq!(timeline.base.clips[0].blur_frames, 3);
    let reference = output_rgb(&tools, &timeline, &trail_only);
    assert_eq!(reference.len(), frames.len());
    // Outside the seam, toggling vector blur (not Motion Trail) must still
    // change the moving source. No estimate of blur quality is needed here.
    let mut sum = 0_u64;
    let mut channels = 0_u64;
    for frame in 5..10 {
        for y in 9..31 {
            for x in 6..54 {
                for (value, baseline) in rgb(&frames, frame, x, y)
                    .into_iter()
                    .zip(rgb(&reference, frame, x, y))
                {
                    sum += u64::from(value.abs_diff(baseline));
                    channels += 1;
                }
            }
        }
    }
    let change = sum as f64 / channels as f64;
    assert!(
        change > 0.6,
        "vector clip stage appears bypassed with a perspective seam ({change:.3} mean RGB delta)"
    );

    let before = rgb(&frames, 5, 85, 44);
    let after = rgb(&frames, 29, 85, 44);
    assert!(
        before[0] > 180 && before[2] < 80,
        "lost outgoing scene: {before:?}"
    );
    assert!(
        after[2] > 175 && after[0] < 80,
        "lost incoming scene: {after:?}"
    );
    let midpoint = &frames[16 * FRAME_BYTES..17 * FRAME_BYTES];
    let (mut red, mut blue) = (0, 0);
    for value in midpoint.chunks_exact(3) {
        red += usize::from(value[0] > 155 && value[0].saturating_sub(value[2]) > 75);
        blue += usize::from(value[2] > 155 && value[2].saturating_sub(value[0]) > 75);
    }
    assert!(
        red > 200 && blue > 200,
        "seam must show both source scenes: red={red}, blue={blue}"
    );

    assert!(
        !green_dominant(rgb(&frames, 13, 78, 44)),
        "mask appeared before 700 ms"
    );
    for frame in 14..18 {
        assert!(
            green_dominant(rgb(&frames, frame, 78, 44)),
            "mask moved or disappeared at frame {frame}"
        );
        assert!(
            !green_dominant(rgb(&frames, frame, 63, 35)),
            "mask escaped its crop at frame {frame}"
        );
    }
    assert!(
        !green_dominant(rgb(&frames, 18, 78, 44)),
        "mask persisted beyond 900 ms"
    );

    let bytes = run(ffmpeg(&tools).arg("-i").arg(&output).args([
        "-map", "0:a:0", "-vn", "-ac", "1", "-ar", "48000", "-f", "f32le", "pipe:1",
    ]))
    .stdout;
    let samples: Vec<f32> = bytes
        .chunks_exact(4)
        .map(|p| f32::from_le_bytes(p.try_into().unwrap()))
        .collect();
    assert!(
        (72_000..=73_024).contains(&samples.len()),
        "AAC length: {} samples",
        samples.len()
    );
    let audible = rms(&samples, 150, 500);
    let tail = rms(&samples, 1_100, 1_400);
    assert!(
        audible > 0.045 && tail < 0.007,
        "audio before/after seam: {audible:.5}/{tail:.5}"
    );
}
