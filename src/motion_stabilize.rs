//! Persisted background-translation observations and their pure crop plan.
//! Source proof, RGB comparison and rendering are separate consumers.
use crate::{media_relink_identity::RelinkFingerprint, timeline::Timeline};
use anyhow::{ensure, Context, Result};
use serde::{
    de::{value::MapAccessDeserializer, Error as _, IgnoredAny, MapAccess, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::fmt;

pub const MAX_STABILIZE_FRAMES: usize = 360;
pub const MIN_CONFIDENCE_PERMILLE: u16 = 550;
pub const DEFAULT_MAX_CROP_PERMILLE: u16 = 120;
pub const MAX_STABILIZE_SOURCE_BYTES: u64 = 64 * 1024 * 1024;
const MIN_SOURCE_MS: u64 = 500;
const MAX_SOURCE_MS: u64 = 3_000;
const MIN_CANVAS_SIDE: u32 = 80;
const MAX_CANVAS_SIDE: u32 = 1_280;
const MAX_CANVAS_PIXELS: u64 = 921_600;
const MIN_APERTURE: u32 = 64;

/// Quarter-picture-pixel measurements in physical source frame order.
/// Only the ordinary V1 locator (outside this record) refers to a file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StabilizeBinding {
    pub clip_id: u64,
    pub fps: u32,
    pub width: u32,
    pub height: u32,
    pub source: RelinkFingerprint,
    pub vectors_q4: Vec<[i16; 2]>,
    pub min_confidence_permille: u16,
    pub strength_permille: u16,
    pub max_crop_permille: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StabilizePlan {
    /// Signed even source-window offsets, measured from the fixed margins.
    pub offsets: Vec<[i16; 2]>,
    pub margin_x: u32,
    pub margin_y: u32,
    pub crop_width: u32,
    pub crop_height: u32,
    /// Earliest frame of maximum squared correction distance.
    pub strongest_frame: u64,
}

impl StabilizeBinding {
    #[allow(clippy::too_many_arguments)] // Fields match the bounded persisted record.
    pub fn new(
        clip_id: u64,
        fps: u32,
        width: u32,
        height: u32,
        source: RelinkFingerprint,
        vectors_q4: Vec<[i16; 2]>,
        min_confidence_permille: u16,
        strength_permille: u16,
        max_crop_permille: u16,
    ) -> Result<Self> {
        let binding = Self {
            clip_id,
            fps,
            width,
            height,
            source,
            vectors_q4,
            min_confidence_permille,
            strength_permille,
            max_crop_permille,
        };
        binding.validate()?;
        Ok(binding)
    }

    pub fn validate(&self) -> Result<()> {
        self.plan().map(|_| ())
    }

    pub fn plan(&self) -> Result<StabilizePlan> {
        ensure!(self.clip_id != 0, "Стабилизация требует ID клипа V1");
        validate_clock_and_canvas(self.fps, self.width, self.height)?;
        let fps = self.fps as usize;
        ensure!(
            (fps / 2..=3 * fps).contains(&self.vectors_q4.len()),
            "Стабилизация требует один вектор на каждый физический кадр (0,5–3 секунды)"
        );
        self.source.validate()?;
        ensure!(
            self.source.bytes <= MAX_STABILIZE_SOURCE_BYTES,
            "Отпечаток стабилизации требует оригинал не более 64 МиБ"
        );
        ensure!(
            (MIN_CONFIDENCE_PERMILLE..=1000).contains(&self.min_confidence_permille),
            "Минимальное согласие кадров стабилизации должно быть 550–1000 ‰"
        );
        ensure!(
            (1..=1000).contains(&self.strength_permille),
            "Сила стабилизации должна быть 1–1000 ‰; для отключения сбросьте эффект"
        );
        ensure!(
            (20..=200).contains(&self.max_crop_permille),
            "Предел обрезки стабилизации должен быть 20–200 ‰ на ось"
        );
        ensure!(
            self.vectors_q4[0] == [0, 0],
            "Первый физический кадр должен быть неподвижной опорой [0,0]"
        );

        let mut offsets = Vec::with_capacity(self.vectors_q4.len());
        let mut margin_x = 0;
        let mut margin_y = 0;
        let mut strongest_frame = 0;
        let mut strongest_squared = 0;
        for (frame, &[x, y]) in self.vectors_q4.iter().enumerate() {
            ensure!(
                u32::from(x.unsigned_abs()) <= 4 * self.width
                    && u32::from(y.unsigned_abs()) <= 4 * self.height,
                "Смещение выходит за размер исходника на физическом кадре {frame}"
            );
            let qx = quantize_even(x, self.strength_permille);
            let qy = quantize_even(y, self.strength_permille);
            let ax = u32::from(qx.unsigned_abs());
            let ay = u32::from(qy.unsigned_abs());
            margin_x = margin_x.max(ax);
            margin_y = margin_y.max(ay);
            let squared = ax * ax + ay * ay;
            if squared > strongest_squared {
                strongest_squared = squared;
                strongest_frame = frame as u64;
            }
            offsets.push([qx, qy]);
        }
        ensure!(
            strongest_squared != 0,
            "При этой силе стабилизация не сдвигает ни одного физического кадра"
        );
        let aperture = |dimension: u32, margin: u32| -> Result<u32> {
            let removed = 2 * margin;
            ensure!(
                removed * 1_000 <= dimension * u32::from(self.max_crop_permille),
                "Стабилизация превышает предел обрезки; уменьшите силу или измените предел"
            );
            dimension
                .checked_sub(removed)
                .filter(|&value| value >= MIN_APERTURE)
                .context("Окно стабилизации меньше 64 пикселей")
        };
        Ok(StabilizePlan {
            offsets,
            margin_x,
            margin_y,
            crop_width: aperture(self.width, margin_x)?,
            crop_height: aperture(self.height, margin_y)?,
            strongest_frame,
        })
    }
}

/// Positive measured displacement moves the crop origin positively, which
/// moves the output subject in the opposite direction. Half-way cases
/// round away from zero without any intermediate floating arithmetic.
fn quantize_even(q4: i16, strength: u16) -> i16 {
    let magnitude = u32::from(q4.unsigned_abs()) * u32::from(strength);
    let even = ((magnitude + 4_000) / 8_000 * 2) as i16;
    even * q4.signum()
}

impl<'de> Deserialize<'de> for StabilizeBinding {
    fn deserialize<D: Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            clip_id: u64,
            fps: u32,
            width: u32,
            height: u32,
            source: RelinkFingerprint,
            #[serde(deserialize_with = "bounded_vectors")]
            vectors_q4: Vec<[i16; 2]>,
            min_confidence_permille: u16,
            strength_permille: u16,
            max_crop_permille: u16,
        }
        struct Named;
        impl<'de> Visitor<'de> for Named {
            type Value = StabilizeBinding;
            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("a named Motion Stabilize binding")
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let w = Wire::deserialize(MapAccessDeserializer::new(map))?;
                StabilizeBinding::new(
                    w.clip_id,
                    w.fps,
                    w.width,
                    w.height,
                    w.source,
                    w.vectors_q4,
                    w.min_confidence_permille,
                    w.strength_permille,
                    w.max_crop_permille,
                )
                .map_err(A::Error::custom)
            }
        }
        de.deserialize_map(Named)
    }
}

fn bounded_vectors<'de, D: Deserializer<'de>>(
    de: D,
) -> std::result::Result<Vec<[i16; 2]>, D::Error> {
    struct Rows;
    impl<'de> Visitor<'de> for Rows {
        type Value = Vec<[i16; 2]>;
        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(out, "at most {MAX_STABILIZE_FRAMES} quarter-pixel XY rows")
        }
        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            if let Some(hint) = seq.size_hint().filter(|&size| size > MAX_STABILIZE_FRAMES) {
                return Err(A::Error::invalid_length(hint, &self));
            }
            let mut rows = Vec::with_capacity(MAX_STABILIZE_FRAMES);
            for _ in 0..MAX_STABILIZE_FRAMES {
                let Some(row) = seq.next_element()? else {
                    return Ok(rows);
                };
                rows.push(row);
            }
            if seq.next_element::<IgnoredAny>()?.is_some() {
                return Err(A::Error::invalid_length(MAX_STABILIZE_FRAMES + 1, &self));
            }
            Ok(rows)
        }
    }
    de.deserialize_seq(Rows)
}

fn validate_clock_and_canvas(fps: u32, w: u32, h: u32) -> Result<()> {
    ensure!(
        matches!(fps, 24 | 60 | 120)
            && (MIN_CANVAS_SIDE..=MAX_CANVAS_SIDE).contains(&w)
            && (MIN_CANVAS_SIDE..=MAX_CANVAS_SIDE).contains(&h)
            && w % 2 == 0
            && h % 2 == 0
            && u64::from(w) * u64::from(h) <= MAX_CANVAS_PIXELS,
        "Стабилизация: нужен чётный холст со сторонами 80–1280, до 921600 пикселей, 24/60/120 кадр/с"
    );
    Ok(())
}

/// Pure check of the authored profile, including when a binding is already
/// installed. A separate local witness must authenticate the real raster,
/// selected stream, full native frame count and content before any use.
pub fn validate_scope(t: &Timeline) -> Result<u64> {
    let [clip] = t.base.clips.as_slice() else {
        anyhow::bail!("Стабилизация требует один целый обычный клип V1");
    };
    let (w, h, fps) = (t.base.width, t.base.height, t.base.fps);
    validate_clock_and_canvas(fps, w, h)?;
    ensure!(
        clip.in_ms == 0
            && clip.out_ms == clip.media.duration_ms
            && (MIN_SOURCE_MS..=MAX_SOURCE_MS).contains(&clip.out_ms)
            && clip.media.path.is_absolute()
            && clip.media.path.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("mov") || ext.eq_ignore_ascii_case("mp4")
            }),
        "Стабилизация требует локальный целый оригинал V1 MOV/MP4 длительностью 0,5–3 секунды"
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
            && t.impact_pulses.is_empty()
            && t.impact_chroma.is_empty()
            && t.impact_duck_offsets.is_empty()
            && t.impact_flash_offsets.is_empty()
            && t.impact_x_displacement.is_none()
            && t.titles.is_empty()
            && t.captions.is_empty()
            && t.scene_clips.is_empty(),
        "Стабилизация доступна только на одном V1 1× без промежутков, переходов, слоёв, титров и других эффектов"
    );
    ensure!(
        t.detached_audio.is_empty()
            && t.audio.len() <= 1
            && t.a1_gain_envelope.is_none()
            && t.a1_bell_eq.is_none()
            && t.a1_compressor.is_none()
            && t.audio.iter().all(|audio| audio.track == 0 && audio.end_ms() <= clip.out_ms),
        "Для стабилизации нужен обычный звук V1 или один независимый A1 без обработки и продления программы"
    );
    let numerator = clip.out_ms * u64::from(fps);
    let frames = numerator / 1000;
    ensure!(
        numerator % 1000 == 0 && frames <= MAX_STABILIZE_FRAMES as u64,
        "Длительность оригинала для стабилизации должна содержать целое число кадров проекта"
    );
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn sample() -> Result<StabilizeBinding> {
        let mut rows = vec![[0, 0]; 12];
        rows[1] = [4, -4];
        rows[2] = [-12, 8];
        rows[3] = [12, -8];
        rows[4] = [0, 16];
        StabilizeBinding::new(
            9,
            24,
            128,
            96,
            RelinkFingerprint {
                bytes: 42,
                sha256: "a1".repeat(32),
            },
            rows,
            550,
            1000,
            120,
        )
    }

    #[test]
    fn exact_even_ties_fixed_aperture_and_earliest_physical_witness() -> Result<()> {
        let raw = sample()?;
        let plan = raw.plan()?;
        assert_eq!(
            &plan.offsets[..6],
            &[[0, 0], [2, -2], [-4, 2], [4, -2], [0, 4], [0, 0]]
        );
        assert_eq!((plan.margin_x, plan.margin_y), (4, 4));
        assert_eq!(
            (plan.crop_width, plan.crop_height, plan.strongest_frame),
            (120, 88, 2)
        );
        for &[x, y] in &plan.offsets {
            let from_x = i32::from(x) + plan.margin_x as i32;
            let from_y = i32::from(y) + plan.margin_y as i32;
            assert_eq!(from_x % 2, 0);
            assert_eq!(from_y % 2, 0);
            assert!(from_x >= 0 && from_x as u32 + plan.crop_width <= raw.width);
            assert!(from_y >= 0 && from_y as u32 + plan.crop_height <= raw.height);
        }
        let mut half = raw.clone();
        half.strength_permille = 500;
        assert_eq!(
            &half.plan()?.offsets[..5],
            &[[0, 0], [0, 0], [-2, 2], [2, -2], [0, 2]]
        );
        assert_eq!(half.plan()?.strongest_frame, 2);
        // Legal smallest canvas/crop on the exact cap boundary.
        let mut edge = raw;
        edge.width = 80;
        edge.height = 80;
        edge.vectors_q4.fill([0, 0]);
        edge.vectors_q4[1] = [32, -32];
        edge.max_crop_permille = 200;
        assert_eq!(
            (edge.plan()?.crop_width, edge.plan()?.crop_height),
            (64, 64)
        );
        edge.max_crop_permille -= 1;
        assert!(edge.plan().is_err());
        Ok(())
    }

    #[test]
    fn no_effect_or_invalid_binding_never_produces_a_plan() -> Result<()> {
        let good = sample()?;
        for mutate in [
            (|v: &mut StabilizeBinding| v.strength_permille = 1) as fn(&mut StabilizeBinding),
            |v| v.strength_permille = 0,
            |v| v.strength_permille = 1001,
            |v| v.min_confidence_permille = 549,
            |v| v.min_confidence_permille = 1001,
            |v| v.max_crop_permille = 19,
            |v| v.max_crop_permille = 201,
            |v| v.width = 129,
            |v| {
                v.width = 1280;
                v.height = 722;
            },
            |v| v.clip_id = 0,
            |v| v.fps = 30,
            |v| v.vectors_q4.truncate(11),
            |v| v.vectors_q4.resize(73, [0, 0]),
            |v| v.vectors_q4[0] = [1, 0],
            |v| v.vectors_q4[1] = [i16::MIN, 0],
            |v| v.vectors_q4.fill([0, 0]),
            |v| v.source.bytes = MAX_STABILIZE_SOURCE_BYTES + 1,
            |v| v.source.sha256 = "A".repeat(64),
        ] {
            let mut bad = good.clone();
            mutate(&mut bad);
            assert!(bad.plan().is_err(), "{bad:?}");
        }
        Ok(())
    }

    #[test]
    fn named_nested_wire_strict_with_real_360_frame_cap() -> Result<()> {
        let mut binding = sample()?;
        binding.fps = 120;
        binding.vectors_q4.resize(360, [0, 0]);
        binding.validate()?;
        let raw = serde_json::to_string(&binding)?;
        assert_eq!(serde_json::from_str::<StabilizeBinding>(&raw)?, binding);
        let wire: Value = serde_json::from_str(&raw)?;
        assert_eq!(wire.as_object().unwrap().len(), 9);
        let reject = |bad: Value| {
            assert!(serde_json::from_str::<StabilizeBinding>(&bad.to_string()).is_err());
        };
        reject(Value::Null);
        reject(json!([
            9,
            120,
            128,
            96,
            wire["source"],
            wire["vectors_q4"],
            550,
            1000,
            120
        ]));
        for (field, value) in [
            ("vectors_q4", json!(vec![[4, -4]; 361])),
            ("source", json!([42, "a1".repeat(32)])),
            (
                "source",
                json!({"bytes":42,"sha256":"a1".repeat(32),"path":"elsewhere.mov"}),
            ),
            ("source", Value::Null),
            ("vectors_q4", Value::Null),
            ("path", json!("elsewhere.mov")),
            ("strength_permille", json!(1000.0)),
        ] {
            let mut candidate = wire.clone();
            candidate[field] = value;
            reject(candidate);
        }
        for row in [
            json!([4, -4, 0]),
            json!([4]),
            json!([4.0, -4]),
            json!({"x":4,"y":-4}),
        ] {
            let mut candidate = wire.clone();
            candidate["vectors_q4"][1] = row;
            reject(candidate);
        }
        for (from, to) in [
            (r#""width":128"#, r#""width":128,"width":128"#),
            (r#""bytes":42"#, r#""bytes":42,"bytes":42"#),
            (r#""vectors_q4":["#, r#""vectors_q4":[],"vectors_q4":["#),
        ] {
            let duplicate = raw.replacen(from, to, 1);
            assert_ne!(duplicate, raw);
            assert!(serde_json::from_str::<StabilizeBinding>(&duplicate).is_err());
        }
        Ok(())
    }
}
