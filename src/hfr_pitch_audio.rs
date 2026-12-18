//! Exact sample clock for opt-in source sound in whole-frame HFR conform.
//! A physical source frame maps to one 60p program frame. The original
//! 48 kHz stereo sample pairs are reinterpreted at 20 or 12 kHz and
//! resampled to the 48 kHz program clock; pitch is intentionally lowered.
//! This module does not admit files, read media, or choose a resampler.

use anyhow::{ensure, Context, Result};
use serde::{
    de::{self, MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::fmt;

pub const HFR_PITCH_PROGRAM_FPS: u32 = 60;
pub const HFR_PITCH_SAMPLE_RATE: u32 = 48_000;
pub const MAX_HFR_PITCH_SOURCE_SECONDS: u64 = 12;
const PROGRAM_SAMPLES_PER_FRAME: u64 = (HFR_PITCH_SAMPLE_RATE / HFR_PITCH_PROGRAM_FPS) as u64;

/// The exact source-audio profile that the user chose and must re-prove.
/// PCM keeps its legacy untagged project representation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HfrPitchAudioInput {
    #[default]
    Pcm16,
    AacLc,
}

impl HfrPitchAudioInput {
    fn is_pcm16(&self) -> bool {
        *self == Self::Pcm16
    }
}

fn read_present_input<'de, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<HfrPitchAudioInput, D::Error> {
    struct AacOnly;
    impl<'de> Visitor<'de> for AacOnly {
        type Value = HfrPitchAudioInput;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("the exact string \"aac_lc\"; omit input for legacy PCM")
        }

        fn visit_str<E: de::Error>(self, text: &str) -> std::result::Result<Self::Value, E> {
            if text == "aac_lc" {
                Ok(HfrPitchAudioInput::AacLc)
            } else {
                Err(E::invalid_value(de::Unexpected::Str(text), &self))
            }
        }
    }
    d.deserialize_str(AacOnly)
}

/// Versioning is by the enclosing project schema, not a separate codec.
/// This optional binding stores neither path nor derived media evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct HfrPitchAudio {
    pub clip_id: u64,
    pub source_rate: u32,
    #[serde(skip_serializing_if = "HfrPitchAudioInput::is_pcm16")]
    pub input: HfrPitchAudioInput,
}

impl HfrPitchAudio {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.clip_id != 0, "Для звука HFR нужен ID видеоклипа V1");
        ensure!(
            matches!(self.source_rate, 144 | 240),
            "Звук HFR с понижением тона поддерживает только 144 и 240 кадров/с"
        );
        Ok(())
    }
}

impl<'de> Deserialize<'de> for HfrPitchAudio {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            clip_id: u64,
            source_rate: u32,
            #[serde(default, deserialize_with = "read_present_input")]
            input: HfrPitchAudioInput,
        }

        struct Named;
        impl<'de> Visitor<'de> for Named {
            type Value = HfrPitchAudio;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a named HFR pitch-audio binding")
            }

            fn visit_map<M: MapAccess<'de>>(
                self,
                map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let Wire {
                    clip_id,
                    source_rate,
                    input,
                } = Wire::deserialize(de::value::MapAccessDeserializer::new(map))?;
                let binding = HfrPitchAudio {
                    clip_id,
                    source_rate,
                    input,
                };
                binding.validate().map_err(de::Error::custom)?;
                Ok(binding)
            }
        }

        // A derived struct reader can accept a tuple in some formats.
        // This named-only shape deliberately has no second representation.
        d.deserialize_map(Named)
    }
}

/// Checked physical source/program coordinates. Intervals are half-open.
/// Counts and positions are stereo sample-pair indices, not scalar channels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HfrPitchAudioClock {
    source_rate: u32,
    decoded_frames: u64,
    source_samples: u64,
    program_start_frame: u64,
    program_end_frame: u64,
    program_start_sample: u64,
    program_end_sample: u64,
    // Ratio from a source sample position to the local program sample
    // position, reduced before applying it. This is the inverse pitch ratio.
    position_num: u32,
    position_den: u32,
}

impl HfrPitchAudioClock {
    pub fn new(source_rate: u32, decoded_frames: u64, program_start_frame: u64) -> Result<Self> {
        ensure!(
            matches!(source_rate, 144 | 240),
            "Звук HFR с понижением тона поддерживает только 144 и 240 кадров/с"
        );
        let rate = u64::from(source_rate);
        ensure!(
            decoded_frames >= rate && decoded_frames % rate == 0,
            "Звук HFR требует целое положительное число секунд исходника"
        );
        let source_seconds = decoded_frames / rate;
        ensure!(
            source_seconds <= MAX_HFR_PITCH_SOURCE_SECONDS,
            "Звук HFR ограничен {MAX_HFR_PITCH_SOURCE_SECONDS} секундами исходника"
        );

        // All admissible counts are integrally related at this boundary:
        // N/F original seconds = S/48,000; one whole program frame per N.
        let source_samples = source_seconds * u64::from(HFR_PITCH_SAMPLE_RATE);
        let program_end_frame = program_start_frame
            .checked_add(decoded_frames)
            .context("Граница кадров Program HFR выходит за пределы точных часов")?;
        let sample_at = |f: u64| {
            f.checked_mul(PROGRAM_SAMPLES_PER_FRAME)
                .context("Граница отсчётов Program HFR выходит за пределы точных часов")
        };
        let program_start_sample = sample_at(program_start_frame)?;
        let program_end_sample = sample_at(program_end_frame)?;
        let divisor = gcd(u64::from(source_rate), u64::from(HFR_PITCH_PROGRAM_FPS)) as u32;
        let position_num = source_rate / divisor;
        let position_den = HFR_PITCH_PROGRAM_FPS / divisor;
        // Keep even the unreduced numerator for the exclusive end
        // representable. Every accepted clip can map every point in it.
        program_end_sample
            .checked_mul(u64::from(position_den))
            .context("Дробная позиция отсчёта Program HFR выходит за пределы точных часов")?;

        Ok(Self {
            source_rate,
            decoded_frames,
            source_samples,
            program_start_frame,
            program_end_frame,
            program_start_sample,
            program_end_sample,
            position_num,
            position_den,
        })
    }

    pub fn source_rate(self) -> u32 {
        self.source_rate
    }

    pub fn decoded_frames(self) -> u64 {
        self.decoded_frames
    }

    /// Source sample rate for FFmpeg asetrate; it does not describe any
    /// change to the final 48 kHz program sample rate.
    pub fn interpreted_rate(self) -> u32 {
        HFR_PITCH_SAMPLE_RATE * self.position_den / self.position_num
    }

    pub fn source_samples(self) -> u64 {
        self.source_samples
    }

    pub fn program_start_frame(self) -> u64 {
        self.program_start_frame
    }

    pub fn program_end_frame(self) -> u64 {
        self.program_end_frame
    }

    pub fn program_start_sample(self) -> u64 {
        self.program_start_sample
    }

    pub fn program_end_sample(self) -> u64 {
        self.program_end_sample
    }

    pub fn program_samples(self) -> u64 {
        self.program_end_sample - self.program_start_sample
    }

    /// Ideal *absolute* program sample position as a reduced numerator
    /// and positive denominator. This is the authored clock, not a claim
    /// about the observed shape of an impulse through resampling or AAC.
    /// The exact exclusive source end is allowed only as a cut boundary.
    pub fn target_sample_for_source(self, source_sample: u64) -> Result<(u64, u32)> {
        ensure!(
            source_sample <= self.source_samples,
            "Отсчёт находится за границей исходного звука HFR"
        );
        let den = u64::from(self.position_den);
        // Constructor's checked end ensures the sum and both products fit:
        // the numerator grows from start*den to end*den on this interval.
        let num = self.program_start_sample * den + source_sample * u64::from(self.position_num);
        let divisor = gcd(num, den);
        Ok((num / divisor, (den / divisor) as u32))
    }

    /// Ideal position rounded to the nearest 48 kHz program sample.
    /// If exactly midway, ties go toward the larger index.
    pub fn rounded_target_sample_for_source(self, source_sample: u64) -> Result<u64> {
        let (num, den) = self.target_sample_for_source(source_sample)?;
        let den = u64::from(den);
        Ok(num / den + u64::from(2 * (num % den) >= den))
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versioned_parent_binding_has_one_strict_named_wire_shape() {
        let expected = HfrPitchAudio {
            clip_id: u64::MAX,
            source_rate: 144,
            input: HfrPitchAudioInput::Pcm16,
        };
        let canonical = r#"{"clip_id":18446744073709551615,"source_rate":144}"#;
        assert_eq!(serde_json::to_string(&expected).unwrap(), canonical);
        assert_eq!(
            serde_json::from_str::<HfrPitchAudio>(canonical).unwrap(),
            expected
        );
        assert!(
            serde_json::from_str::<HfrPitchAudio>(r#"{"source_rate":240,"clip_id":1}"#)
                .unwrap()
                .validate()
                .is_ok()
        );
        let aac = HfrPitchAudio {
            input: HfrPitchAudioInput::AacLc,
            ..expected
        };
        let canonical_aac =
            r#"{"clip_id":18446744073709551615,"source_rate":144,"input":"aac_lc"}"#;
        assert_eq!(serde_json::to_string(&aac).unwrap(), canonical_aac);
        assert_eq!(
            serde_json::from_str::<HfrPitchAudio>(canonical_aac).unwrap(),
            aac
        );
        assert_eq!(HfrPitchAudioInput::default(), HfrPitchAudioInput::Pcm16);
        for bad in [
            r#"{"clip_id":1,"source_rate":144,"input":null}"#,
            r#"{"clip_id":1,"source_rate":144,"input":"pcm16"}"#,
            r#"{"clip_id":1,"source_rate":144,"input":"pcm_s16le"}"#,
            r#"{"clip_id":1,"source_rate":144,"input":"AAC_LC"}"#,
            r#"{"clip_id":1,"source_rate":144,"input":"aac_lc "}"#,
            r#"{"clip_id":1,"source_rate":144,"input":true}"#,
            r#"{"clip_id":1,"source_rate":144,"input":{"aac_lc":null}}"#,
            r#"{"clip_id":1,"source_rate":144,"input":["aac_lc"]}"#,
            r#"{"clip_id":1,"source_rate":144,"input":"aac_lc","input":"aac_lc"}"#,
            r#"{"clip_id":1,"source_rate":144,"input":"unknown"}"#,
            r#"{"clip_id":1,"source_rate":120}"#,
            r#"{"clip_id":0,"source_rate":144}"#,
            r#"{"clip_id":1,"source_rate":144.0}"#,
            r#"{"clip_id":1,"source_rate":"240"}"#,
            r#"{"clip_id":-1,"source_rate":144}"#,
            r#"{"clip_id":18446744073709551616,"source_rate":144}"#,
            r#"{"clip_id":1,"source_rate":4294967296}"#,
            r#"{"clip_id":1,"source_rate":144,"source_rate":144}"#,
            r#"{"clip_id":1,"clip_id":1,"source_rate":144}"#,
            r#"{"clip_id":1,"source_rate":144,"path":"original.mov"}"#,
            r#"{"clip_id":1,"source_rate":144,"version":39}"#,
            r#"{"clip_id":1}"#,
            r#"{"source_rate":144}"#,
            r#"[1,144]"#,
            "null",
        ] {
            assert!(serde_json::from_str::<HfrPitchAudio>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn half_open_counts_and_interpretation_are_exact_without_milliseconds() -> Result<()> {
        let x = HfrPitchAudioClock::new(144, 432, 53)?;
        assert_eq!(
            (
                x.source_rate(),
                x.decoded_frames(),
                x.interpreted_rate(),
                x.source_samples()
            ),
            (144, 432, 20_000, 144_000)
        );
        assert_eq!((x.program_start_frame(), x.program_end_frame()), (53, 485));
        assert_eq!(
            (
                x.program_start_sample(),
                x.program_end_sample(),
                x.program_samples()
            ),
            (42_400, 388_000, 345_600)
        );
        assert_eq!(x.target_sample_for_source(0)?, (42_400, 1));
        assert_eq!(x.target_sample_for_source(1)?, (212_012, 5));
        assert_eq!(x.target_sample_for_source(2)?, (212_024, 5));
        assert_eq!(x.target_sample_for_source(80_003)?, (1_172_036, 5));
        assert_eq!(x.target_sample_for_source(143_999)?, (1_939_988, 5));
        assert_eq!(x.target_sample_for_source(144_000)?, (388_000, 1));
        assert!(x.target_sample_for_source(144_001).is_err());
        assert_eq!(x.rounded_target_sample_for_source(1)?, 42_402);
        assert_eq!(x.rounded_target_sample_for_source(2)?, 42_405);
        assert_eq!(x.rounded_target_sample_for_source(143_999)?, 387_998);

        let y = HfrPitchAudioClock::new(240, 240, 1)?;
        assert_eq!((y.interpreted_rate(), y.source_samples()), (12_000, 48_000));
        assert_eq!((y.program_start_frame(), y.program_end_frame()), (1, 241));
        assert_eq!(
            (y.program_start_sample(), y.program_end_sample()),
            (800, 192_800)
        );
        assert_eq!(y.target_sample_for_source(1)?, (804, 1));
        assert_eq!(y.rounded_target_sample_for_source(1)?, 804);
        assert_eq!(y.target_sample_for_source(47_999)?, (192_796, 1));
        assert_eq!(y.target_sample_for_source(48_000)?, (192_800, 1));
        assert!(y.rounded_target_sample_for_source(48_001).is_err());
        Ok(())
    }

    #[test]
    fn all_twelve_seconds_of_sample_phases_agree_with_independent_integer_oracle() -> Result<()> {
        let start_frame = 1_234_567u64;
        let fps_program = 60u128;
        let out_sample_start = u128::from(start_frame) * 800;
        for fps_source in [144u32, 240] {
            let x = HfrPitchAudioClock::new(fps_source, u64::from(fps_source) * 12, start_frame)?;
            let mut last = None;
            for s in 0..=576_000 {
                let total = out_sample_start * fps_program + u128::from(fps_source) * u128::from(s);
                let (numerator, denominator) = x.target_sample_for_source(s)?;
                assert_eq!(
                    u128::from(numerator) * fps_program,
                    total * u128::from(denominator),
                    "rate {fps_source}, input sample {s}"
                );
                let rounded = x.rounded_target_sample_for_source(s)?;
                assert_eq!(u128::from(rounded), (total + fps_program / 2) / fps_program);
                if let Some(last) = last {
                    assert!(rounded > last);
                }
                last = Some(rounded);
            }
            assert_eq!(last, Some(x.program_end_sample()));
            assert_eq!(x.program_samples(), u64::from(fps_source) * 9_600);
        }
        Ok(())
    }

    #[test]
    fn rejects_unproven_rate_shape_limits_and_arithmetic_overflow() -> Result<()> {
        for unsupported in [0, 60, 120, 143, 145, 239, 241, u32::MAX] {
            assert!(HfrPitchAudioClock::new(unsupported, 240, 0).is_err());
        }
        for fps in [144u32, 240] {
            let f = u64::from(fps);
            for n in [0, 1, f - 1, f + 1, f * 12 - 1, f * 12 + 1, f * 13, u64::MAX] {
                assert!(HfrPitchAudioClock::new(fps, n, 0).is_err(), "{fps}/{n}");
            }
            assert!(HfrPitchAudioClock::new(fps, f, u64::MAX).is_err());
            assert!(HfrPitchAudioClock::new(fps, f, u64::MAX - f).is_err());

            // Test the exact boundary of the common absolute numerator
            // representation independently, not only an obvious wrap.
            let denominator = if fps == 144 { 5 } else { 1 };
            let last_start = (u64::MAX / (800 * denominator)) - f;
            let x = HfrPitchAudioClock::new(fps, f, last_start)?;
            assert_eq!(
                x.target_sample_for_source(48_000)?,
                ((last_start + f) * 800, 1)
            );
            assert!(HfrPitchAudioClock::new(fps, f, last_start + 1).is_err());
        }
        Ok(())
    }
}
