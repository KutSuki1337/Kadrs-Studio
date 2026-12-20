//! Plan one exact physical Mix A/B midpoint from one chosen marker.
//! This has no timeline membership, source I/O, rendering or edit authority.

use crate::{
    foundation::graph::{PublishedCurveKey, PublishedField, TransitionPreset},
    rhythm::{BeatMarker, MAX_BEAT_MARKER_SAMPLE, RHYTHM_SAMPLE_RATE},
};
use anyhow::{ensure, Context, Result};

const MIN_SEAM_FRAMES: u64 = 4;
const MAX_SEAM_FRAMES: u64 = 64;
const FULL_PHASE: u16 = 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BeatPhaseAnchor {
    /// Visible zero-based Program picture ordinal, not milliseconds.
    pub frame: u64,
    pub seam_frame: u64,
    pub seam_frames: u64,
    pub frame_sample: u64,
    /// The chosen picture's 48 kHz start minus the unchanged marker sample.
    pub delta_samples: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BeatPhasePlan {
    pub marker: BeatMarker,
    pub anchor: BeatPhaseAnchor,
    pub preset: TransitionPreset,
}

/// Construct an ordinary detached v5 direct Mix curve. `seam_start` and
/// `seam_frames` must come from the physical Program and its actual overlap;
/// both the saved marker membership and review/apply stay with the caller.
pub fn plan_beat_phase(
    original: &TransitionPreset,
    marker: BeatMarker,
    fps: u32,
    seam_start: u64,
    seam_frames: u64,
) -> Result<BeatPhasePlan> {
    let anchor = choose_anchor(marker, fps, seam_start, seam_frames)?;
    original
        .validate()
        .context("Нужен сохранённый корректный граф Mix A/B")?;
    let [published] = original.published.as_slice() else {
        anyhow::bail!("Для привязки нужен один опубликованный прямой Mix A/B");
    };
    let field = PublishedField::ConstantValue;
    ensure!(
        published.field == field && original.can_animate_published(published.node, field),
        "К ритму можно привязать только прямой Mix A/B; перо, удержание и Weight Combine не поддерживаются"
    );
    let base = original
        .published_value(published.node, field)
        .context("Не найдено значение Mix A/B")?;
    let old = original.animation.as_ref();
    ensure!(
        old.map_or(base == 0.5, |animation| canonical_midpoint_shape(
            &animation.keys
        )),
        "Уже задана другая форма Mix A/B: используйте обычный редактор кривой"
    );

    ensure!(
        old.and_then(|curve| curve.sample_frame(anchor.seam_frame, anchor.seam_frames))
            != Some(0.5),
        "На выбранном кадре этот Mix A/B уже совмещён с ритмом"
    );

    // Keep the entire before/after ramp, with one *visible ordinal* at 50%.
    // If an exact normalized permille is impossible, an adjacent pair of
    // equal knots brackets that picture without ever holding another one.
    let numerator = anchor.seam_frame * u64::from(FULL_PHASE);
    let n = anchor.seam_frames;
    let mut keys = Vec::with_capacity(4);
    keys.push(key(0, 0.0));
    keys.push(key(u16::try_from(numerator / n)?, 0.5));
    if numerator % n != 0 {
        keys.push(key(u16::try_from(numerator.div_ceil(n))?, 0.5));
    }
    keys.push(key(FULL_PHASE, 1.0));
    let mut preset = original.clone();
    preset.set_published_animation(published.node, field, Some(keys))?;
    let curve = preset
        .animation
        .as_ref()
        .context("Не создана кривая Mix A/B")?;
    // Use the canonical evaluator, never pretend a normalized decimal is
    // a frame. Endpoints are checked too (N is virtual, not visible).
    for i in 0..=n {
        let weight = curve
            .sample_frame(i, n)
            .context("Не удалось прочитать фазу Mix A/B")?;
        let is_expected = match i {
            0 => weight == 0.0,
            i if i == n => weight == 1.0,
            i if i < anchor.seam_frame => weight < 0.5,
            i if i == anchor.seam_frame => weight == 0.5,
            _ => weight > 0.5,
        };
        ensure!(
            is_expected,
            "Mix A/B не даёт один точный кадр 50% на выбранной фазе"
        );
    }
    Ok(BeatPhasePlan {
        marker,
        anchor,
        preset,
    })
}

fn choose_anchor(marker: BeatMarker, fps: u32, start: u64, n: u64) -> Result<BeatPhaseAnchor> {
    ensure!(
        matches!(fps, 24 | 60 | 120),
        "Привязка Mix A/B поддерживает 24, 60 и 120 кадров/с"
    );
    ensure!(
        (MIN_SEAM_FRAMES..=MAX_SEAM_FRAMES).contains(&n),
        "Для привязки нужен стык от {MIN_SEAM_FRAMES} до {MAX_SEAM_FRAMES} кадров"
    );
    ensure!(
        marker.id != 0 && marker.sample <= MAX_BEAT_MARKER_SAMPLE,
        "Некорректный номер или отсчёт метки ритма"
    );
    let per = u64::from(RHYTHM_SAMPLE_RATE / fps);
    let first = start
        .checked_mul(per)
        .context("Переполнение такта начала стыка")?;
    let end = start
        .checked_add(n)
        .and_then(|frame| frame.checked_mul(per))
        .context("Переполнение такта конца стыка")?;
    ensure!(
        marker.sample > first && marker.sample < end,
        "Метка ритма должна лежать внутри стыка"
    );
    let offset = marker.sample - first;
    let (left, rem) = (offset / per, offset % per);
    ensure!(
        2 * rem != per,
        "Метка находится ровно посередине между двумя кадрами"
    );
    let seam_frame = left + u64::from(2 * rem > per);
    ensure!(
        (1..n).contains(&seam_frame),
        "Ближайший кадр находится на границе или вне стыка"
    );
    let frame = start + seam_frame;
    let frame_sample = frame * per;
    let delta_samples = i64::try_from(i128::from(frame_sample) - i128::from(marker.sample))?;
    Ok(BeatPhaseAnchor {
        frame,
        seam_frame,
        seam_frames: n,
        frame_sample,
        delta_samples,
    })
}

fn key(at_permille: u16, value: f32) -> PublishedCurveKey {
    PublishedCurveKey { at_permille, value }
}

fn canonical_midpoint_shape(keys: &[PublishedCurveKey]) -> bool {
    if !keys
        .first()
        .is_some_and(|k| k.at_permille == 0 && k.value.to_bits() == 0.0_f32.to_bits())
        || !keys
            .last()
            .is_some_and(|k| k.at_permille == FULL_PHASE && k.value == 1.0)
    {
        return false;
    }
    // Times and bounds were already checked by the existing graph validator.
    match keys {
        [_, _] => true,
        [_, middle, _] => middle.value == 0.5,
        [_, left, right, _] => {
            left.value == 0.5 && right.value == 0.5 && left.at_permille + 1 == right.at_permille
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foundation::graph::{
        GraphNodeKind, HoldRect, NodeId, OutgoingHold, PublishedParameter,
        ANIMATED_CONSTANT_PRESET_VERSION,
    };

    fn beat(sample: u64) -> BeatMarker {
        BeatMarker { id: 17, sample }
    }

    fn with_mix(keys: Vec<PublishedCurveKey>) -> Result<TransitionPreset> {
        let mut preset = TransitionPreset::keyframed_mix();
        preset.set_published_animation(NodeId(3), PublishedField::ConstantValue, Some(keys))?;
        Ok(preset)
    }

    #[test]
    fn full_small_lattice_has_exactly_one_physical_midpoint_at_all_rates() -> Result<()> {
        let base = TransitionPreset::keyframed_mix();
        let mut integral = 0;
        let mut fractional = 0;
        for (fps, per) in [(24, 2000), (60, 800), (120, 400)] {
            for n in 4..=64 {
                for i in 1..n {
                    let start = 71;
                    // Audit an independently known off-grid marker on either
                    // side of the intended frame, including a 1-sample slack
                    // from an exact nearest-neighbour tie.
                    let physical = (start + i) * per;
                    let distance = per / 2 - 1;
                    let (sample, delta_samples) = if i % 2 == 0 {
                        (physical - distance, distance as i64)
                    } else {
                        (physical + distance, -(distance as i64))
                    };
                    let plan = plan_beat_phase(&base, beat(sample), fps, start, n)?;
                    assert_eq!(plan.marker, beat(sample));
                    assert_eq!(
                        plan.anchor,
                        BeatPhaseAnchor {
                            frame: start + i,
                            seam_frame: i,
                            seam_frames: n,
                            frame_sample: physical,
                            delta_samples,
                        }
                    );
                    assert_eq!(plan.preset.version, ANIMATED_CONSTANT_PRESET_VERSION);
                    let curve = plan.preset.animation.as_ref().unwrap();
                    // An independent integer bracket: the numerator lies
                    // inside one tick product or between two adjacent ones.
                    let lo = u64::from(curve.keys[1].at_permille);
                    let hi = u64::from(curve.keys[curve.keys.len() - 2].at_permille);
                    if lo == hi {
                        integral += 1;
                        assert_eq!(lo * n, 1000 * i);
                    } else {
                        fractional += 1;
                        assert_eq!(hi - lo, 1);
                        assert!(lo * n < 1000 * i && 1000 * i < hi * n);
                    }
                    let count = (0..n)
                        .filter(|&k| curve.sample_frame(k, n) == Some(0.5))
                        .count();
                    assert_eq!(count, 1);
                    assert_eq!(curve.sample_frame(i, n), Some(0.5));
                    assert_eq!(curve.sample_frame(0, n), Some(0.0));
                    assert_eq!(curve.sample_frame(n, n), Some(1.0));
                    assert!(curve.sample_frame(i - 1, n).unwrap() < 0.5);
                    assert!(curve.sample_frame(i + 1, n).unwrap() > 0.5);
                }
            }
        }
        assert_eq!((integral, fractional), (801, 5238));
        Ok(())
    }

    #[test]
    fn refuses_ties_near_outside_frame_and_integer_overflow_without_clamp() -> Result<()> {
        let original = TransitionPreset::keyframed_mix();
        for (fps, per) in [(24, 2_000), (60, 800), (120, 400)] {
            let start = 17;
            let n = 11;
            let first = start * per;
            let last = (start + n) * per;
            for sample in [
                first - 1,
                first,
                first + 1,
                first + per / 2,
                first + 5 * per + per / 2,
                last - per / 2,
                last - 1,
                last,
                last + 1,
            ] {
                assert!(
                    plan_beat_phase(&original, beat(sample), fps, start, n).is_err(),
                    "accepted {fps} sample {sample}"
                );
            }
            let sample = first + 3 * per;
            let exact = plan_beat_phase(&original, beat(sample), fps, start, n)?.anchor;
            assert_eq!(exact.frame, 20);
            assert_eq!(exact.frame_sample, sample);
            assert_eq!(exact.delta_samples, 0);
            for bad_n in [0, 3, 65, u64::MAX] {
                assert!(plan_beat_phase(&original, beat(sample), fps, start, bad_n).is_err());
            }
            assert!(plan_beat_phase(&original, beat(sample), fps, u64::MAX, n).is_err());
            assert!(
                plan_beat_phase(&original, BeatMarker { id: 0, sample }, fps, start, n).is_err()
            );
        }
        assert!(plan_beat_phase(&original, beat(MAX_BEAT_MARKER_SAMPLE + 1), 120, 0, 8).is_err());
        for bad_fps in [0, 25, 30, 59, 144, u32::MAX] {
            assert!(plan_beat_phase(&original, beat(4_000), bad_fps, 0, 8).is_err());
        }
        Ok(())
    }

    #[test]
    fn retargets_only_known_mix_shape_and_preserves_static_graph_bytes() -> Result<()> {
        let mut original = with_mix(vec![key(0, 0.0), key(1000, 1.0)])?;
        let field = PublishedField::ConstantValue;
        // An existing animation permits an explicitly authored, dormant
        // base value. It is not replaced or rounded by this operation.
        original.set_published_value(NodeId(3), field, -0.0)?;
        let old_bytes = serde_json::to_vec(&original)?;
        assert!(plan_beat_phase(&original, beat(20_000), 24, 6, 8).is_err()); // already linear 50%
                                                                              // A stored adjacent plateau also already lands on this exact
                                                                              // frame even though its raw keys differ from the new three-key plan.
        let same_picture = with_mix(vec![
            key(0, 0.0),
            key(499, 0.5),
            key(500, 0.5),
            key(1000, 1.0),
        ])?;
        assert!(plan_beat_phase(&same_picture, beat(20_001), 24, 6, 8).is_err());
        let first = plan_beat_phase(&original, beat(16_009), 24, 6, 8)?;
        let mut normalized = first.preset.clone();
        normalized.animation = original.animation.clone();
        normalized.version = original.version;
        assert_eq!(serde_json::to_vec(&normalized)?, old_bytes);
        assert_eq!(serde_json::to_vec(&original)?, old_bytes);
        assert_eq!(
            first.preset.animation.as_ref().unwrap().keys,
            vec![key(0, 0.0), key(250, 0.5), key(1000, 1.0)]
        );
        assert!(plan_beat_phase(&first.preset, beat(16_000), 24, 6, 8).is_err());
        let existing_plateau = plan_beat_phase(&first.preset, beat(19_999), 24, 6, 9)?;
        assert_eq!(
            existing_plateau.preset.animation.as_ref().unwrap().keys,
            vec![key(0, 0.0), key(444, 0.5), key(445, 0.5), key(1000, 1.0)]
        );
        let new = plan_beat_phase(&existing_plateau.preset, beat(21_999), 24, 6, 9)?;
        assert_eq!(new.anchor.seam_frame, 5);
        assert_eq!(new.anchor.delta_samples, 1);
        assert_eq!(
            new.preset
                .published_value(NodeId(3), field)
                .unwrap()
                .to_bits(),
            (-0.0_f32).to_bits()
        );
        Ok(())
    }

    #[test]
    fn refuses_arbitrary_authored_shapes_and_unsupported_graphs() -> Result<()> {
        let mut non_midpoint = TransitionPreset::keyframed_mix();
        non_midpoint.set_published_value(NodeId(3), PublishedField::ConstantValue, 0.6)?;
        let mut held = TransitionPreset::keyframed_mix();
        held.set_outgoing_hold(Some(OutgoingHold::FirstOverlapA {
            rect: HoldRect {
                x0: 1000,
                y0: 1000,
                x1: 9000,
                y1: 9000,
            },
        }))?;
        let mut swapped = TransitionPreset::keyframed_mix();
        let GraphNodeKind::Crossfade { a, b, .. } = &mut swapped.graph.nodes[3].kind else {
            unreachable!()
        };
        std::mem::swap(a, b);
        swapped.validate()?;
        let mut feather = TransitionPreset::iris();
        feather.publish_parameter(PublishedParameter {
            node: NodeId(5),
            field: PublishedField::RevealFeather,
            label: "Feather".into(),
        })?;
        feather.set_published_animation(
            NodeId(5),
            PublishedField::RevealFeather,
            Some(vec![key(0, 0.01), key(1000, 0.2)]),
        )?;
        let invalid = [
            non_midpoint,
            held,
            swapped,
            feather,
            TransitionPreset::twin_drift(),
            with_mix(vec![key(0, 0.0), key(250, 0.72), key(1000, 1.0)])?,
            with_mix(vec![
                key(0, 0.0),
                key(220, 0.5),
                key(222, 0.5),
                key(1000, 1.0),
            ])?,
            with_mix(vec![key(0, -0.0), key(1000, 1.0)])?,
        ];
        for preset in invalid {
            let before = serde_json::to_vec(&preset)?;
            assert!(plan_beat_phase(&preset, beat(5_999), 24, 0, 11).is_err());
            assert_eq!(serde_json::to_vec(&preset)?, before);
        }
        Ok(())
    }
}
