use kadrs::media::{command, MediaTools};
use kadrs::projection_settings::{ProjectionDirection, ProjectionEase, TransitionProjection};
use kadrs::projective_transition::{project_source, sample_at, xfade_expression, Plane};
use kadrs::timeline::TransitionKind;

const SIZE: [u32; 2] = [32, 24];
const W: usize = SIZE[0] as usize;
const H: usize = SIZE[1] as usize;
const PROFILES: [TransitionKind; 3] = [
    TransitionKind::PerspectiveFlip,
    TransitionKind::PerspectiveSwing,
    TransitionKind::PerspectivePush,
];

fn linear(direction: ProjectionDirection) -> TransitionProjection {
    TransitionProjection {
        direction,
        ease: ProjectionEase::Linear,
        strength: 70,
    }
}

fn near(a: f64, b: f64, tolerance: f64) {
    assert!((a - b).abs() <= tolerance, "{a} vs {b}");
}

#[test]
fn solid_endpoints_and_pinhole_inverse_roundtrip_on_both_layers() {
    for profile in PROFILES {
        let options = TransitionProjection::default();
        for (progress, plane) in [(0.0, Plane::Outgoing), (1.0, Plane::Incoming)] {
            let at = [5.0, 9.0];
            let hit = sample_at(profile, &options, progress, SIZE, at)
                .unwrap()
                .unwrap();
            assert_eq!(hit.plane, plane);
            assert_eq!([hit.x, hit.y], at);
        }
        let mut outgoing = 0;
        let mut incoming = 0;
        for progress in [0.18, 0.33, 0.47, 0.58, 0.72, 0.89] {
            for y in 0..H {
                for x in 0..W {
                    let Some(hit) =
                        sample_at(profile, &options, progress, SIZE, [x as f64, y as f64]).unwrap()
                    else {
                        continue;
                    };
                    if hit.plane == Plane::Incoming {
                        incoming += 1;
                    } else {
                        outgoing += 1;
                    }
                    let project = project_source(
                        profile,
                        &options,
                        hit.plane,
                        progress,
                        SIZE,
                        [hit.x, hit.y],
                    )
                    .unwrap()
                    .expect("visible ray round-trips to a facing plane");
                    near(project.x, x as f64, 1e-8);
                    near(project.y, y as f64, 1e-8);
                    near(project.depth, hit.depth, 1e-9);
                    assert!(hit.depth > 0.0);
                }
            }
        }
        assert!(
            outgoing > 50 && incoming > 50,
            "{profile:?} both faces should be visible"
        );
    }
}

#[test]
fn trapezoid_depth_cues_distinguish_projection_from_affine_stretch() {
    let kind = TransitionKind::PerspectiveFlip;
    let size = [192, 108];
    let a = linear(ProjectionDirection::Left);
    let b = linear(ProjectionDirection::Right);
    let f = |settings, x, y| {
        project_source(kind, settings, Plane::Outgoing, 0.24, size, [x, y])
            .unwrap()
            .unwrap()
    };
    let left_top = f(&a, 18.0, 8.0);
    let left_bottom = f(&a, 18.0, 95.0);
    let right_top = f(&a, 173.0, 8.0);
    let right_bottom = f(&a, 173.0, 95.0);
    let left_height = left_bottom.y - left_top.y;
    let right_height = right_bottom.y - right_top.y;
    assert!((left_height - right_height).abs() > 14.0);
    assert!((left_top.depth - right_top.depth).abs() > 0.3);
    let reflected = f(&b, 173.0, 8.0);
    near(left_top.x + reflected.x, 191.0, 1e-8);
    near(left_top.y, reflected.y, 1e-8);
    near(left_top.depth, reflected.depth, 1e-8);
}

#[test]
fn controls_change_geometry_and_profiles_remain_distinct() {
    let profile = TransitionKind::PerspectivePush;
    let hard = TransitionProjection {
        strength: 100,
        ..linear(ProjectionDirection::Left)
    };
    let weak = TransitionProjection {
        strength: 25,
        ..hard
    };
    let eased = TransitionProjection {
        ease: ProjectionEase::Smooth,
        ..hard
    };
    let middle = [15.5, 11.5];
    let p = |opts| {
        project_source(profile, opts, Plane::Outgoing, 0.27, SIZE, middle)
            .unwrap()
            .unwrap()
    };
    assert!((p(&hard).x - p(&weak).x).abs() > 2.0);
    assert!((p(&hard).x - p(&eased).x).abs() > 1.0);

    let masks: Vec<_> = PROFILES
        .iter()
        .map(|kind| {
            (0..W * H)
                .map(|i| {
                    sample_at(*kind, &hard, 0.38, SIZE, [(i % W) as f64, (i / W) as f64])
                        .unwrap()
                        .map(|hit| hit.plane)
                })
                .collect::<Vec<_>>()
        })
        .collect();
    for i in 0..masks.len() {
        for j in i + 1..masks.len() {
            assert_ne!(masks[i], masks[j]);
        }
    }
    assert!(xfade_expression(
        profile,
        &TransitionProjection {
            strength: 0,
            ..hard
        }
    )
    .is_err());
    assert!(sample_at(profile, &hard, f64::NAN, SIZE, middle).is_err());
    assert!(xfade_expression(TransitionKind::Dissolve, &hard).is_err());
}

fn ffmpeg_intermediates(kind: TransitionKind, settings: &TransitionProjection) -> Vec<u8> {
    let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for projection tests");
    let expression = xfade_expression(kind, settings).unwrap();
    assert!(!expression.contains('\'') && !expression.contains('\\'));
    let graph = format!(
        "[0:v][1:v]xfade=transition=custom:duration=1:offset=0.25:expr='{expression}'[out]"
    );
    let output = command(tools.ffmpeg())
        .args([
            "-nostdin", "-hide_banner", "-v", "error", "-filter_complex_threads", "1",
            "-f", "lavfi", "-i", "nullsrc=s=32x24:r=4:d=1.5,format=yuv444p,geq=lum='32+3*X+2*Y':cb='48+mod(X*3,80)':cr='95+mod(Y*3,90)'",
            "-f", "lavfi", "-i", "nullsrc=s=32x24:r=4:d=1.5,format=yuv444p,geq=lum='202-2*X-3*Y':cb='150+mod(Y*3,70)':cr='145+mod(X*3,90)'",
            "-filter_complex", &graph, "-map", "[out]", "-c:v", "rawvideo",
            "-threads:v", "1", "-pix_fmt", "yuv444p", "-f", "rawvideo", "pipe:1",
        ])
        .output().expect("start FFmpeg");
    assert!(
        output.status.success(),
        "FFmpeg {kind:?} graph failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout.len(), W * H * 3 * 7);
    output.stdout
}

#[test]
fn real_ffmpeg_planes_match_cpu_uv_and_occlusion_in_both_directions() {
    for kind in PROFILES {
        for dir in [ProjectionDirection::Left, ProjectionDirection::Right] {
            let settings = TransitionProjection {
                direction: dir,
                ..TransitionProjection::default()
            };
            let bytes = ffmpeg_intermediates(kind, &settings);
            let area = W * H;
            assert_eq!(&bytes[..area * 3], &bytes[area * 3..area * 6]);
            assert_eq!(&bytes[area * 15..area * 18], &bytes[area * 18..area * 21]);
            for frame in 2..=4 {
                let progress = (frame - 1) as f64 / 4.0;
                let mut misses = 0;
                for y in 0..H {
                    for x in 0..W {
                        let found =
                            sample_at(kind, &settings, progress, SIZE, [x as f64, y as f64])
                                .unwrap();
                        let u = bytes[(frame * 3 + 1) * area + y * W + x];
                        let v = bytes[(frame * 3 + 2) * area + y * W + x];
                        let expected = match found {
                            None => (128, 128),
                            Some(hit) => {
                                let (sx, sy) = (hit.x.round() as usize, hit.y.round() as usize);
                                match hit.plane {
                                    Plane::Outgoing => {
                                        ((48 + (sx * 3) % 80) as u8, (95 + (sy * 3) % 90) as u8)
                                    }
                                    Plane::Incoming => {
                                        ((150 + (sy * 3) % 70) as u8, (145 + (sx * 3) % 90) as u8)
                                    }
                                }
                            }
                        };
                        if (u, v) != expected {
                            misses += 1;
                        }
                    }
                }
                // Independent AVExpr/C math can choose opposite nearest
                // neighbors at an exactly half-integer projected UV.
                assert!(
                    misses <= 3,
                    "{kind:?} {dir:?} frame {frame} mismatched {misses} pixels"
                );
            }
        }
    }
}
