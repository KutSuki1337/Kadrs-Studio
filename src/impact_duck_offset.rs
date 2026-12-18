//! Authored Impact Duck-only offset in 48 kHz programme stereo sample pairs.
//! This value does not move a pulse, extend a timeline or decide whether an
//! envelope is audible. Absence is the exact legacy zero-offset case.

use anyhow::{ensure, Result};
use serde::{de, Deserialize, Deserializer, Serialize};

pub const MAX_IMPACT_DUCK_OFFSET_SAMPLES: i32 = 9_600;

/// Exact signed offset; positive is later, negative earlier. Zero must be
/// represented by an omitted value in the owning project or preset format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ImpactDuckOffset(i32);

impl ImpactDuckOffset {
    pub fn new(samples: i32) -> Result<Self> {
        let offset = Self(samples);
        offset.validate()?;
        Ok(offset)
    }

    pub const fn samples(self) -> i32 {
        self.0
    }

    pub fn validate(self) -> Result<()> {
        ensure!(
            (-MAX_IMPACT_DUCK_OFFSET_SAMPLES..=MAX_IMPACT_DUCK_OFFSET_SAMPLES)
                .contains(&self.0),
            "Сдвиг Duck должен быть от −{MAX_IMPACT_DUCK_OFFSET_SAMPLES} до +{MAX_IMPACT_DUCK_OFFSET_SAMPLES} стереоотсчётов"
        );
        ensure!(
            self.0 != 0,
            "Для нулевого сдвига Duck значение нужно убрать, а не сохранять ноль"
        );
        Ok(())
    }

    /// Exact shifted peak on a signed clock, including a negative peak
    /// or one beyond u64::MAX. The consumer must intersect the *envelope*
    /// with the actual programme sample range, not clamp this position.
    pub const fn shifted_peak(self, peak: u64) -> i128 {
        peak as i128 + self.0 as i128
    }
}

impl<'de> Deserialize<'de> for ImpactDuckOffset {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let samples = i32::deserialize(d)?;
        Self::new(samples).map_err(de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_valid_integer_round_trips_as_bare_nonzero_samples() -> Result<()> {
        assert_eq!(MAX_IMPACT_DUCK_OFFSET_SAMPLES, 9_600);
        let mut count = 0;
        for samples in -9600..=9600 {
            if samples == 0 {
                assert!(ImpactDuckOffset::new(samples).is_err());
                continue;
            }
            let offset = ImpactDuckOffset::new(samples)?;
            offset.validate()?;
            assert_eq!(offset.samples(), samples);
            let text = serde_json::to_string(&offset)?;
            assert_eq!(text, samples.to_string());
            assert_eq!(serde_json::from_str::<ImpactDuckOffset>(&text)?, offset);
            assert_eq!(serde_json::to_value(offset)?, serde_json::json!(samples));
            count += 1;
        }
        assert_eq!(count, 19_200);
        Ok(())
    }

    #[test]
    fn signed_peak_never_saturates_wraps_or_uses_milliseconds() -> Result<()> {
        let left = ImpactDuckOffset::new(-9600)?;
        let right = ImpactDuckOffset::new(9600)?;
        assert_eq!(left.shifted_peak(0), -9600);
        assert_eq!(left.shifted_peak(9599), -1);
        assert_eq!(left.shifted_peak(9600), 0);
        assert_eq!(left.shifted_peak(9601), 1);
        assert_eq!(right.shifted_peak(0), 9600);
        assert_eq!(right.shifted_peak(u64::MAX), i128::from(u64::MAX) + 9600);
        assert_eq!(left.shifted_peak(u64::MAX), i128::from(u64::MAX) - 9600);
        for peak in [0, 48, 49, 700, 95_999, 96_000, u64::MAX] {
            assert_eq!(
                ImpactDuckOffset::new(-1)?.shifted_peak(peak),
                i128::from(peak) - 1
            );
            assert_eq!(
                ImpactDuckOffset::new(1)?.shifted_peak(peak),
                i128::from(peak) + 1
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_out_of_range_zero_and_alternate_wire_types() {
        for invalid in [i32::MIN, -9601, 0, 9601, i32::MAX] {
            assert!(ImpactDuckOffset::new(invalid).is_err());
            assert!(serde_json::from_str::<ImpactDuckOffset>(&invalid.to_string()).is_err());
        }
        for invalid in [
            "-0",
            "-0.0",
            "9601",
            "-9601",
            "2147483648",
            "-2147483649",
            "18446744073709551615",
            "1.0",
            "1e0",
            "-1.0",
            "0.01",
            "\"1\"",
            "+1",
            "01",
            "true",
            "false",
            "[1]",
            "{\"samples\":1}",
            "null",
            "NaN",
            "Infinity",
        ] {
            assert!(
                serde_json::from_str::<ImpactDuckOffset>(invalid).is_err(),
                "{invalid}"
            );
        }
        assert!(serde_json::from_value::<ImpactDuckOffset>(serde_json::json!(1.0)).is_err());
    }
}
