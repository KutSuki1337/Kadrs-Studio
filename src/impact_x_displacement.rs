//! Timeline-only horizontal Impact binding and the pure authoring scope.
//! No source proof, I/O, preset field or renderer operation lives here.
use crate::timeline::Timeline;
use anyhow::{ensure, Result};
use serde::{
    de::{value::MapAccessDeserializer, Error as _, MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::fmt;

pub const MAX_IMPACT_X_PERMILLE: i16 = 100;
pub(crate) const MAX_IMPACT_X_PROGRAM_MS: u64 = 8_000;
pub(crate) const MAX_IMPACT_X_FRAMES: u64 = 960;
const MIN_CANVAS_SIDE: u32 = 64;
const MAX_CANVAS_SIDE: u32 = 1_280;
const MAX_CANVAS_PIXELS: u64 = 921_600;

/// One existing Impact marker and a signed fraction of canvas width.
/// Positive is right. Omitting the binding (not storing zero) means Clear.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ImpactXDisplacement {
    pulse_id: u64,
    permille: i16,
}

impl ImpactXDisplacement {
    pub fn new(pulse_id: u64, permille: i16) -> Result<Self> {
        ensure!(
            pulse_id != 0,
            "Смещение X требует ID существующей метки Impact"
        );
        ensure!(
            permille != 0 && (-MAX_IMPACT_X_PERMILLE..=MAX_IMPACT_X_PERMILLE).contains(&permille),
            "Смещение X должно быть от −100 до +100 ‰; для нуля сбросьте смещение"
        );
        Ok(Self { pulse_id, permille })
    }

    pub const fn pulse_id(self) -> u64 {
        self.pulse_id
    }

    pub const fn permille(self) -> i16 {
        self.permille
    }
}

impl<'de> Deserialize<'de> for ImpactXDisplacement {
    fn deserialize<D: Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            pulse_id: u64,
            permille: i16,
        }

        struct Named;
        impl<'de> Visitor<'de> for Named {
            type Value = ImpactXDisplacement;

            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("a named Impact X displacement object")
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let wire = Wire::deserialize(MapAccessDeserializer::new(map))?;
                ImpactXDisplacement::new(wire.pulse_id, wire.permille).map_err(A::Error::custom)
            }
        }

        de.deserialize_map(Named)
    }
}

/// Check the authored/effective Timeline shape without opening media or
/// invoking the compositor. With one complete clip, no gaps and no
/// programme-extending material, this CFR count must equal the render plan.
/// The source witness independently verifies actual selected frames/tags.
pub(crate) fn validate_scope(t: &Timeline) -> Result<u64> {
    let [clip] = t.base.clips.as_slice() else {
        anyhow::bail!("Смещение X требует один обычный клип V1 без обрезки");
    };
    let (w, h, fps) = (t.base.width, t.base.height, t.base.fps);
    ensure!(
        matches!(fps, 24 | 60 | 120)
            && (MIN_CANVAS_SIDE..=MAX_CANVAS_SIDE).contains(&w)
            && (MIN_CANVAS_SIDE..=MAX_CANVAS_SIDE).contains(&h)
            && w % 2 == 0
            && h % 2 == 0
            && u64::from(w) * u64::from(h) <= MAX_CANVAS_PIXELS,
        "Смещение X: нужен чётный холст от 64×64, сторона до 1280, до 921600 пикселей, 24/60/120 кадр/с"
    );
    ensure!(
        clip.in_ms == 0
            && clip.out_ms == clip.media.duration_ms
            && (1..=MAX_IMPACT_X_PROGRAM_MS).contains(&clip.out_ms)
            && clip.media.path.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("mov") || ext.eq_ignore_ascii_case("mp4")
            }),
        "Смещение X требует целый оригинал V1 в MOV или MP4 длительностью до 8 секунд"
    );
    ensure!(
        t.native_v1.is_none()
            && t.hfr_pitch_audio.is_none()
            && t.source_relink_pin.is_none()
            && t.source_relink_group_pin.is_none()
            && t.transitions.is_empty()
            && t.transition_projections.is_empty()
            && t.transition_graphs.is_empty()
            && t.motion_transitions.is_empty()
            && t.v1_gaps.is_empty()
            && t.primary_retimes.is_empty()
            && t.speed_curves.is_empty()
            && t.visual_fx.is_empty()
            && t.transform_fx.is_empty()
            && t.color_grades.is_empty()
            && t.motion_blurs.is_empty()
            && t.motion_bindings.is_empty()
            && clip.blur_frames == 0
            && t.v1_sdr_lut.is_none()
            && t.temporal_strokes.is_empty()
            && t.temporal_follows.is_empty()
            && t.temporal_impacts.is_empty()
            && t.overlays.is_empty()
            && t.track_matte.is_none()
            && t.pip_chroma.is_none()
            && t.titles.is_empty()
            && t.captions.is_empty()
            && t.scene_clips.is_empty(),
        "Смещение X доступно только на обычном V1 1× без промежутков, переходов и других видеослоёв или эффектов, кроме Impact"
    );
    ensure!(
        t.detached_audio.is_empty()
            && t.audio.len() <= 1
            && t.a1_gain_envelope.is_none()
            && t.a1_bell_eq.is_none()
            && t.a1_compressor.is_none()
            && t.audio.iter().all(|audio| audio.track == 0 && audio.end_ms() <= clip.out_ms),
        "Для смещения X нужен обычный звук V1 или независимый A1 без обработки и продления программы"
    );
    let numerator = clip.out_ms * u64::from(fps);
    let frames = numerator / 1000;
    ensure!(
        numerator % 1000 == 0 && (1..=MAX_IMPACT_X_FRAMES).contains(&frames),
        "Длительность оригинала для смещения X должна содержать целое число кадров проекта"
    );
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_signed_values_only_in_named_wire() -> Result<()> {
        for amount in -100..=100 {
            if amount == 0 {
                assert!(ImpactXDisplacement::new(1, amount).is_err());
                continue;
            }
            let binding = ImpactXDisplacement::new(u64::MAX, amount)?;
            let wire = serde_json::to_string(&binding)?;
            assert_eq!(
                wire,
                format!(r#"{{"pulse_id":{},"permille":{amount}}}"#, u64::MAX)
            );
            assert_eq!(serde_json::from_str::<ImpactXDisplacement>(&wire)?, binding);
            assert_eq!((binding.pulse_id(), binding.permille()), (u64::MAX, amount));
        }
        for bad in [
            "null",
            "[1,2]",
            r#"{"pulse_id":1}"#,
            r#"{"permille":1}"#,
            r#"{"pulse_id":0,"permille":1}"#,
            r#"{"pulse_id":1,"permille":0}"#,
            r#"{"pulse_id":1,"permille":101}"#,
            r#"{"pulse_id":1,"permille":-101}"#,
            r#"{"pulse_id":1,"permille":-32768}"#,
            r#"{"pulse_id":1,"permille":2.0}"#,
            r#"{"pulse_id":1.0,"permille":2}"#,
            r#"{"pulse_id":1,"permille":"2"}"#,
            r#"{"pulse_id":1,"permille":2,"path":"a.mov"}"#,
            r#"{"pulse_id":1,"pulse_id":2,"permille":2}"#,
            r#"{"pulse_id":1,"permille":2,"permille":3}"#,
        ] {
            assert!(
                serde_json::from_str::<ImpactXDisplacement>(bad).is_err(),
                "{bad}"
            );
        }
        Ok(())
    }
}
