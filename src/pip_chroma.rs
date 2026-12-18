//! Typed settings for one authored SDR PiP RGB color key. Source profile,
//! native pixel conversion, fit, alpha and placement are renderer policy;
//! this module never reads source pixels or external files.

use anyhow::{ensure, Result};
use serde::{
    de::{self, MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::fmt;

pub const MIN_PIP_CHROMA_THRESHOLD_MILLI: u16 = 10;
pub const MAX_PIP_CHROMA_THRESHOLD_MILLI: u16 = 350;
pub const MAX_PIP_CHROMA_SOFTNESS_MILLI: u16 = 350;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct PipChromaKey {
    pub clip_id: u64,
    /// Nonlinear full-range RGB8 codes [R, G, B], not linear RGB or YUV.
    pub rgb: [u8; 3],
    pub threshold_milli: u16,
    pub softness_milli: u16,
}

impl PipChromaKey {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.clip_id != 0, "Цветовому ключу SDR нужен ID клипа PiP");
        ensure!(
            (MIN_PIP_CHROMA_THRESHOLD_MILLI..=MAX_PIP_CHROMA_THRESHOLD_MILLI)
                .contains(&self.threshold_milli),
            "Порог цветового ключа SDR должен быть от 0.010 до 0.350"
        );
        ensure!(
            self.softness_milli <= MAX_PIP_CHROMA_SOFTNESS_MILLI,
            "Мягкость цветового ключа SDR должна быть от 0.000 до 0.350"
        );
        Ok(())
    }

    /// Closed FFmpeg colorkey fragment for the renderer's RGB8 input.
    /// Formats only validated integers: no path, expression, locale,
    /// floating formatting or user-supplied filter text.
    ///
    /// FFmpeg colorkey computes normalized Euclidean RGB distance, then
    /// a hard threshold (zero softness) or a linear alpha ramp:
    /// https://ffmpeg.org/ffmpeg-filters.html#colorkey
    pub fn ffmpeg_rgb_filter(&self) -> Result<String> {
        self.validate()?;
        let [r, g, b] = self.rgb;
        Ok(format!(
            "colorkey=color=0x{r:02X}{g:02X}{b:02X}:similarity=0.{:03}:blend=0.{:03}",
            self.threshold_milli, self.softness_milli
        ))
    }
}

impl<'de> Deserialize<'de> for PipChromaKey {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            clip_id: u64,
            rgb: [u8; 3],
            threshold_milli: u16,
            softness_milli: u16,
        }

        struct Named;
        impl<'de> Visitor<'de> for Named {
            type Value = PipChromaKey;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a named SDR PiP color-key binding")
            }

            fn visit_map<M: MapAccess<'de>>(
                self,
                map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let wire = Wire::deserialize(de::value::MapAccessDeserializer::new(map))?;
                let key = PipChromaKey {
                    clip_id: wire.clip_id,
                    rgb: wire.rgb,
                    threshold_milli: wire.threshold_milli,
                    softness_milli: wire.softness_milli,
                };
                key.validate().map_err(de::Error::custom)?;
                Ok(key)
            }
        }

        d.deserialize_map(Named)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> PipChromaKey {
        PipChromaKey {
            clip_id: 3,
            rgb: [0, 10, 255],
            threshold_milli: 10,
            softness_milli: 0,
        }
    }

    #[test]
    fn named_value_and_closed_filter_are_canonical() -> Result<()> {
        let wire = r#"{"clip_id":3,"rgb":[0,10,255],"threshold_milli":10,"softness_milli":0}"#;
        assert_eq!(serde_json::to_string(&key())?, wire);
        assert_eq!(serde_json::from_str::<PipChromaKey>(wire)?, key());
        assert_eq!(
            key().ffmpeg_rgb_filter()?,
            "colorkey=color=0x000AFF:similarity=0.010:blend=0.000"
        );
        let max = PipChromaKey {
            clip_id: u64::MAX,
            rgb: [171, 205, 239],
            threshold_milli: 350,
            softness_milli: 350,
        };
        assert_eq!(
            max.ffmpeg_rgb_filter()?,
            "colorkey=color=0xABCDEF:similarity=0.350:blend=0.350"
        );
        let rearranged =
            r#"{"threshold_milli":10,"softness_milli":0,"rgb":[0,10,255],"clip_id":3}"#;
        assert_eq!(serde_json::from_str::<PipChromaKey>(rearranged)?, key());
        Ok(())
    }

    #[test]
    fn exact_integer_milli_codes_keep_both_ffmpeg_parameters_independent() -> Result<()> {
        for threshold in 10..=350u16 {
            let softness = 350 - threshold;
            let k = PipChromaKey {
                threshold_milli: threshold,
                softness_milli: softness,
                ..key()
            };
            let filter = k.ffmpeg_rgb_filter()?;
            let mut fields = filter.split(':');
            assert_eq!(fields.next(), Some("colorkey=color=0x000AFF"));
            let pick = |field: Option<&str>, prefix: &str| -> f64 {
                let digits = field.unwrap().strip_prefix(prefix).unwrap();
                assert_eq!(digits.len(), 5);
                assert!(
                    digits.starts_with("0.") && digits[2..].bytes().all(|n| n.is_ascii_digit())
                );
                digits.parse().unwrap()
            };
            assert!(
                (pick(fields.next(), "similarity=") * 1000.0 - f64::from(threshold)).abs() < 1e-9
            );
            assert!((pick(fields.next(), "blend=") * 1000.0 - f64::from(softness)).abs() < 1e-9);
            assert!(fields.next().is_none());
        }
        Ok(())
    }

    #[test]
    fn hostile_or_malformed_values_do_not_produce_a_filter() {
        for invalid in [
            PipChromaKey {
                clip_id: 0,
                ..key()
            },
            PipChromaKey {
                threshold_milli: 9,
                ..key()
            },
            PipChromaKey {
                threshold_milli: 351,
                ..key()
            },
            PipChromaKey {
                softness_milli: 351,
                ..key()
            },
            PipChromaKey {
                threshold_milli: u16::MAX,
                ..key()
            },
        ] {
            assert!(invalid.validate().is_err());
            assert!(invalid.ffmpeg_rgb_filter().is_err());
        }
        for invalid in [
            r#"{"clip_id":3,"rgb":[0,10,255],"threshold_milli":10,"softness_milli":0,"filter":"[a]trim=1"}"#,
            r#"{"clip_id":3,"rgb":[0,10,255],"threshold_milli":10,"softness_milli":0,"softness_milli":350}"#,
            r#"{"clip_id":3,"clip_id":3,"rgb":[0,10,255],"threshold_milli":10,"softness_milli":0}"#,
            r#"{"clip_id":0,"rgb":[0,10,255],"threshold_milli":10,"softness_milli":0}"#,
            r##"{"clip_id":3,"rgb":"#000aff","threshold_milli":10,"softness_milli":0}"##,
            r#"{"clip_id":3,"rgb":[0,10,256],"threshold_milli":10,"softness_milli":0}"#,
            r#"{"clip_id":3,"rgb":[0,10,255,255],"threshold_milli":10,"softness_milli":0}"#,
            r#"{"clip_id":3,"rgb":[0,10],"threshold_milli":10,"softness_milli":0}"#,
            r#"{"clip_id":3,"rgb":[0,null,255],"threshold_milli":10,"softness_milli":0}"#,
            r#"{"clip_id":3,"rgb":[0,false,255],"threshold_milli":10,"softness_milli":0}"#,
            r#"{"clip_id":3,"rgb":[0,10,255],"threshold_milli":10.0,"softness_milli":0}"#,
            r#"{"clip_id":3,"rgb":[0,10,255],"threshold_milli":10,"softness_milli":-1}"#,
            r#"{"clip_id":3,"rgb":[0,10,255],"threshold_milli":10,"softness_milli":351}"#,
            r#"{"clip_id":3,"rgb":[0,10,255],"threshold_milli":10}"#,
            r#"[3,[0,10,255],10,0]"#,
            "null",
        ] {
            assert!(
                serde_json::from_str::<PipChromaKey>(invalid).is_err(),
                "{invalid}"
            );
        }
    }
}
