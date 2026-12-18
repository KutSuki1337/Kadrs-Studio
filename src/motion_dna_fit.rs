//! Fit one bounded global X/Y motion path from sampled source luminance.
//! This is an integer-pixel translation estimate, not dense flow, tracking,
//! zoom, or rotation. The profile keeps no media path or source frames.

use crate::foundation::clock::{FrameIndex, FrameRate, SourcePts, TimeBase};
use crate::foundation::motion::{
    estimate_global_translation, FrameExtent, LumaFrame, MotionInterval, NoMeasurement,
    TranslationEstimate, TranslationSearch,
};
use crate::motion_dna::{
    MotionProfile, MotionQuality, MotionSample, MAX_MOTION_AXIS, MAX_MOTION_MS, MAX_MOTION_SAMPLES,
};
use crate::motion_dna_decode::DecodedMotion;
use anyhow::{ensure, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_FPS: u32 = 12;
const MAX_EXTENT_SIDE: u32 = 320;
const MAX_EXTENT_PIXELS: u64 = 320 * 180;
const MAX_SHIFT_X: u32 = 24;
const MAX_SHIFT_Y: u32 = 18;
const MIN_CONFIDENCE: f32 = 0.25;

/// Every pair is immediately adjacent in the decoded CFR series. Missing
/// evidence holds the current position; the next pair starts from the new
/// source frame regardless. In particular a cut never compares distant
/// frames or adds an apparent jump to the fitted path.
pub fn fit(decoded: &DecodedMotion, cancel: &AtomicBool) -> Result<MotionProfile> {
    check_cancel(cancel)?;
    ensure!(
        (1..=MAX_FPS).contains(&decoded.fps),
        "Motion sampling rate must be in 1–{MAX_FPS} FPS"
    );
    ensure!(
        (2..=MAX_MOTION_SAMPLES).contains(&decoded.frames.len()),
        "Motion analysis needs 2–{MAX_MOTION_SAMPLES} sampled frames"
    );
    let last = decoded.frames.len() - 1;
    ensure!(
        sample_ms(last, decoded.fps) <= MAX_MOTION_MS,
        "Motion samples must fit the first {MAX_MOTION_MS} ms"
    );
    let (width, height) = (decoded.width, decoded.height);
    ensure!(
        (1..=MAX_EXTENT_SIDE).contains(&width)
            && (1..=MAX_EXTENT_SIDE).contains(&height)
            && u64::from(width) * u64::from(height) <= MAX_EXTENT_PIXELS,
        "Motion luminance must fit the {MAX_EXTENT_PIXELS}-pixel analysis frame"
    );
    let extent = FrameExtent::new(width, height)?;
    let stride = width as usize;
    let frame_bytes = stride * height as usize;
    for (index, frame) in decoded.frames.iter().enumerate() {
        ensure!(
            frame.len() == frame_bytes,
            "Motion frame {index} has {} luma bytes; expected {frame_bytes}",
            frame.len()
        );
    }

    let radius_x = axis_search(width, MAX_SHIFT_X);
    let radius_y = axis_search(height, MAX_SHIFT_Y);
    let search = if radius_x == 0 && radius_y == 0 {
        None
    } else {
        Some(TranslationSearch::new(radius_x, radius_y)?)
    };

    let rate = FrameRate::new(decoded.fps, 1)?;
    let source_base = TimeBase::new(1, decoded.fps)?;
    // Accumulate in analyzed pixels and divide only when making a sample.
    // The tracker emits integer displacement, so repeated shifts do not
    // accumulate normalized f32 rounding drift.
    let mut pixels_x = 0.0_f64;
    let mut pixels_y = 0.0_f64;
    let (unit_x, unit_y) = (f64::from(width), f64::from(height));
    let (limit_x, limit_y) = (
        f64::from(MAX_MOTION_AXIS) * unit_x,
        f64::from(MAX_MOTION_AXIS) * unit_y,
    );
    let mut samples = Vec::with_capacity(decoded.frames.len());
    samples.push(MotionSample {
        at_ms: 0,
        x: 0.0,
        y: 0.0,
        confidence: 1.0,
        quality: MotionQuality::Anchor,
    });

    for (offset, pair) in decoded.frames.windows(2).enumerate() {
        check_cancel(cancel)?;
        let index = offset + 1;
        let mut quality = MotionQuality::Unreliable;
        let mut confidence = 0.0_f32;
        if let Some(search) = search {
            let time = MotionInterval::new(
                FrameIndex::new(offset as u64),
                FrameIndex::new(index as u64),
                rate,
                SourcePts::new(offset as i64, source_base),
                SourcePts::new(index as i64, source_base),
            )?;
            let a = LumaFrame::new(extent, stride, &pair[0])?;
            let b = LumaFrame::new(extent, stride, &pair[1])?;
            let estimated = estimate_global_translation(a, b, time, search).with_context(|| {
                format!("Cannot fit motion between sampled frames {offset} and {index}")
            })?;
            match estimated.estimate {
                TranslationEstimate::Measured(found)
                    if found.confidence.get() >= MIN_CONFIDENCE =>
                {
                    let next_x = pixels_x + f64::from(found.displacement.dx());
                    let next_y = pixels_y + f64::from(found.displacement.dy());
                    // Once the requested displacement cannot be represented,
                    // avoid presenting a clipped path as measured evidence.
                    if next_x.abs() <= limit_x && next_y.abs() <= limit_y {
                        pixels_x = next_x;
                        pixels_y = next_y;
                        confidence = found.confidence.get();
                        quality = MotionQuality::Measured;
                    }
                }
                TranslationEstimate::Unmeasurable(NoMeasurement::PoorMatch)
                    if broad_cut(&pair[0], &pair[1], stride, height as usize) =>
                {
                    quality = MotionQuality::Cut;
                }
                _ => {}
            }
        }
        samples.push(MotionSample {
            at_ms: sample_ms(index, decoded.fps),
            x: (pixels_x / unit_x) as f32,
            y: (pixels_y / unit_y) as f32,
            confidence,
            quality,
        });
    }
    check_cancel(cancel)?;
    Ok(MotionProfile {
        samples,
        similarity: None,
    })
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Motion analysis canceled");
    Ok(())
}

fn axis_search(extent: u32, limit: u32) -> u16 {
    (extent / 6).max(1).min((extent - 1) / 2).min(limit) as u16
}

fn sample_ms(index: usize, fps: u32) -> u32 {
    // All callers already bounded index to ≤96 and fps to a positive integer.
    (index as u32 * 1_000 + fps / 2) / fps
}

/// A deliberately conservative cut hint, checked only after a poor global
/// match. Remove uniform exposure change, then require a large, widespread
/// luma disagreement. A whip-pan outside the search can also satisfy this
/// criterion; either way there is no reliable displacement across the pair.
fn broad_cut(previous: &[u8], current: &[u8], width: usize, height: usize) -> bool {
    const GW: usize = 16;
    const GH: usize = 10;
    let columns = width.min(GW);
    let rows = height.min(GH);
    let count = rows * columns;
    if count < 64 {
        return false;
    }

    let mut differences = [0_i32; GW * GH];
    let mut sum = 0_i32;
    for row in 0..rows {
        let y = (2 * row + 1) * height / (2 * rows);
        for col in 0..columns {
            let x = (2 * col + 1) * width / (2 * columns);
            let at = y * width + x;
            let difference = i32::from(current[at]) - i32::from(previous[at]);
            differences[row * columns + col] = difference;
            sum += difference;
        }
    }

    let mut regions = [(0_u32, 0_u32); 4];
    let mut total_change = 0_u32;
    let mut large_changes = 0_u32;
    let count_u32 = count as u32;
    for row in 0..rows {
        for col in 0..columns {
            let difference = differences[row * columns + col];
            let scaled_residual = (difference * count as i32 - sum).unsigned_abs();
            let region = usize::from(row * 2 >= rows) * 2 + usize::from(col * 2 >= columns);
            regions[region].1 += 1;
            total_change += scaled_residual;
            if scaled_residual >= 32 * count_u32 {
                large_changes += 1;
                regions[region].0 += 1;
            }
        }
    }
    total_change >= 44 * count_u32 * count_u32
        && large_changes * 5 >= count_u32 * 3
        && regions
            .iter()
            .filter(|&&(large, n)| n != 0 && large * 2 >= n)
            .count()
            >= 3
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn world(x: i32, y: i32, seed: u32) -> u8 {
        let mut z =
            seed ^ (x as u32).wrapping_mul(0x9E37_79B9) ^ (y as u32).wrapping_mul(0x85EB_CA6B);
        z ^= z >> 16;
        z = z.wrapping_mul(0x7FEB_352D);
        z ^= z >> 15;
        z = z.wrapping_mul(0x846C_A68B);
        z ^= z >> 16;
        23 + (z % 186) as u8
    }

    fn translated(width: u32, height: u32, x: i32, y: i32, seed: u32, exposure: u8) -> Vec<u8> {
        (0..height)
            .flat_map(|row| {
                (0..width).map(move |col| world(col as i32 - x, row as i32 - y, seed) + exposure)
            })
            .collect()
    }

    fn clip(width: u32, height: u32, fps: u32, frames: Vec<Vec<u8>>) -> DecodedMotion {
        DecodedMotion {
            width,
            height,
            fps,
            frames,
        }
    }

    fn assert_xy(sample: &MotionSample, x: i32, y: i32, width: u32, height: u32) {
        assert!(
            (sample.x - x as f32 / width as f32).abs() < 1.0e-6,
            "x={} does not correspond to {x} px on {width}",
            sample.x
        );
        assert!(
            (sample.y - y as f32 / height as f32).abs() < 1.0e-6,
            "y={} does not correspond to {y} px on {height}",
            sample.y
        );
    }

    #[test]
    fn fits_signed_two_axis_trajectory_and_measures_true_static() {
        let (w, h) = (160, 90);
        let trajectory = [(0, 0), (4, -3), (9, -1), (6, 2), (6, 2)];
        let frames = trajectory
            .iter()
            .enumerate()
            .map(|(i, &(x, y))| translated(w, h, x, y, 44, i as u8 * 3))
            .collect();
        let profile = fit(&clip(w, h, 12, frames), &AtomicBool::new(false)).unwrap();
        assert_eq!(profile.samples.len(), trajectory.len());
        assert_eq!(
            profile
                .samples
                .iter()
                .map(|sample| sample.at_ms)
                .collect::<Vec<_>>(),
            vec![0, 83, 167, 250, 333]
        );
        for (index, (sample, (x, y))) in profile.samples.iter().zip(trajectory).enumerate() {
            assert_xy(sample, x, y, w, h);
            if index == 0 {
                assert_eq!(sample.quality, MotionQuality::Anchor);
                assert_eq!(sample.confidence, 1.0);
            } else {
                assert_eq!(sample.quality, MotionQuality::Measured);
                assert!((0.9..=1.0).contains(&sample.confidence));
            }
        }
        let last = &profile.samples[4];
        let before = &profile.samples[3];
        assert_eq!((last.x, last.y), (before.x, before.y));
    }

    #[test]
    fn alternate_cfr_subsampling_keeps_the_same_path_at_common_ticks() {
        let (w, h) = (90, 54);
        let frames: Vec<_> = (0..=6)
            .map(|i| translated(w, h, 2 * i, -i, 51, 0))
            .collect();
        let faster = clip(w, h, 12, frames.clone());
        let slower = clip(w, h, 6, frames.into_iter().step_by(2).collect());
        let cancel = AtomicBool::new(false);
        let faster = fit(&faster, &cancel).unwrap();
        let slower = fit(&slower, &cancel).unwrap();
        assert_eq!(
            slower
                .samples
                .iter()
                .map(|sample| sample.at_ms)
                .collect::<Vec<_>>(),
            vec![0, 167, 333, 500]
        );
        for (fast, slow) in faster.samples.iter().step_by(2).zip(&slower.samples) {
            assert_eq!(fast.at_ms, slow.at_ms);
            assert_eq!((fast.x, fast.y), (slow.x, slow.y));
            assert_eq!(fast.quality, slow.quality);
        }
    }

    #[test]
    fn flat_repeats_are_unreliable_and_cut_holds_then_resumes_without_a_jump() {
        let (w, h) = (160, 90);
        let flat = vec![160; (w * h) as usize];
        let stripes: Vec<u8> = (0..h)
            .flat_map(|_| (0..w).map(|x| if x % 4 < 2 { 20 } else { 190 }))
            .collect();
        for no_evidence in [flat, stripes] {
            let profile = fit(
                &clip(w, h, 12, vec![no_evidence.clone(), no_evidence]),
                &AtomicBool::new(false),
            )
            .unwrap();
            let missing = &profile.samples[1];
            assert_eq!(missing.quality, MotionQuality::Unreliable);
            assert_eq!(missing.confidence, 0.0);
            assert_xy(missing, 0, 0, w, h);
        }

        let frames = [
            (0, 0, 13),
            (3, 1, 13),
            (6, 2, 13),
            (0, 0, 81_392), // Hard cut to an unrelated image.
            (-4, 2, 81_392),
            (-8, 4, 81_392),
        ]
        .into_iter()
        .map(|(x, y, seed)| translated(w, h, x, y, seed, 0))
        .collect();
        let profile = fit(&clip(w, h, 12, frames), &AtomicBool::new(false)).unwrap();
        assert_eq!(
            profile
                .samples
                .iter()
                .map(|sample| sample.quality)
                .collect::<Vec<_>>(),
            vec![
                MotionQuality::Anchor,
                MotionQuality::Measured,
                MotionQuality::Measured,
                MotionQuality::Cut,
                MotionQuality::Measured,
                MotionQuality::Measured,
            ]
        );
        assert_eq!(profile.samples[3].confidence, 0.0);
        for (sample, (x, y)) in
            profile
                .samples
                .iter()
                .zip([(0, 0), (3, 1), (6, 2), (6, 2), (2, 4), (-2, 6)])
        {
            assert_xy(sample, x, y, w, h);
        }
    }

    #[test]
    fn path_bound_holds_without_claiming_confidence_then_recovers() {
        let (w, h) = (80, 48);
        let offsets = (0..=28).map(|i| i * 6).chain([162]);
        let frames = offsets.map(|x| translated(w, h, x, 0, 321, 0)).collect();
        let profile = fit(&clip(w, h, 12, frames), &AtomicBool::new(false)).unwrap();
        assert_eq!(profile.samples.len(), 30);
        assert_xy(&profile.samples[26], 156, 0, w, h);
        for limited in &profile.samples[27..29] {
            assert_eq!(limited.quality, MotionQuality::Unreliable);
            assert_eq!(limited.confidence, 0.0);
            assert_xy(limited, 156, 0, w, h);
        }
        assert_eq!(profile.samples[29].quality, MotionQuality::Measured);
        assert_xy(&profile.samples[29], 150, 0, w, h);
        assert!(profile
            .samples
            .iter()
            .all(|sample| sample.x.abs() <= 2.0 && sample.y.abs() <= 2.0));
    }

    #[test]
    fn validates_luma_layout_input_caps_and_cancellation() {
        let frame = vec![100; 64 * 32];
        let frames = [&frame, &frame];
        let cancel = AtomicBool::new(false);
        for invalid in [
            clip(0, 32, 12, frames.into_iter().cloned().collect()),
            clip(321, 32, 12, frames.into_iter().cloned().collect()),
            clip(320, 181, 12, frames.into_iter().cloned().collect()),
            clip(64, 32, 0, frames.into_iter().cloned().collect()),
            clip(64, 32, 13, frames.into_iter().cloned().collect()),
            clip(64, 32, 12, vec![frame.clone()]),
            clip(64, 32, 12, vec![frame.clone(), vec![100; 64 * 32 - 1]]),
            clip(64, 32, 12, vec![frame.clone(), vec![100; 64 * 32 + 1]]),
            clip(64, 32, 12, vec![frame.clone(); MAX_MOTION_SAMPLES + 1]),
            clip(64, 32, 6, vec![frame.clone(); 50]),
        ] {
            assert!(fit(&invalid, &cancel).is_err());
        }
        let endpoint = clip(64, 32, 12, vec![frame.clone(); MAX_MOTION_SAMPLES]);
        let profile = fit(&endpoint, &cancel).unwrap();
        assert_eq!(profile.samples.last().unwrap().at_ms, 8_000);
        assert!(profile
            .samples
            .windows(2)
            .all(|pair| pair[0].at_ms < pair[1].at_ms));
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(
            fit(&endpoint, &cancel).unwrap_err().to_string(),
            "Motion analysis canceled"
        );
    }

    #[test]
    fn full_analysis_extent_and_cfr_window_keep_an_exact_drift_free_path() {
        let (w, h) = (320, 180);
        let frames = (0..96)
            .map(|i| translated(w, h, i, -i / 2, 91, 0))
            .collect();
        let decoded = clip(w, h, 12, frames);
        let started = Instant::now();
        let profile = fit(&decoded, &AtomicBool::new(false)).unwrap();
        eprintln!("96 luma frames at 320×180, 12 Hz: {:?}", started.elapsed());
        let end = profile.samples.last().unwrap();
        assert_eq!(end.at_ms, 7_917);
        assert_eq!(end.quality, MotionQuality::Measured);
        assert_xy(end, 95, -47, w, h);
        assert!(profile.samples[1..]
            .iter()
            .all(|sample| sample.quality == MotionQuality::Measured));
    }

    #[test]
    fn public_analysis_preserves_direction_and_clock_after_real_ffmpeg_resampling() {
        use crate::media::{command, MediaTools};
        use std::fs;

        let tools = MediaTools::discover().expect("install FFmpeg and ffprobe for render tests");
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("reference.gray");
        let source = dir.path().join("reference.mkv");
        let (w, h) = (160, 90);
        let reference: Vec<_> = (0..24)
            .flat_map(|i| {
                let mut frame = translated(w, h, i * 2, -i, 1_914, 0);
                // The exact decoded source-frame index is independently
                // readable from this corner tile. Do not assume Matroska's
                // millisecond PTS rounding always selects an even frame.
                for row in 0..8 {
                    let start = row * w as usize;
                    frame[start..start + 8].fill(24 + i as u8 * 8);
                }
                frame
            })
            .collect();
        fs::write(&raw, reference).unwrap();
        let generated = command(tools.ffmpeg())
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "rawvideo",
                "-pixel_format",
                "gray",
                "-video_size",
                "160x90",
                "-framerate",
                "24",
                "-i",
            ])
            .arg(&raw)
            .args(["-an", "-c:v", "ffv1", "-threads:v", "1", "-g", "1"])
            .arg(&source)
            .output()
            .unwrap();
        assert!(
            generated.status.success(),
            "{}",
            String::from_utf8_lossy(&generated.stderr)
        );

        let media = tools.probe(&source).unwrap();
        let decoded = crate::motion_dna_decode::decode_motion(
            &tools,
            &media,
            0,
            750,
            &AtomicBool::new(false),
        )
        .unwrap();
        let stride = decoded.width as usize;
        let markers: Vec<_> = decoded
            .frames
            .iter()
            .map(|pixels| {
                let code = pixels[2 * stride + 2];
                let marker = u32::from(code.saturating_sub(24)).div_ceil(8);
                let rounded = (u32::from(code.saturating_sub(24)) + 4) / 8;
                assert!(
                    marker <= 24 && code.abs_diff(24 + rounded as u8 * 8) <= 3,
                    "cannot identify original input frame from marker {code}"
                );
                rounded
            })
            .collect();
        let profile = crate::motion_dna::analyze(&tools, &media, 0, 750, &AtomicBool::new(false))
            .unwrap_or_else(|error| panic!("public analyze failed: {error:#}"));
        assert_eq!(
            profile
                .samples
                .iter()
                .map(|sample| sample.at_ms)
                .collect::<Vec<_>>(),
            vec![0, 83, 167, 250, 333, 417, 500, 583, 667]
        );
        profile.validate().unwrap();
        assert_eq!(markers[0], 0);
        for (index, sample) in profile.samples.iter().enumerate().skip(1) {
            assert_eq!(sample.quality, MotionQuality::Measured);
            let source_frame = markers[index] as i32;
            assert!(
                source_frame.abs_diff(2 * index as i32) <= 1,
                "grid sample {index} read source frame {source_frame}"
            );
            assert_xy(sample, 2 * source_frame, -source_frame, w, h);
        }
    }
}
