use kadrs::motion_blur::{BlurQuality, MotionBlur};
use kadrs::vector_blur::blur_frame;
use std::sync::atomic::AtomicBool;

const W: usize = 160;
const H: usize = 96;

fn mix32(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^ (x >> 16)
}

fn gray_texture() -> Vec<u8> {
    let mut image = vec![0; W * H * 3];
    for y in 0..H {
        for x in 0..W {
            let at = (y * W + x) * 3;
            let v = 25 + (mix32((x + y * W) as u32) % 70) as u8;
            image[at..at + 3].fill(v);
        }
    }
    image
}

fn target(image: &mut [u8], left: usize, top: usize, channel: usize) {
    for y in 0..20 {
        for x in 0..24 {
            let at = ((top + y) * W + left + x) * 3;
            let n = mix32((x + y * 24 + 14) as u32);
            image[at..at + 3].copy_from_slice(&[
                15 + (n & 31) as u8,
                15 + ((n >> 8) & 31) as u8,
                15 + ((n >> 16) & 31) as u8,
            ]);
            image[at + channel] = 170 + ((n >> 24) % 80) as u8;
        }
    }
}

fn settings(quality: BlurQuality, shutter_degrees: u16, amount: u16) -> MotionBlur {
    MotionBlur {
        amount,
        shutter_degrees,
        quality,
    }
}

fn run(now: &[u8], before: &[u8], opts: MotionBlur) -> Vec<u8> {
    let mut out = vec![0; W * H * 3];
    blur_frame(
        now,
        before,
        W as u32,
        H as u32,
        &opts,
        &mut out,
        &AtomicBool::new(false),
    )
    .unwrap();
    out
}

fn tint(frame: &[u8], x: usize, y: usize, color: usize) -> i32 {
    let p = (y * W + x) * 3;
    i32::from(frame[p + color]) - i32::from(frame[p + (color + 1) % 3])
}

fn tint_area(frame: &[u8], x0: usize, x1: usize, y0: usize, y1: usize, color: usize) -> i32 {
    (y0..y1)
        .map(|y| {
            (x0..x1)
                .map(|x| tint(frame, x, y, color).max(0))
                .sum::<i32>()
        })
        .sum()
}

#[test]
fn directional_trails_for_two_objects_keep_unmoving_texture_intact() {
    let mut before = gray_texture();
    let mut now = before.clone();
    target(&mut before, 35, 18, 0);
    target(&mut now, 43, 18, 0);
    target(&mut before, 100, 54, 1);
    target(&mut now, 92, 54, 1);

    for quality in [BlurQuality::Fast, BlurQuality::Balanced, BlurQuality::High] {
        let out = run(&now, &before, settings(quality, 360, 100));
        assert_eq!(out, run(&now, &before, settings(quality, 360, 100)));
        let tail_red = tint_area(&out, 37, 43, 20, 36, 0);
        let tail_green = tint_area(&out, 116, 122, 56, 72, 1);
        assert!(tail_red > 1200, "{quality:?}: red trail {tail_red}");
        assert!(tail_green > 1200, "{quality:?}: green trail {tail_green}");
        assert!(tint_area(&out, 67, 74, 20, 36, 0) < tail_red / 4);
        assert!(tint_area(&out, 86, 92, 56, 72, 1) < tail_green / 4);
        for y in 36..52 {
            let row = (y * W + 72) * 3;
            assert_eq!(&out[row..row + 12 * 3], &now[row..row + 12 * 3]);
        }
    }
}

#[test]
fn strength_and_shutter_change_causal_reach_not_frame_color_history() {
    let mut before = gray_texture();
    let mut now = before.clone();
    target(&mut before, 35, 18, 0);
    target(&mut now, 43, 18, 0);
    // Previous-only blue patch is a history contamination indicator. Current
    // blue's maximum remains below 100 in every source pixel.
    for y in 25..30 {
        for x in 44..49 {
            before[(y * W + x) * 3 + 2] = 255;
        }
    }
    let long = run(&now, &before, settings(BlurQuality::High, 360, 100));
    let short = run(&now, &before, settings(BlurQuality::High, 90, 100));
    let half = run(&now, &before, settings(BlurQuality::High, 360, 50));
    let beyond_short = tint_area(&long, 36, 41, 20, 35, 0);
    let half_tint = tint_area(&half, 36, 41, 20, 35, 0);
    assert!(
        beyond_short > 800,
        "expected causal tail, got {beyond_short}"
    );
    assert!(tint_area(&short, 36, 41, 20, 35, 0) < beyond_short / 5);
    assert!((half_tint - beyond_short / 2).abs() < 65);
    assert!(
        long.chunks_exact(3).all(|p| p[2] <= 100),
        "previous-only blue must not enter the output"
    );
}

#[test]
fn disabled_static_first_frame_cut_and_cancellation_paths() {
    let mut a = gray_texture();
    let mut b = a.clone();
    target(&mut a, 43, 18, 0);
    target(&mut b, 35, 18, 0);
    assert_eq!(run(&a, &b, settings(BlurQuality::High, 360, 0)), a);
    assert_eq!(run(&a, &a, settings(BlurQuality::High, 360, 100)), a);
    let cut = (0..W * H * 3)
        .map(|n| (mix32(n as u32 + 73_159) >> 24) as u8)
        .collect::<Vec<_>>();
    assert_eq!(run(&cut, &b, settings(BlurQuality::High, 360, 100)), cut);

    let mut out = vec![0; W * H * 3];
    let abort = AtomicBool::new(true);
    let error = blur_frame(
        &a,
        &b,
        W as u32,
        H as u32,
        &settings(BlurQuality::Balanced, 180, 90),
        &mut out,
        &abort,
    )
    .unwrap_err();
    assert!(error.to_string().contains("canceled"));
    assert!(out.iter().all(|byte| *byte == 0));
    assert!(blur_frame(
        &a,
        &b[3..],
        W as u32,
        H as u32,
        &settings(BlurQuality::Balanced, 180, 90),
        &mut out,
        &AtomicBool::new(false)
    )
    .is_err());
}
