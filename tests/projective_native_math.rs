use kadrs::media::{command, MediaTools};
use kadrs::projection_settings::{ProjectionDirection, ProjectionEase, TransitionProjection};
use kadrs::projective_transition::{render_yuv444, xfade_expression};
use kadrs::timeline::TransitionKind;
use std::sync::atomic::AtomicBool;

const KINDS: [TransitionKind; 3] = [
    TransitionKind::PerspectiveFlip,
    TransitionKind::PerspectiveSwing,
    TransitionKind::PerspectivePush,
];

fn sources(width: usize, height: usize) -> [Vec<u8>; 2] {
    let area = width * height;
    let mut a = vec![0; area * 3];
    let mut b = a.clone();
    for y in 0..height {
        for x in 0..width {
            let at = y * width + x;
            a[at] = (32 + (3 * x + 2 * y) % 170) as u8;
            a[at + area] = (48 + (x * 3) % 66) as u8;
            a[at + area * 2] = (95 + (y * 3) % 90) as u8;
            b[at] = (50 + (239 - (2 * x + 3 * y) % 240) % 140) as u8;
            b[at + area] = (150 + (y * 3) % 70) as u8;
            b[at + area * 2] = (145 + (x * 3) % 90) as u8;
        }
    }
    [a, b]
}

#[test]
fn raw_endpoints_are_byte_identical_and_invalid_buffers_cannot_write() {
    let [a, b] = sources(19, 13);
    let mut output = vec![18; a.len()];
    let settings = TransitionProjection::default();
    let live = AtomicBool::new(false);
    for kind in KINDS {
        render_yuv444(kind, &settings, 0.0, 19, 13, &a, &b, &mut output, &live).unwrap();
        assert_eq!(output, a);
        render_yuv444(kind, &settings, 1.0, 19, 13, &a, &b, &mut output, &live).unwrap();
        assert_eq!(output, b);
        let before = output.clone();
        let aborted = AtomicBool::new(true);
        assert!(
            render_yuv444(kind, &settings, 0.4, 19, 13, &a, &b, &mut output, &aborted).is_err()
        );
        assert_eq!(output, before);
        assert!(render_yuv444(
            kind,
            &settings,
            0.4,
            19,
            13,
            &a[1..],
            &b,
            &mut output,
            &live
        )
        .is_err());
        assert_eq!(output, before);
        assert!(render_yuv444(
            kind,
            &settings,
            f64::NAN,
            19,
            13,
            &a,
            &b,
            &mut output,
            &live
        )
        .is_err());
        assert_eq!(output, before);
    }
}

fn ffmpeg_reference(
    tools: &MediaTools,
    kind: TransitionKind,
    settings: &TransitionProjection,
    w: usize,
    h: usize,
) -> Vec<u8> {
    let expr = xfade_expression(kind, settings).unwrap();
    let graph = format!(
        "[0:v][1:v]xfade=transition=custom:duration=1:offset=0.166666667:expr='{expr}'[out]"
    );
    let a = format!(
        "nullsrc=s={w}x{h}:r=12:d=1.25,format=yuv444p,\
         geq=lum='32+mod(3*X+2*Y,170)':cb='48+mod(X*3,66)':cr='95+mod(Y*3,90)'"
    );
    let b = format!(
        "nullsrc=s={w}x{h}:r=12:d=1.25,format=yuv444p,\
         geq=lum='50+mod(239-mod(2*X+3*Y,240),140)':cb='150+mod(Y*3,70)':cr='145+mod(X*3,90)'"
    );
    let output = command(tools.ffmpeg())
        .args([
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-filter_complex_threads",
            "1",
            "-f",
            "lavfi",
            "-i",
            &a,
            "-f",
            "lavfi",
            "-i",
            &b,
            "-filter_complex",
            &graph,
            "-map",
            "[out]",
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-pix_fmt",
            "yuv444p",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .output()
        .expect("start FFmpeg reference");
    assert!(
        output.status.success(),
        "v08 {kind:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn region(chroma: u8) -> u8 {
    if chroma < 128 {
        0
    } else if chroma == 128 {
        1
    } else {
        2
    }
}

#[test]
fn prepared_native_matches_real_v08_frames_pixel_edges_and_planes() {
    let tools =
        MediaTools::discover().expect("FFmpeg/FFprobe are required for native projection tests");
    const W: usize = 96;
    const H: usize = 54;
    let [a, b] = sources(W, H);
    let area = W * H;
    let bytes = area * 3;
    let mut output = vec![0; bytes];
    let mut repeat = vec![0; bytes];
    let token = AtomicBool::new(false);
    for profile in KINDS {
        for direction in [ProjectionDirection::Left, ProjectionDirection::Right] {
            let settings = TransitionProjection {
                direction,
                ease: match direction {
                    ProjectionDirection::Left => ProjectionEase::Smooth,
                    ProjectionDirection::Right => ProjectionEase::Linear,
                },
                strength: 70,
            };
            let reference = ffmpeg_reference(&tools, profile, &settings, W, H);
            assert_eq!(reference.len(), bytes * 17);
            assert_eq!(&reference[bytes * 2..bytes * 3], &a);
            assert_eq!(&reference[bytes * 14..bytes * 15], &b);

            for phase in 1..12 {
                let t = f64::from(phase) / 12.0;
                let frame = phase as usize + 2;
                let ref_frame = &reference[bytes * frame..bytes * (frame + 1)];
                render_yuv444(
                    profile,
                    &settings,
                    t,
                    W as u32,
                    H as u32,
                    &a,
                    &b,
                    &mut output,
                    &token,
                )
                .unwrap();
                render_yuv444(
                    profile,
                    &settings,
                    t,
                    W as u32,
                    H as u32,
                    &a,
                    &b,
                    &mut repeat,
                    &token,
                )
                .unwrap();
                assert_eq!(output, repeat, "native sampler must be deterministic");

                let errors = output
                    .iter()
                    .zip(ref_frame)
                    .map(|(&actual, &expected)| actual.abs_diff(expected));
                let absolute_error: usize = errors.clone().map(usize::from).sum();
                let errors_over_one = errors.filter(|&difference| difference > 1).count();
                let plane_mismatch = output[area..area * 2]
                    .iter()
                    .zip(&ref_frame[area..area * 2])
                    .filter(|&(&actual, &expected)| region(actual) != region(expected))
                    .count();
                // FFmpeg carries progress as a float, while native window
                // centers use f64; ties at half-UV or edge/colocated depth
                // can pick the neighboring source pixel in sparse cases.
                assert!(
                    absolute_error < bytes / 12,
                    "{profile:?} {direction:?} phase {phase} frame MAE {}",
                    absolute_error as f64 / bytes as f64
                );
                assert!(errors_over_one <= bytes / 250, "{profile:?} {direction:?} phase {phase}: {errors_over_one} >1 component differences");
                assert!(plane_mismatch < W.min(H) / 4, "{profile:?} {direction:?} phase {phase} changed layer in {plane_mismatch} pixels");
            }
        }
    }
}
