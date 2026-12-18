use kadrs::{
    motion_dna::{MotionProfile, MotionQuality},
    motion_dna_decode::DecodedMotion,
    motion_dna_similarity_fit::fit,
};
use std::{sync::atomic::AtomicBool, time::Instant};

#[derive(Clone, Copy, Debug)]
struct Transform {
    dx: f64,
    dy: f64,
    log2: f64,
    deg: f64,
}

impl Transform {
    const ID: Self = Self {
        dx: 0.0,
        dy: 0.0,
        log2: 0.0,
        deg: 0.0,
    };

    fn position(self, x: f64, y: f64) -> (f64, f64) {
        let (sine, cosine) = self.deg.to_radians().sin_cos();
        let scale = self.log2.exp2();
        (
            scale * (x * cosine - y * sine) + self.dx,
            scale * (x * sine + y * cosine) + self.dy,
        )
    }
}

fn author_sample(x: i32, y: i32, seed: u32) -> f64 {
    let mut z =
        seed ^ (x as u32).wrapping_mul(1_444_103_219) ^ (y as u32).wrapping_mul(2_202_501_003);
    z = (z ^ (z >> 14)).wrapping_mul(3_398_400_679);
    z = (z ^ (z >> 11)).wrapping_mul(2_149_653_439);
    f64::from((z ^ (z >> 16)) & 0xff)
}

fn layer(x: f64, y: f64, spacing: f64, seed: u32) -> f64 {
    let (x, y) = (x / spacing, y / spacing);
    let (cx, cy) = (x.floor() as i32, y.floor() as i32);
    let (u, v) = (x - f64::from(cx), y - f64::from(cy));
    let lerp = |a, b, t| a * (1.0 - t) + b * t;
    lerp(
        lerp(
            author_sample(cx, cy, seed),
            author_sample(cx + 1, cy, seed),
            u,
        ),
        lerp(
            author_sample(cx, cy + 1, seed),
            author_sample(cx + 1, cy + 1, seed),
            u,
        ),
        v,
    )
}

fn authored_texture(x: f64, y: f64, seed: u32) -> f64 {
    // Original continuous physical plane: independent irregular layers and
    //diagonal texture to form high/low-frequency corners, sampled by inverse warp.
    let fine = layer(x, y, 3.7, seed);
    let medium = layer(x + y * 0.19, y - x * 0.31, 8.3, seed ^ 0x5919_0432);
    let broad = layer(x, y, 19.0, seed ^ 0x3392_cca1);
    (18.0 + 0.53 * fine + 0.31 * medium + 0.11 * broad).clamp(24.0, 246.0)
}

fn image(
    w: usize,
    h: usize,
    t: Transform,
    seed: u32,
    exposure: f64,
    pad: Option<(usize, usize)>,
    occluder: Option<usize>,
) -> Vec<u8> {
    let (sin, cos) = t.deg.to_radians().sin_cos();
    let scale = t.log2.exp2();
    let (cx, cy) = ((w - 1) as f64 / 2.0, (h - 1) as f64 / 2.0);
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            if pad.is_some_and(|(left, right)| x < left || x >= right) {
                out.push(0);
                continue;
            }
            let (px, py) = (x as f64 - cx - t.dx, y as f64 - cy - t.dy);
            let (ox, oy) = ((px * cos + py * sin) / scale, (py * cos - px * sin) / scale);
            let mut v = authored_texture(ox, oy, seed) + exposure;
            if let Some(index) = occluder {
                let x0 = w as i32 / 2 - 47 + ((index as i32 * 5) % 42) - 21;
                let y0 = h as i32 / 2 - 28 + ((index as i32 * 7) % 28) - 14;
                if (x0..x0 + 94).contains(&(x as i32)) && (y0..y0 + 56).contains(&(y as i32)) {
                    v = authored_texture(
                        (x as i32 - x0) as f64 + 11.1 * index as f64,
                        (y as i32 - y0) as f64,
                        0x1019_191b,
                    ) * 0.75
                        + 42.0;
                }
            }
            out.push(v.round().clamp(0.0, 255.0) as u8);
        }
    }
    out
}

fn clip(w: usize, h: usize, frames: Vec<Vec<u8>>) -> DecodedMotion {
    DecodedMotion {
        width: w as u32,
        height: h as u32,
        fps: 12,
        frames,
    }
}

fn output(profile: &MotionProfile, i: usize, w: usize, h: usize) -> Transform {
    let xy = profile.samples[i];
    let s = profile.similarity.as_ref().unwrap().samples[i];
    Transform {
        dx: f64::from(xy.x) * w as f64,
        dy: f64::from(xy.y) * h as f64,
        log2: f64::from(s.log2_zoom),
        deg: f64::from(s.roll_deg),
    }
}

fn percentile(data: &mut [f64], p: f64) -> f64 {
    data.sort_by(f64::total_cmp);
    data[((data.len() as f64 * p).ceil() as usize).saturating_sub(1)]
}

fn point_error(a: Transform, b: Transform, x: f64, y: f64) -> f64 {
    let (px, py) = a.position(x, y);
    let (qx, qy) = b.position(x, y);
    (px - qx).hypot(py - qy)
}

fn check_motion(
    label: &str,
    truths: &[Transform],
    w: usize,
    h: usize,
    pad: Option<(usize, usize)>,
    foreground: bool,
    point_box: (f64, f64),
) {
    let frames = truths
        .iter()
        .enumerate()
        .map(|(i, &t)| {
            image(
                w,
                h,
                t,
                0x201a793e,
                (i as f64 * 0.27).sin() * 8.0,
                pad,
                foreground.then_some(i),
            )
        })
        .collect();
    let start = Instant::now();
    let profile = fit(&clip(w, h, frames), &AtomicBool::new(false)).unwrap();
    let elapsed = start.elapsed();
    let s = profile.similarity.as_ref().unwrap();
    assert!(s.translation_enabled && s.zoom_enabled && s.roll_enabled);
    assert_eq!(s.samples.len(), truths.len());
    assert_eq!(s.samples[0].log2_zoom, 0.0);
    assert_eq!(s.samples[0].roll_deg, 0.0);
    let (x, y) = point_box;
    let spots = [(-x, -y), (x, -y), (0.0, 0.0), (-x, y), (x, y)];
    let mut center_errors = vec![];
    let mut zoom_errors = vec![];
    let mut roll_errors = vec![];
    let mut missed = vec![];
    for (i, &true_value) in truths.iter().enumerate().skip(1) {
        let point = &profile.samples[i];
        assert_eq!(point.at_ms, (i as u32 * 1000 + 6) / 12);
        if point.quality != MotionQuality::Measured {
            assert_eq!(point.confidence, 0.0);
            missed.push((i, point.quality));
            continue;
        }
        assert!(point.confidence >= 0.30 && point.confidence <= 1.0);
        let actual = output(&profile, i, w, h);
        zoom_errors.push((actual.log2 - true_value.log2).abs());
        roll_errors.push((actual.deg - true_value.deg).abs());
        center_errors.extend(
            spots
                .iter()
                .map(|&(x, y)| point_error(actual, true_value, x, y)),
        );
    }
    let n = zoom_errors.len();
    assert!(
        n * 100 >= (truths.len() - 1) * 90,
        "{label}: insufficient measured pairs; missing {missed:?}"
    );
    let measured = [
        percentile(&mut center_errors, 0.95),
        percentile(&mut zoom_errors, 0.50),
        percentile(&mut roll_errors, 0.95),
    ];
    let worst_roll = roll_errors.last().copied().unwrap();
    let end = output(&profile, truths.len() - 1, w, h);
    let corner: Vec<_> = spots
        .iter()
        .map(|&(x, y)| point_error(end, truths[truths.len() - 1], x, y))
        .collect();
    eprintln!("{label}: measured={n}/{}, p95 pixels={:.4}, median log2={:.5}, p95 roll={:.4}°, max roll={worst_roll:.4}°, terminal five-point={corner:?}, fit={elapsed:?} missing={missed:?}",truths.len()-1,measured[0],measured[1],measured[2]);
    assert_eq!(
        profile.samples.last().unwrap().quality,
        MotionQuality::Measured
    );
    assert!(measured[0] <= 4.0 && measured[1] <= 0.025 && worst_roll <= 1.5);
    assert!(corner.into_iter().all(|e| e <= 4.0));
}

#[test]
fn accumulates_clean_and_moderate_transform_with_moving_occluder() {
    let forward: Vec<_> = (0..27)
        .map(|i| {
            let f = f64::from(i);
            Transform {
                dx: 0.61 * f + 8.0 * (f * 0.17).sin(),
                dy: -0.35 * f + 4.5 * (f * 0.13).sin(),
                log2: 0.006 * f + 0.12 * (f * 0.18).sin(),
                deg: 0.39 * f + 9.0 * (f * 0.14).sin(),
            }
        })
        .collect();
    check_motion("landscape", &forward, 320, 180, None, false, (128.0, 68.0));
    let mixed: Vec<_> = (0..22)
        .map(|i| {
            let f = f64::from(i);
            Transform {
                dx: -0.66 * f + 7.0 * (f * 0.32).sin(),
                dy: 0.51 * f - 3.2 * (f * 0.24).sin(),
                log2: -0.003 * f + 0.14 * (f * 0.24).sin(),
                deg: -0.5 * f + 8.0 * (f * 0.23).sin(),
            }
        })
        .collect();
    check_motion(
        "landscape plus independent moving foreground",
        &mixed,
        320,
        180,
        None,
        true,
        (128.0, 68.0),
    );
}

#[test]
fn physically_square_portrait_and_visible_pad_exclusion_match_truth() {
    let truth: Vec<_> = (0..18)
        .map(|i| {
            let f = f64::from(i);
            Transform {
                dx: -0.28 * f + 3.0 * (f * 0.31).sin(),
                dy: 0.70 * f,
                log2: 0.026 * (f * 0.24).sin() + 0.005 * f,
                deg: -0.47 * f + 5.2 * (f * 0.16).sin(),
            }
        })
        .collect();
    check_motion(
        "native portrait",
        &truth,
        114,
        180,
        None,
        false,
        (42.0, 68.0),
    );
    check_motion(
        "same portrait with static black side padding",
        &truth,
        320,
        180,
        Some((103, 217)),
        false,
        (42.0, 68.0),
    );
}

#[test]
fn holds_on_flat_periodic_central_only_large_step_and_cut() {
    let (w, h) = (168, 104);
    let dark_a = vec![73; w * h];
    let dark_b = vec![113; w * h];
    let tile: Vec<_> = (0..h)
        .flat_map(|y| {
            (0..w).map(move |x| {
                if ((x / 3) + (y / 3)) % 2 == 0 {
                    55
                } else {
                    198
                }
            })
        })
        .collect();
    let mut center_a = vec![0; w * h];
    let mut center_b = center_a.clone();
    for y in 32..70 {
        for x in 59..107 {
            let value = authored_texture(x as f64, y as f64, 332).round() as u8;
            center_a[y * w + x] = value;
            center_b[(y + 1) * w + x + 4] = value;
        }
    }
    let basic = image(w, h, Transform::ID, 132, 0.0, None, None);
    let too_much = image(
        w,
        h,
        Transform {
            deg: 48.0,
            log2: 0.52,
            dx: 55.0,
            dy: -29.0,
        },
        132,
        0.0,
        None,
        None,
    );
    for (name, first, second) in [
        ("flat/exposure", dark_a, dark_b),
        ("periodic tile", tile.clone(), tile),
        ("central-only foreground", center_a, center_b),
        ("outside pair bound", basic.clone(), too_much),
    ] {
        let out = fit(&clip(w, h, vec![first, second]), &AtomicBool::new(false)).unwrap();
        assert_ne!(out.samples[1].quality, MotionQuality::Measured, "{name}");
        assert_eq!(out.samples[1].confidence, 0.0, "{name}");
        let h = out.similarity.unwrap().samples[1];
        assert_eq!(
            (out.samples[1].x, out.samples[1].y, h.log2_zoom, h.roll_deg),
            (0.0, 0.0, 0.0, 0.0),
            "{name}"
        );
    }

    let change = Transform {
        dx: 2.9,
        dy: -2.2,
        log2: 0.021,
        deg: 2.1,
    };
    let after = Transform {
        dx: -3.1,
        dy: 0.55,
        log2: -0.019,
        deg: -2.35,
    };
    let frames = vec![
        basic,
        image(w, h, change, 132, 0.0, None, None),
        image(w, h, Transform::ID, 0xaa11_c339, 0.0, None, None),
        image(w, h, after, 0xaa11_c339, 0.0, None, None),
    ];
    let profile = fit(&clip(w, h, frames), &AtomicBool::new(false)).unwrap();
    assert_eq!(profile.samples[1].quality, MotionQuality::Measured);
    assert_eq!(profile.samples[2].quality, MotionQuality::Cut);
    assert_eq!(profile.samples[3].quality, MotionQuality::Measured);
    let held = output(&profile, 2, w, h);
    let pre = output(&profile, 1, w, h);
    assert_eq!(
        (pre.dx, pre.dy, pre.log2, pre.deg),
        (held.dx, held.dy, held.log2, held.deg)
    );
    let (x, y) = after.position(change.dx, change.dy);
    let truth = Transform {
        dx: x,
        dy: y,
        log2: change.log2 + after.log2,
        deg: change.deg + after.deg,
    };
    assert!(point_error(output(&profile, 3, w, h), truth, 60.0, 37.0) < 1.25);
}

#[test]
fn full_eight_second_path_bounds_accumulated_drift_and_static_has_exact_identity() {
    let truths: Vec<_> = (0..=96)
        .map(|i| {
            let f = f64::from(i);
            Transform {
                dx: 0.43 * f + 3.1 * (f * 0.11).sin(),
                dy: -0.23 * f + 5.6 * (f * 0.082).sin(),
                log2: 0.0038 * f + 0.051 * (f * 0.071).sin(),
                deg: 0.23 * f + 9.1 * (f * 0.097).sin(),
            }
        })
        .collect();
    check_motion(
        "full eight seconds",
        &truths,
        320,
        180,
        None,
        false,
        (128.0, 68.0),
    );
    let still = image(160, 90, Transform::ID, 15031, 0.0, None, None);
    let result = fit(&clip(160, 90, vec![still; 3]), &AtomicBool::new(false)).unwrap();
    for i in 1..=2 {
        assert_eq!(result.samples[i].quality, MotionQuality::Measured);
        let transform = output(&result, i, 160, 90);
        assert_eq!(
            (transform.dx, transform.dy, transform.deg, transform.log2),
            (0.0, 0.0, 0.0, 0.0)
        );
    }
}

#[test]
fn checks_dimensions_cfr_luma_cardinality_and_cancellation() {
    let frame = vec![48; 44 * 36];
    let mut valid = clip(44, 36, vec![frame.clone(); 97]);
    let profile = fit(&valid, &AtomicBool::new(false)).unwrap();
    assert_eq!(profile.samples[96].at_ms, 8_000);
    assert!(!profile.samples[1..]
        .iter()
        .any(|x| x.quality == MotionQuality::Measured));
    assert!(fit(&valid, &AtomicBool::new(true))
        .unwrap_err()
        .to_string()
        .contains("canceled"));
    valid.fps = 11;
    assert!(fit(&valid, &AtomicBool::new(false)).is_err());
    valid.fps = 12;
    valid.frames.push(frame.clone());
    assert!(fit(&valid, &AtomicBool::new(false)).is_err());
    valid.frames.pop();
    valid.frames[2].pop();
    assert!(fit(&valid, &AtomicBool::new(false)).is_err());
    valid.frames[2] = frame;
    valid.width = 321;
    assert!(fit(&valid, &AtomicBool::new(false)).is_err());
}
