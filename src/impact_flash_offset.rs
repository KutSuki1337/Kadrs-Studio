//! An independent authored offset for the Flash envelope only.
//! Positive samples make Flash later. Absence preserves legacy timing.

use anyhow::{ensure, Result};
use serde::{de, Deserialize, Deserializer, Serialize};

pub const MAX_IMPACT_FLASH_OFFSET_SAMPLES: i32 = 9_600;

/// Nonzero signed displacement on the programme's 48 kHz sample clock.
/// Zero is represented by absence in the owning project or preset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ImpactFlashOffset(i32);

impl ImpactFlashOffset {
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
            (-MAX_IMPACT_FLASH_OFFSET_SAMPLES..=MAX_IMPACT_FLASH_OFFSET_SAMPLES)
                .contains(&self.0),
            "Смещение вспышки должно быть от −{MAX_IMPACT_FLASH_OFFSET_SAMPLES} до +{MAX_IMPACT_FLASH_OFFSET_SAMPLES} сэмплов"
        );
        ensure!(
            self.0 != 0,
            "Нулевое смещение вспышки не сохраняется: уберите значение"
        );
        Ok(())
    }

    /// The signed shifted peak, not clamped to a programme boundary.
    /// Consumers evaluate the original envelope slopes on actual frames.
    pub const fn shifted_peak(self, peak: u64) -> i128 {
        peak as i128 + self.0 as i128
    }
}

impl<'de> Deserialize<'de> for ImpactFlashOffset {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        Self::new(i32::deserialize(d)?).map_err(de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_signed_limits_and_every_nonzero_integer_round_trip() -> Result<()> {
        let mut count = 0;
        assert_eq!(MAX_IMPACT_FLASH_OFFSET_SAMPLES, 9_600);
        for n in -9_600..=9_600 {
            if n == 0 {
                assert!(ImpactFlashOffset::new(n).is_err());
                continue;
            }
            let offset = ImpactFlashOffset::new(n)?;
            offset.validate()?;
            assert_eq!(offset.samples(), n);
            let wire = serde_json::to_string(&offset)?;
            assert_eq!(wire, n.to_string());
            assert_eq!(serde_json::from_str::<ImpactFlashOffset>(&wire)?, offset);
            count += 1;
        }
        assert_eq!(count, 19_200);
        Ok(())
    }

    #[test]
    fn physical_clock_is_signed_and_does_not_snap_sub_millisecond_values() -> Result<()> {
        for (samples, peak, expected) in [
            (-9_600, 0, -9_600),
            (-9_600, 9_599, -1),
            (-1, 0, -1),
            (19, 47, 66),
            (9_600, 0, 9_600),
            (9_600, u64::MAX, i128::from(u64::MAX) + 9_600),
            (-9_600, u64::MAX, i128::from(u64::MAX) - 9_600),
        ] {
            assert_eq!(
                ImpactFlashOffset::new(samples)?.shifted_peak(peak),
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn alternate_encodings_and_invalid_integers_fail_closed() {
        for n in [i32::MIN, -9_601, 0, 9_601, i32::MAX] {
            assert!(ImpactFlashOffset::new(n).is_err());
        }
        for raw in [
            "0",
            "-0",
            "0.0",
            "null",
            "-9601",
            "9601",
            "2147483648",
            "-2147483649",
            "19.0",
            "19e0",
            "\"19\"",
            "true",
            "[19]",
            "{\"samples\":19}",
            "+19",
            "019",
        ] {
            assert!(
                serde_json::from_str::<ImpactFlashOffset>(raw).is_err(),
                "{raw}"
            );
        }
    }
}
