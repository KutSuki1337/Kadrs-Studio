//! Source-selected rectangular XY motion as an ordinary observed-PTS profile.
//! Measurement evidence and the source locator stay transient. This does not
//! identify a semantic subject or change the existing target retiming policy.

use crate::{
    media::MediaTools,
    model::Media,
    motion_dna::{
        MotionProfile, MotionQuality, MotionSample, MotionSimilarity, MotionSourceClock,
        SimilaritySample, MAX_MOTION_SAMPLES,
    },
    motion_dna_decode::{DecodedMotionPts, MOTION_FPS, MOTION_HEIGHT, MOTION_WIDTH},
    motion_dna_roi_fit::{fit_subject_roi, SubjectRoiPoint},
    motion_dna_roi_source::decode_subject_roi,
};
use anyhow::{ensure, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};

pub use crate::motion_dna_roi_fit::SubjectRoi;
pub use crate::motion_dna_roi_source::{load_subject_roi_anchor, SubjectRoiAnchor};

const MIN_SELECTED: usize = 4;
const MAX_GAP_MS: u32 = 125;

/// Track one fixed user-selected rectangle on the verified first real image.
/// A later replacement, missing observation, gap, occlusion or lost fit does
/// not produce a partial profile. Exact relative ticks come from decoded PTS;
/// the saved numbers are ordinary XY samples, not source or ROI identity.
/// Transfer uses the existing normalized target-local first-to-last curve.
pub fn analyze_subject_roi(
    tools: &MediaTools,
    media: &Media,
    start_ms: u64,
    duration_ms: u64,
    anchor: &SubjectRoiAnchor,
    roi: SubjectRoi,
    cancel: &AtomicBool,
) -> Result<MotionProfile> {
    check_cancel(cancel)?;
    let observed = decode_subject_roi(tools, media, start_ms, duration_ms, anchor, cancel)
        .context("Не удалось подтвердить реальные кадры выбранной области Motion DNA")?;
    let clock = observed_clock(&observed, duration_ms)?;
    roi.validate(observed.decoded.width, observed.decoded.height)?;
    check_cancel(cancel)?;
    let points = fit_subject_roi(&observed, roi, cancel)
        .context("Выбранную область не удалось проследить на всём интервале")?;
    let profile = profile_from_points(
        observed.decoded.width,
        observed.decoded.height,
        clock,
        &points,
        cancel,
    )?;
    check_cancel(cancel)?;
    // The decoder sealed input + first image during decode. Tracking can
    // take longer; do not publish results of a source changed in between.
    anchor.verify_subject_roi_source(media, start_ms, duration_ms)?;
    check_cancel(cancel)?;
    Ok(profile)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Анализ выбранной области Motion DNA отменён"
    );
    Ok(())
}

fn observed_clock(observed: &DecodedMotionPts, duration_ms: u64) -> Result<MotionSourceClock> {
    let decoded = &observed.decoded;
    ensure!(
        (1..=MOTION_WIDTH).contains(&decoded.width)
            && (1..=MOTION_HEIGHT).contains(&decoded.height)
            && decoded.fps == MOTION_FPS
            && (MIN_SELECTED..=MAX_MOTION_SAMPLES).contains(&observed.pts.len())
            && decoded.frames.len() == observed.pts.len(),
        "Нужны 4–{MAX_MOTION_SAMPLES} реальных кадров области, каждый со своей отметкой времени"
    );
    ensure!(
        decoded
            .frames
            .iter()
            .all(|frame| frame.len() == (decoded.width * decoded.height) as usize),
        "Размер изображения области изменился во время анализа"
    );
    let clock = MotionSourceClock::from_observed_pts(
        observed.time_base_num,
        observed.time_base_den,
        &observed.pts,
    )?;
    let last = *observed
        .pts
        .last()
        .context("Нет последнего кадра области")? as u128;
    let num = u128::from(clock.time_base_num);
    let den = u128::from(clock.time_base_den);
    ensure!(
        last * num * 1000 < u128::from(duration_ms) * den,
        "Последний кадр находится за выбранным полуоткрытым интервалом"
    );
    ensure!(
        clock.ticks.windows(2).enumerate().all(|(i, pair)| {
            u128::from(pair[1] - pair[0]) * num * 24 >= den
                && clock.gap_at_most_ms(i, i + 1, MAX_GAP_MS)
        }),
        "Между кадрами области должен быть непрерывный шаг от 1/24 секунды до 125 мс"
    );
    Ok(clock)
}

fn profile_from_points(
    width: u32,
    height: u32,
    clock: MotionSourceClock,
    points: &[SubjectRoiPoint],
    cancel: &AtomicBool,
) -> Result<MotionProfile> {
    check_cancel(cancel)?;
    ensure!(
        (1..=MOTION_WIDTH).contains(&width)
            && (1..=MOTION_HEIGHT).contains(&height)
            && (MIN_SELECTED..=MAX_MOTION_SAMPLES).contains(&points.len())
            && clock.ticks.len() == points.len(),
        "Движение области подтверждено не на всех выбранных кадрах"
    );
    let origin = &points[0];
    ensure!(
        origin.dx == 0 && origin.dy == 0 && origin.confidence == 1.0,
        "Первый кадр выбранной области должен быть нулевой точкой"
    );
    let mut samples = Vec::with_capacity(points.len());
    for (index, point) in points.iter().enumerate() {
        check_cancel(cancel)?;
        ensure!(
            point.confidence > 0.0 && point.confidence <= 1.0,
            "Не удалось подтвердить положение выбранной области на кадре {}",
            index + 1
        );
        samples.push(MotionSample {
            at_ms: clock.display_ms(index),
            x: (f64::from(point.dx) / f64::from(width)) as f32,
            y: (f64::from(point.dy) / f64::from(height)) as f32,
            confidence: point.confidence,
            quality: if index == 0 {
                MotionQuality::Anchor
            } else {
                MotionQuality::Measured
            },
        });
    }
    let profile = MotionProfile {
        samples,
        similarity: Some(MotionSimilarity {
            samples: vec![
                SimilaritySample {
                    log2_zoom: 0.0,
                    roll_deg: 0.0
                };
                points.len()
            ],
            translation_enabled: true,
            zoom_enabled: false,
            roll_enabled: false,
            source_clock: Some(clock),
        }),
    };
    profile
        .validate()
        .context("Недействительный XY-профиль выбранной области")?;
    check_cancel(cancel)?;
    Ok(profile)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        catalog_portable::{verify_portable_copy, write_portable_copy},
        compose,
        media::command,
        motion_dna::{self, MotionBinding},
        motion_dna_decode::DecodedMotion,
        motion_dna_transfer,
        timeline::{Overlay, Timeline},
    };
    use std::{fs, io::Write, path::Path, process::Output};

    fn source(pts: Vec<i64>) -> DecodedMotionPts {
        DecodedMotionPts {
            decoded: DecodedMotion {
                width: 288,
                height: 160,
                fps: 12,
                frames: vec![vec![50; 288 * 160]; pts.len()],
            },
            time_base_num: 1,
            time_base_den: 12_000,
            pts,
        }
    }

    fn points() -> [SubjectRoiPoint; 4] {
        [
            SubjectRoiPoint {
                dx: 0,
                dy: 0,
                confidence: 1.0,
            },
            SubjectRoiPoint {
                dx: 9,
                dy: -4,
                confidence: 0.92,
            },
            SubjectRoiPoint {
                dx: -18,
                dy: 12,
                confidence: 0.78,
            },
            SubjectRoiPoint {
                dx: 36,
                dy: -12,
                confidence: 0.85,
            },
        ]
    }

    #[test]
    fn profile_honors_irregular_ticks_independent_axes_corner_and_endpoint() -> Result<()> {
        let cancel = AtomicBool::new(false);
        let track = points();
        let profile = profile_from_points(
            288,
            160,
            observed_clock(&source(vec![13, 1014, 2475, 3079]), 300)?,
            &track,
            &cancel,
        )?;
        let clock = profile.source_clock().unwrap();
        assert_eq!(clock.first_pts, 13);
        assert_eq!(clock.ticks, [0, 1001, 2462, 3066]);
        assert_eq!(
            profile.samples.iter().map(|p| p.at_ms).collect::<Vec<_>>(),
            [0, 83, 205, 256]
        );
        assert!((profile.samples[1].x - 9.0 / 288.0).abs() < 1e-7);
        assert!((profile.samples[1].y - (-4.0 / 160.0)).abs() < 1e-7);
        assert!(profile.samples[1..]
            .iter()
            .all(|p| p.quality == MotionQuality::Measured));

        let similarity = profile.similarity.as_ref().unwrap();
        assert!(
            similarity.translation_enabled && !similarity.zoom_enabled && !similarity.roll_enabled
        );
        assert!(similarity
            .samples
            .iter()
            .all(|p| p.log2_zoom == 0.0 && p.roll_deg == 0.0));

        let binding = MotionBinding {
            profile,
            strength: 1.0,
        };
        let cross = motion_dna_transfer::sample(&binding, 1001.0 / 3066.0);
        let halfway = motion_dna_transfer::sample(&binding, 0.5);
        let a = (1533.0 - 1001.0) / (2462.0 - 1001.0);
        let expected = [(9.0 - 27.0 * a) / 288.0, (-4.0 + 16.0 * a) / 160.0];
        assert!((cross[0] - 9.0 / 288.0).abs() < 1e-7);
        assert!((cross[1] + 4.0 / 160.0).abs() < 1e-7);
        assert!((halfway[0] - expected[0]).abs() < 1e-7);
        assert!((halfway[1] - expected[1]).abs() < 1e-7);
        assert_eq!(motion_dna_transfer::sample(&binding, -1.0), [0.0, 0.0]);
        assert_eq!(
            motion_dna_transfer::sample(&binding, 1.0),
            motion_dna_transfer::sample(&binding, 20.0)
        );
        Ok(())
    }

    #[test]
    fn reject_clock_and_fit_truncation_without_fabricating_rows() -> Result<()> {
        let mut observed = source(vec![13, 1014, 2475, 3079]);
        let cancel = AtomicBool::new(false);
        let clock = observed_clock(&observed, 300)?;
        let mut partial = points();
        assert!(profile_from_points(288, 160, clock.clone(), &partial[..3], &cancel).is_err());
        partial[3].confidence = f32::NAN;
        assert!(profile_from_points(288, 160, clock.clone(), &partial, &cancel).is_err());
        partial[3].confidence = 0.0;
        assert!(profile_from_points(288, 160, clock.clone(), &partial, &cancel).is_err());
        let mut stationary = points();
        for row in &mut stationary {
            row.dx = 0;
            row.dy = 0;
        }
        let still = profile_from_points(288, 160, clock, &stationary, &cancel)?;
        assert!(still.has_measurement());
        assert!(!MotionBinding {
            profile: still,
            strength: 1.0
        }
        .is_active());

        assert!(observed_clock(&observed, 256).is_err()); // last actual PTS is after OUT
        observed.pts[3] = 4200;
        assert!(observed_clock(&observed, 400).is_err()); // gap > 125ms
        observed.pts[3] = 2500;
        assert!(observed_clock(&observed, 400).is_err()); // too closely spaced
        observed.pts.pop();
        assert!(observed_clock(&observed, 400).is_err()); // no invented tail
        Ok(())
    }

    fn ffmpeg_ok(output: Output) -> Result<Vec<u8>> {
        ensure!(
            output.status.success(),
            "FFmpeg fixture failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output.stdout)
    }

    fn shade(x: u32, y: u32, key: u32) -> u8 {
        let mut seed = key ^ x.wrapping_mul(0x9e3779b1) ^ y.wrapping_mul(0x85ebca77);
        seed ^= seed >> 15;
        seed = seed.wrapping_mul(0xc2b2ae3d);
        seed ^= seed >> 16;
        25 + (seed % 202) as u8
    }

    fn genuine_source(
        tools: &MediaTools,
        root: &Path,
        name: &str,
        disappear: bool,
    ) -> Result<Media> {
        const W: usize = 320;
        const H: usize = 180;
        let raw = root.join(format!("{name}.gray"));
        let target = root.join(format!("{name}.mp4"));
        let mut file = fs::File::create(&raw)?;
        let mut frame = vec![0u8; W * H];
        for n in 0..30 {
            let (left, top) = (95 + 2 * n, 36 + n);
            for y in 0..H {
                for x in 0..W {
                    frame[y * W + x] = if (!disappear || n < 22)
                        && (left..left + 82).contains(&x)
                        && (top..top + 74).contains(&y)
                    {
                        shade(((x - left) / 2) as u32, ((y - top) / 2) as u32, 0x2570)
                    } else {
                        shade(
                            ((x + 140 - 3 * n) / 2) as u32,
                            ((y + 20 + n) / 2) as u32,
                            0x7313,
                        )
                    };
                }
            }
            file.write_all(&frame)?;
        }
        drop(file);
        ffmpeg_ok(
            command(tools.ffmpeg())
                .args([
                    "-v",
                    "error",
                    "-nostdin",
                    "-f",
                    "rawvideo",
                    "-pixel_format",
                    "gray",
                    "-video_size",
                    "320x180",
                    "-framerate",
                    "24",
                    "-i",
                ])
                .arg(&raw)
                .args([
                    "-vf",
                    "setsar=1,format=yuv420p",
                    "-c:v",
                    "libx264",
                    "-threads",
                    "1",
                    "-crf",
                    "0",
                    "-video_track_timescale",
                    "24000",
                    "-an",
                ])
                .arg(&target)
                .output()?,
        )?;
        fs::remove_file(raw)?;
        tools.probe(&target)
    }

    fn solid(tools: &MediaTools, root: &Path, color: &str, dims: &str) -> Result<Media> {
        let target = root.join(format!("{color}.mp4"));
        ffmpeg_ok(
            command(tools.ffmpeg())
                .args(["-v", "error", "-nostdin", "-f", "lavfi", "-i"])
                .arg(format!("color=c={color}:s={dims}:r=24:d=1"))
                .args(["-c:v", "libx264", "-threads", "1", "-crf", "0", "-an"])
                .arg(&target)
                .output()?,
        )?;
        tools.probe(&target)
    }

    #[test]
    fn genuine_trimmed_roi_to_path_free_preset_and_portable_render() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let tools = MediaTools::discover()?;
        let source = genuine_source(&tools, dir.path(), "roi-reference", false)?;
        let cancel = AtomicBool::new(false);
        let lost = genuine_source(&tools, dir.path(), "drop-last-physical-donor", true)?;
        let roi = SubjectRoi {
            x0: 124,
            y0: 56,
            x1: 178,
            y1: 106,
        };
        let ruined = load_subject_roi_anchor(&tools, &lost, 250, 750, &cancel)?;
        assert!(analyze_subject_roi(&tools, &lost, 250, 750, &ruined, roi, &cancel).is_err());
        let anchor = load_subject_roi_anchor(&tools, &source, 250, 750, &cancel)?;
        assert!(analyze_subject_roi(&tools, &source, 251, 749, &anchor, roi, &cancel).is_err());
        let profile = analyze_subject_roi(&tools, &source, 250, 750, &anchor, roi, &cancel)?;
        let clock = profile.source_clock().unwrap();
        assert_eq!(profile.samples.len(), 9);
        // Fixture holds exactly 2 px right and 1 px down per physical picture:
        // ref starts at original ordinal 6 and selects 6, 8, ..., 22.
        for (i, sample) in profile.samples.iter().enumerate() {
            assert!(
                (sample.x * 320.0 - 4.0 * i as f32).abs() <= 1.0,
                "{i}: {sample:?}"
            );
            assert!(
                (sample.y * 180.0 - 2.0 * i as f32).abs() <= 1.0,
                "{i}: {sample:?}"
            );
            assert_eq!(
                u128::from(clock.ticks[i]) * u128::from(clock.time_base_num) * 12,
                i as u128 * u128::from(clock.time_base_den)
            );
        }

        let preset = dir.path().join("observed.xy.kmotion");
        motion_dna::write_new(&preset, &profile)?;
        assert_eq!(motion_dna::read(&preset)?, profile);
        let bytes = fs::read(&preset)?;
        let wire: serde_json::Value = serde_json::from_slice(&bytes)?;
        assert_eq!(wire["version"], 3);
        assert!(!String::from_utf8(bytes)?.contains("roi-reference"));
        assert!(wire["profile"].get("roi").is_none());

        let base = solid(&tools, dir.path(), "blue", "160x90")?;
        let accent = solid(&tools, dir.path(), "red", "64x40")?;
        let mut timeline = Timeline::default();
        timeline.base.width = 160;
        timeline.base.height = 90;
        timeline.base.fps = 24;
        timeline.append_video(base.clone())?;
        let id = timeline.fresh_id()?;
        timeline.overlays.push(Overlay {
            id,
            media: accent.clone(),
            in_ms: 0,
            out_ms: 750,
            start_ms: 125,
            x: 0.25,
            y: 0.25,
            width: 0.30,
            opacity: 1.0,
        });
        let plain = timeline.clone();
        let binding = MotionBinding {
            profile,
            strength: 1.0,
        };
        timeline.set_motion_binding(id, Some(binding.clone()))?;
        let mut removed = timeline.clone();
        removed.set_motion_binding(id, None)?;
        assert_eq!(removed, plain);
        let project = dir.path().join("motion.kadrs");
        timeline.save(&project)?;
        let reopened = Timeline::load(&project)?;
        assert_eq!(reopened.motion_binding(id), Some(&binding));
        assert!(!fs::read_to_string(project)?.contains("roi-reference"));
        let package = dir.path().join("Portable");
        assert_eq!(write_portable_copy(&reopened, &package, &cancel)?.assets, 2);
        let moved = dir.path().join("Moved Portable");
        fs::rename(package, &moved)?;
        for (original, hidden) in [
            (&source.path, "reference-hidden.mp4"),
            (&base.path, "picture-hidden.mp4"),
            (&accent.path, "v2-hidden.mp4"),
        ] {
            fs::rename(original, dir.path().join(hidden))?;
        }
        let applied = Timeline::load(&verify_portable_copy(&moved, &cancel)?.project_file)?;
        assert_eq!(applied.motion_binding(id), Some(&binding));
        let rendering = dir.path().join("render.mp4");
        compose::render(&tools, &applied, &rendering, |_| {})?;
        let pixels = ffmpeg_ok(
            command(tools.ffmpeg())
                .args(["-v", "error", "-nostdin", "-i"])
                .arg(rendering)
                .args([
                    "-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1",
                ])
                .output()?,
        )?;
        let stride = 160 * 90 * 3;
        assert_eq!(pixels.len(), stride * 24);
        let bright_red_origin = |ordinal: usize| {
            let mut origin = None::<(i32, i32)>;
            for (i, p) in pixels[ordinal * stride..(ordinal + 1) * stride]
                .chunks_exact(3)
                .enumerate()
            {
                if p[0] > 160 && p[1] < 90 && p[2] < 90 {
                    let candidate = ((i % 160) as i32, (i / 160) as i32);
                    origin = Some(origin.map_or(candidate, |prior| {
                        (prior.0.min(candidate.0), prior.1.min(candidate.1))
                    }));
                }
            }
            origin
        };
        assert_eq!(bright_red_origin(2), None);
        assert_eq!(bright_red_origin(21), None);
        let first = bright_red_origin(3).context("V2 first physical frame")?;
        let mid = bright_red_origin(11).context("V2 midpoint")?;
        let last = bright_red_origin(20).context("V2 last physical frame")?;
        assert!(
            (mid.0 - first.0 - 8).abs() <= 2 && (mid.1 - first.1 - 4).abs() <= 2,
            "{first:?} -> {mid:?}"
        );
        assert!(
            (last.0 - first.0 - 16).abs() <= 2 && (last.1 - first.1 - 8).abs() <= 2,
            "{first:?} -> {last:?}"
        );
        Ok(())
    }
}
