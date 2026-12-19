//! Optional editor-side baking of already measured XY motion into the
//! authored Program canvas. Presets and the compositor still use ordinary
//! Motion DNA v3 coefficients. Only the editor knows measurement provenance.
use crate::{
    motion_dna::MotionProfile,
    motion_dna_decode::{MOTION_HEIGHT, MOTION_WIDTH},
};
use anyhow::{ensure, Context, Result};

const MIN_ANALYSIS_SIDE: u32 = 64;
const MAX_CANVAS_SIDE: u32 = 8192;

/// Fractions of the authored canvas occupied by a centered, uniformly
/// contained analysis rectangle. Both are exactly 1 for equal aspects;
/// otherwise the longer-fit axis is exactly 1. No raster rounding is used.
pub fn fit_xy_factors(analysis_extent: [u32; 2], canvas: [u32; 2]) -> Result<[f64; 2]> {
    let [rw, rh] = analysis_extent;
    let [cw, ch] = canvas;
    ensure!(
        (MIN_ANALYSIS_SIDE..=MOTION_WIDTH).contains(&rw)
            && (MIN_ANALYSIS_SIDE..=MOTION_HEIGHT).contains(&rh),
        "Размер измерения Motion DNA должен быть от 64×64 до 320×180"
    );
    ensure!(
        (1..=MAX_CANVAS_SIDE).contains(&cw) && (1..=MAX_CANVAS_SIDE).contains(&ch),
        "Стороны холста Motion DNA должны быть в пределах 1–8192 пикселей"
    );

    let source = u64::from(rw) * u64::from(ch);
    let target = u64::from(rh) * u64::from(cw);
    // Compare exact cross-products before dividing. Both products are small
    // enough to convert to f64 exactly; only the one shrinking axis divides.
    Ok(match source.cmp(&target) {
        std::cmp::Ordering::Less => [source as f64 / target as f64, 1.0],
        std::cmp::Ordering::Equal => [1.0, 1.0],
        std::cmp::Ordering::Greater => [1.0, target as f64 / source as f64],
    })
}

/// Bake opt-in aspect fit into an ordinary v3 profile, without changing its
/// source clock, evidence, switches, zoom, roll or sampling. The caller must
/// supply a fresh authoritative full-frame analysis extent and the authored
/// canvas, not preview/proxy dimensions or a guess from an imported profile.
/// Binding strength is independent and is not part of this transform.
pub fn fit_xy_to_canvas(
    profile: &MotionProfile,
    analysis_extent: [u32; 2],
    canvas: [u32; 2],
) -> Result<MotionProfile> {
    let [fx, fy] = fit_xy_factors(analysis_extent, canvas)?;
    profile
        .validate()
        .context("Некорректный профиль Motion DNA")?;
    let similarity = profile
        .similarity
        .as_ref()
        .filter(|similarity| similarity.source_clock.is_some())
        .context("Для сохранения пропорций XY нужен измеренный профиль Motion DNA v3")?;
    ensure!(
        profile.has_measurement(),
        "В профиле Motion DNA нет надёжно измеренных пар кадров"
    );
    ensure!(
        similarity.translation_enabled
            && profile
                .samples
                .iter()
                .any(|sample| sample.x != 0.0 || sample.y != 0.0),
        "В профиле Motion DNA должно быть включено ненулевое движение XY"
    );

    let mut fitted = profile.clone();
    if fx == 1.0 && fy == 1.0 {
        return Ok(fitted);
    }
    // Preserve the exact neutral anchor (including signed zero) and each
    // unchanged axis. Round only the modified samples to their existing
    // f32 storage type, once. Quality labels never alter the path.
    for sample in fitted.samples.iter_mut().skip(1) {
        if fx != 1.0 {
            sample.x = (f64::from(sample.x) * fx) as f32;
        }
        if fy != 1.0 {
            sample.y = (f64::from(sample.y) * fy) as f32;
        }
    }
    fitted.validate()?;
    Ok(fitted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::motion_dna::{
        self, MotionBinding, MotionQuality, MotionSample, MotionSimilarity, MotionSourceClock,
        SimilaritySample, MAX_MOTION_AXIS,
    };

    fn profile() -> MotionProfile {
        let sample = |at_ms, x, y, confidence, quality| MotionSample {
            at_ms,
            x,
            y,
            confidence,
            quality,
        };
        let sim = |log2_zoom, roll_deg| SimilaritySample {
            log2_zoom,
            roll_deg,
        };
        MotionProfile {
            samples: vec![
                sample(0, -0.0, 0.0, 1.0, MotionQuality::Anchor),
                sample(100, 2.0, -2.0, 0.8125, MotionQuality::Measured),
                sample(234, -0.625, 0.75, 0.0, MotionQuality::Cut),
                sample(300, -0.0, -0.125, 0.0, MotionQuality::Unreliable),
                sample(434, -0.7, 1.5, 0.9375, MotionQuality::Measured),
            ],
            similarity: Some(MotionSimilarity {
                samples: vec![
                    sim(-0.0, 0.0),
                    sim(0.625, -27.125),
                    sim(-0.5, 44.0),
                    sim(0.125, -0.0),
                    sim(1.0, 60.0),
                ],
                translation_enabled: true,
                zoom_enabled: true,
                roll_enabled: false,
                source_clock: Some(MotionSourceClock {
                    time_base_num: 1001,
                    time_base_den: 30000,
                    first_pts: 17,
                    ticks: vec![0, 3, 7, 9, 13],
                }),
            }),
        }
    }

    #[test]
    fn exact_factors_for_both_aspect_directions_and_square() -> Result<()> {
        assert_eq!(fit_xy_factors([320, 180], [1920, 1080])?, [1.0, 1.0]);
        assert_eq!(fit_xy_factors([320, 180], [720, 1280])?, [1.0, 0.31640625]);
        assert_eq!(fit_xy_factors([135, 180], [1920, 1080])?, [0.421875, 1.0]);
        assert_eq!(fit_xy_factors([180, 180], [2048, 1024])?, [0.5, 1.0]);
        assert_eq!(fit_xy_factors([64, 64], [1, 1])?, [1.0, 1.0]);
        // Odd canvas and actual rounded analysis extent, not the decoder box.
        let [fx, fy] = fit_xy_factors([319, 179], [3191, 1790])?;
        assert_eq!(fy, 1.0);
        assert!(fx > 0.9996 && fx < 1.0);
        // Full allowed range of integer cross-products, including tiny canvas sides.
        assert_eq!(fit_xy_factors([64, 180], [8192, 1])?, [1.0 / 23040.0, 1.0]);
        assert_eq!(fit_xy_factors([320, 64], [1, 8192])?, [1.0, 1.0 / 40960.0]);
        Ok(())
    }

    #[test]
    fn fitted_displacements_keep_one_physical_scale() -> Result<()> {
        for (reference, canvas) in [
            ([320, 180], [720, 1280]),
            ([135, 180], [1920, 1080]),
            ([283, 179], [101, 403]),
            ([319, 179], [3191, 1790]),
        ] {
            let fractions = fit_xy_factors(reference, canvas)?;
            // Independent oracle: convert one reference displacement through
            // the minimum absolute pixel scale, not through an aspect ratio.
            let scale = (f64::from(canvas[0]) / f64::from(reference[0]))
                .min(f64::from(canvas[1]) / f64::from(reference[1]));
            for (axis, d) in [0.3125_f64, -0.6875].into_iter().enumerate() {
                let expected = d * f64::from(reference[axis]) * scale;
                let actual = d * fractions[axis] * f64::from(canvas[axis]);
                assert!((actual - expected).abs() < 1e-11, "{actual} != {expected}");
            }
        }
        Ok(())
    }

    #[test]
    fn geometry_outside_existing_limits_never_starts_fit() {
        for extent in [
            [0, 180],
            [63, 180],
            [320, 63],
            [321, 180],
            [320, 181],
            [u32::MAX, 180],
        ] {
            assert!(fit_xy_factors(extent, [1920, 1080]).is_err());
        }
        for extent in [
            [0, 1080],
            [1920, 0],
            [8193, 1],
            [1, 8193],
            [u32::MAX, u32::MAX],
        ] {
            assert!(fit_xy_factors([320, 180], extent).is_err());
        }
    }

    #[test]
    fn equal_aspect_is_byte_exact_and_anchor_never_changes() -> Result<()> {
        let raw = profile();
        let same = fit_xy_to_canvas(&raw, [320, 180], [1920, 1080])?;
        assert_eq!(serde_json::to_vec(&raw)?, serde_json::to_vec(&same)?);
        assert_eq!(raw.samples[0].x.to_bits(), (-0.0_f32).to_bits());
        for (source, canvas) in [([320, 180], [720, 1280]), ([135, 180], [1920, 1080])] {
            let fitted = fit_xy_to_canvas(&raw, source, canvas)?;
            assert_eq!(fitted.samples[0].x.to_bits(), raw.samples[0].x.to_bits());
            assert_eq!(fitted.samples[0].y.to_bits(), raw.samples[0].y.to_bits());
            assert_eq!(fitted.samples[3].x.to_bits(), (-0.0_f32).to_bits());
        }
        Ok(())
    }

    #[test]
    fn only_narrowed_axis_changes_in_real_v3_rows() -> Result<()> {
        let raw = profile();
        raw.validate()?;
        for (source, canvas, axis, factor) in [
            ([320, 180], [720, 1280], 1, 0.31640625_f64),
            ([135, 180], [1920, 1080], 0, 0.421875_f64),
        ] {
            let fitted = fit_xy_to_canvas(&raw, source, canvas)?;
            assert_ne!(raw, fitted);
            // Compare all non-XY data byte-for-byte, including signed zeros,
            // quality, real PTS, same key count and unrelated affine curves.
            let mut restored = fitted.clone();
            for (index, (got, prior)) in restored.samples.iter_mut().zip(&raw.samples).enumerate() {
                assert_eq!(fitted.curve_tick(index), raw.curve_tick(index));
                let [ex, ey] = if axis == 0 {
                    [(f64::from(prior.x) * factor) as f32, prior.y]
                } else {
                    [prior.x, (f64::from(prior.y) * factor) as f32]
                };
                assert_eq!(got.x.to_bits(), ex.to_bits());
                assert_eq!(got.y.to_bits(), ey.to_bits());
                assert!(got.x.abs() <= MAX_MOTION_AXIS && got.y.abs() <= MAX_MOTION_AXIS);
                got.x = prior.x;
                got.y = prior.y;
            }
            assert_eq!(serde_json::to_vec(&restored)?, serde_json::to_vec(&raw)?);
        }
        Ok(())
    }

    #[test]
    fn invalid_unmeasured_legacy_or_disabled_xy_refused_even_at_equal_aspect() {
        for edit in [
            (|p: &mut MotionProfile| p.similarity = None) as fn(&mut MotionProfile),
            |p| p.similarity.as_mut().unwrap().source_clock = None,
            |p| p.similarity.as_mut().unwrap().translation_enabled = false,
            |p| {
                for sample in &mut p.samples[1..] {
                    sample.x = 0.0;
                    sample.y = -0.0;
                }
            },
            |p| {
                for sample in &mut p.samples[1..] {
                    sample.confidence = 0.0;
                }
            },
            |p| p.samples[1].x = f32::NAN,
            |p| p.samples[1].y = f32::INFINITY,
            |p| p.samples[1].x = MAX_MOTION_AXIS + 0.01,
            |p| p.samples[1].at_ms -= 1,
            |p| p.samples[0].x = 0.001,
            |p| {
                let similarity = p.similarity.as_mut().unwrap();
                similarity.samples.truncate(similarity.samples.len() - 1);
            },
            |p| {
                p.similarity
                    .as_mut()
                    .unwrap()
                    .source_clock
                    .as_mut()
                    .unwrap()
                    .ticks[2] = 3;
            },
        ] {
            let mut profile = profile();
            edit(&mut profile);
            assert!(fit_xy_to_canvas(&profile, [320, 180], [1920, 1080]).is_err());
        }
    }

    #[test]
    fn fitted_profile_round_trips_as_ordinary_v3_with_independent_strength() -> Result<()> {
        let raw = MotionBinding {
            profile: profile(),
            strength: 1.8125,
        };
        let fitted = MotionBinding {
            profile: fit_xy_to_canvas(&raw.profile, [320, 180], [720, 1280])?,
            strength: raw.strength,
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("baked-xy.kmotion");
        motion_dna::write_new(&path, &fitted.profile)?;
        let bytes = std::fs::read(&path)?;
        let wire: serde_json::Value = serde_json::from_slice(&bytes)?;
        assert_eq!(wire["version"], 3);
        assert_eq!(wire["profile"].as_object().unwrap().len(), 2);
        let reopened = MotionBinding {
            profile: motion_dna::read(&path)?,
            strength: raw.strength,
        };
        reopened.validate()?;
        assert_eq!(fitted, reopened);
        assert_eq!(reopened.strength.to_bits(), raw.strength.to_bits());
        assert_ne!(raw.profile, reopened.profile);
        assert_eq!(raw.profile.source_clock(), reopened.profile.source_clock());
        Ok(())
    }
}
