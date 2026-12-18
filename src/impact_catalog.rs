//! Original, offline and editable one-marker Impact starting points.
//! No media assets, opaque plug-ins, automatic placement, or new preset wire.
//! Provenance: docs/requirements/IMPACT_ORIGINAL_CATALOG_PROVENANCE.ru.md.

use crate::{
    impact::ImpactPreset,
    impact_v2::{ImpactChroma, ImpactChromaDirection, ImpactPresetFx},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CatalogEntry {
    pub id: &'static str,
    pub name_ru: &'static str,
    pub name_en: &'static str,
    pub description_ru: &'static str,
    pub description_en: &'static str,
    pub preset: ImpactPresetFx,
}

const fn preset(
    attack_samples: u32,
    hold_samples: u32,
    decay_samples: u32,
    intensity: f32,
    flash: f32,
    duck: f32,
    chroma: Option<ImpactChroma>,
) -> ImpactPresetFx {
    ImpactPresetFx {
        shape: ImpactPreset {
            attack_samples,
            hold_samples,
            decay_samples,
            intensity,
            flash,
            duck,
        },
        chroma,
    }
}

const fn chroma(
    amount: u8,
    direction: ImpactChromaDirection,
    offset_samples: i32,
) -> Option<ImpactChroma> {
    Some(ImpactChroma {
        amount,
        direction,
        offset_samples,
    })
}

/// Registry order is the UI order. Copying a preset into a new draft does
/// not change the immutable recipe, any old preset or a live project.
pub static CATALOG: &[CatalogEntry] = &[
    CatalogEntry {
        id: "soft-glint",
        name_ru: "Мягкий проблеск",
        name_en: "Soft Glint",
        description_ru: "Короткий подъём яркости на стыке, без приглушения и сдвига цвета.",
        description_en: "A short lift in brightness at a cut, with no ducking or chroma shift.",
        preset: preset(720, 480, 4_800, 0.75, 0.5, 0.0, None),
    },
    CatalogEntry {
        id: "sound-pocket",
        name_ru: "Карман под акцент",
        name_en: "Sound Pocket",
        description_ru: "Приглушает существующий звук вокруг маркера; изображение не меняется.",
        description_en:
            "Makes room in the existing mix around the marker. The picture stays unchanged.",
        preset: preset(2_400, 1_920, 8_640, 0.75, 0.0, 0.625, None),
    },
    CatalogEntry {
        id: "color-drift",
        name_ru: "Цветовой снос",
        name_en: "Color Drift",
        description_ru: "Кратко сдвигает цветовые края влево, без вспышки и приглушения.",
        description_en: "Briefly shifts color edges left, with no flash or audio ducking.",
        preset: preset(
            1_440,
            1_920,
            6_240,
            0.75,
            0.0,
            0.0,
            chroma(6, ImpactChromaDirection::Left, 0),
        ),
    },
    CatalogEntry {
        id: "cut-tap",
        name_ru: "Подсечка",
        name_en: "Cut Tap",
        description_ru: "Резкий световой акцент и короткое приглушение прямо на стыке.",
        description_en: "A sharp light accent and a short dip in sound right on the cut.",
        preset: preset(0, 240, 2_880, 0.875, 0.625, 0.25, None),
    },
    CatalogEntry {
        id: "edge-beat",
        name_ru: "Края в такт",
        name_en: "Edge Beat",
        description_ru:
            "Яркость поднимается вместе со сдвигом цветовых краёв вправо; звук не меняется.",
        description_en: "Lifts brightness as color edges shift right, without changing the mix.",
        preset: preset(
            960,
            960,
            7_200,
            0.625,
            0.375,
            0.0,
            chroma(8, ImpactChromaDirection::Right, 0),
        ),
    },
    CatalogEntry {
        id: "color-echo",
        name_ru: "Эхо цвета",
        name_en: "Color Echo",
        description_ru: "Вспышка и приглушение, затем сдвиг цвета вправо с пиком на 125 мс позже.",
        description_en:
            "Flash and duck first, then a rightward chroma shift whose peak is 125 ms later.",
        preset: preset(
            720,
            480,
            3_600,
            0.75,
            0.3125,
            0.375,
            chroma(8, ImpactChromaDirection::Right, 6_000),
        ),
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        catalog_assets::Sha256,
        impact::{read_preset, write_preset_new, ImpactPulse, BUILTIN_IMPACT_PRESETS},
        impact_v2::{read_impact_preset_fx, write_impact_preset_fx_new},
    };
    use anyhow::Result;
    use std::{collections::BTreeSet, fs};

    fn recipe_sha(fx: ImpactPresetFx) -> String {
        let mut sha = Sha256::new();
        sha.update(b"kadrs.impact.catalog.recipe.v1\0");
        let shape = fx.shape;
        for t in [
            shape.attack_samples,
            shape.hold_samples,
            shape.decay_samples,
        ] {
            sha.update(&t.to_le_bytes());
        }
        for value in [shape.intensity, shape.flash, shape.duck] {
            sha.update(&value.to_bits().to_le_bytes());
        }
        if let Some(chroma) = fx.chroma {
            let direction = match chroma.direction {
                ImpactChromaDirection::Left => 0,
                ImpactChromaDirection::Right => 1,
            };
            sha.update(&[1, chroma.amount, direction]);
            sha.update(&chroma.offset_samples.to_le_bytes());
        } else {
            sha.update(&[0]);
        }
        sha.finish_hex()
    }

    #[test]
    fn six_distinct_original_channel_sets_have_hashed_provenance() -> Result<()> {
        let provenance =
            include_str!("../docs/requirements/IMPACT_ORIGINAL_CATALOG_PROVENANCE.ru.md");
        let mut ids = BTreeSet::new();
        let mut ru = BTreeSet::new();
        let mut en = BTreeSet::new();
        let mut hashes = BTreeSet::new();
        let mut channel_sets = BTreeSet::new();
        let mut delay = 0;
        assert_eq!(CATALOG.len(), 6);
        for entry in CATALOG {
            entry.preset.validate()?;
            let id = entry.id;
            assert!(!id.is_empty());
            assert!(id.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'));
            assert!(ids.insert(id));
            assert!(!entry.name_ru.trim().is_empty() && ru.insert(entry.name_ru));
            assert!(!entry.name_en.trim().is_empty() && en.insert(entry.name_en));
            assert!(!entry.description_ru.trim().is_empty());
            assert!(!entry.description_en.trim().is_empty());

            let fx = entry.preset;
            let shape = fx.shape;
            assert!(BUILTIN_IMPACT_PRESETS
                .iter()
                .all(|(_, old_shape)| old_shape != &shape));
            let channels = u8::from(shape.flash > 0.0)
                | (u8::from(shape.duck > 0.0) << 1)
                | (u8::from(fx.chroma.is_some()) << 2);
            assert!(channel_sets.insert(channels));
            assert!(shape.intensity > 0.0 && shape.intensity <= 0.875);
            assert!(shape.intensity * shape.flash / 4.0 <= 0.14);
            assert!(1.0 - shape.intensity * shape.duck >= 0.53);
            assert!(shape.attack_samples + shape.hold_samples + shape.decay_samples <= 12_960);
            if let Some(chroma) = fx.chroma {
                assert!(chroma.amount <= 8);
                assert!((shape.intensity * f32::from(chroma.amount)).floor() <= 6.0);
                if chroma.offset_samples != 0 {
                    delay += 1;
                    assert_eq!(id, "color-echo");
                    assert_eq!(chroma.offset_samples, 6_000);
                }
            }

            let fingerprint = recipe_sha(fx);
            assert!(hashes.insert(fingerprint.clone()));
            let row = format!("| `{id}` |");
            let documented = provenance
                .lines()
                .find(|line| line.starts_with(&row))
                .and_then(|line| line.split('|').nth(2))
                .map(str::trim)
                .expect("catalog recipe missing its versioned provenance row");
            assert_eq!(documented, format!("`{fingerprint}`"));
        }
        assert_eq!(channel_sets, BTreeSet::from([1, 2, 3, 4, 5, 7]));
        assert_eq!(delay, 1);
        Ok(())
    }

    #[test]
    fn every_subframe_peak_phase_leaves_a_sampled_visual_witness() -> Result<()> {
        // This is a recipe check, not an assertion about an individual
        // picture: a neutral flat frame may hide even a valid chroma shift.
        for fps in [24_u64, 60, 120] {
            let step = 48_000 / fps;
            for entry in CATALOG {
                let fx = entry.preset;
                for phase in 0..step {
                    let at = 8 * step + phase;
                    let pulse = ImpactPulse::from_preset(1, at, fx.shape)?;
                    let round_up = |sample: u64| sample.div_ceil(step) * step;
                    if fx.shape.flash > 0.0 {
                        let (flash_mix, _) = pulse.effect_at_sample(round_up(at) as f64);
                        assert!(flash_mix * 0.25 >= 0.03, "{} @ {fps}/{phase}", entry.id);
                    }
                    if fx.shape.duck > 0.0 {
                        let (_, depth) = pulse.effect_at_sample(at as f64);
                        assert!(depth >= 0.20, "{} @ {fps}/{phase}", entry.id);
                    }
                    if let Some(chroma) = fx.chroma {
                        let offset = i64::from(chroma.offset_samples);
                        let peak = at.checked_add_signed(offset).unwrap();
                        let at_frame = round_up(peak).checked_add_signed(-offset).unwrap();
                        let gain = pulse.weight_at_sample(at_frame as f64)
                            * f64::from(fx.shape.intensity)
                            * f64::from(chroma.amount);
                        assert!(gain.floor() >= 3.0, "{} @ {fps}/{phase}", entry.id);
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn color_echo_leaves_a_real_quiet_interval_before_its_chroma_peak() -> Result<()> {
        let fx = CATALOG
            .iter()
            .find(|item| item.id == "color-echo")
            .unwrap()
            .preset;
        let pulse = ImpactPulse::from_preset(1, 48_000, fx.shape)?;
        let chroma = fx.chroma.unwrap();
        let (flash, duck) = pulse.effect_at_sample(48_000.0);
        assert_eq!((flash / 4.0, 1.0 - duck), (0.05859375, 0.71875));
        // End of the base decay is exclusive; the shifted attack does not
        // start until sample 5280 relative to the unshifted peak.
        for relative in [4_080, 4_800, 5_280, 6_000] {
            assert_eq!(
                pulse.effect_at_sample(48_000.0 + f64::from(relative)),
                (0.0, 0.0)
            );
        }
        for relative in [0, 4_080, 4_800, 5_280] {
            let shifted = 48_000 + relative - chroma.offset_samples;
            assert_eq!(pulse.weight_at_sample(f64::from(shifted)), 0.0);
        }
        let shifted_peak = pulse.weight_at_sample(54_000.0 - f64::from(chroma.offset_samples));
        assert_eq!(
            shifted_peak * f64::from(fx.shape.intensity) * f64::from(chroma.amount),
            6.0
        );
        Ok(())
    }

    #[test]
    fn real_kimpact_writers_round_trip_both_unchanged_wires() -> Result<()> {
        let temp = tempfile::tempdir()?;
        for entry in CATALOG {
            let mut editable = entry.preset;
            let file = temp.path().join(format!("{}.kimpact", entry.id));
            write_impact_preset_fx_new(&file, &editable)?;
            let first = fs::read(&file)?;
            let wire: serde_json::Value = serde_json::from_slice(&first)?;
            assert_eq!(wire["format"], "kadrs.impact");
            assert_eq!(read_impact_preset_fx(&file)?, entry.preset);
            let object = wire.as_object().unwrap();
            if editable.chroma.is_some() {
                assert_eq!(object.len(), 4);
                assert_eq!(wire["version"], 2);
                assert!(object.contains_key("chroma"));
                assert!(read_preset(&file).is_err());
            } else {
                assert_eq!(object.len(), 3);
                assert_eq!(wire["version"], 1);
                assert!(!object.contains_key("chroma"));
                assert_eq!(read_preset(&file)?, editable.shape);
                let old_path = temp.path().join(format!("{}-legacy.kimpact", entry.id));
                write_preset_new(&old_path, &editable.shape)?;
                assert_eq!(fs::read(old_path)?, first);
            }
            editable.shape.intensity *= 0.5;
            assert_ne!(editable, entry.preset);
            assert!(write_impact_preset_fx_new(&file, &editable).is_err());
            assert_eq!(fs::read(&file)?, first);
            let edited = temp.path().join(format!("{}-edit.kimpact", entry.id));
            write_impact_preset_fx_new(&edited, &editable)?;
            assert_eq!(read_impact_preset_fx(&edited)?, editable);
        }
        Ok(())
    }
}
