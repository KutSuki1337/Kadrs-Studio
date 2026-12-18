//! Editable amplitude on one selected A1 clip, after its source trim.
//! Authored positions are local 48 kHz stereo sample-pair indices; the
//! timeline and renderer own physical media admission and program offset.
//! This module does not open media, move clips, or perform a mix.

use anyhow::{ensure, Result};
use serde::{
    de::{self, MapAccess, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::{fmt, marker::PhantomData};

pub const A1_GAIN_SAMPLE_RATE: u64 = 48_000;
pub const MIN_A1_GAIN_SAMPLES: u64 = 2;
pub const MAX_A1_GAIN_SAMPLES: u64 = A1_GAIN_SAMPLE_RATE * 120;
pub const MAX_A1_GAIN_KEYS: usize = 8;
pub const A1_GAIN_UNITY_PERMILLE: u16 = 1_000;
pub const MAX_A1_GAIN_PERMILLE: u16 = 2_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct A1GainKey {
    pub sample: u64,
    /// Linear amplitude, not decibels; 1000 means no gain change.
    pub gain_permille: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct A1GainEnvelope {
    pub clip_id: u64,
    pub visible_samples: u64,
    pub keys: Vec<A1GainKey>,
}

impl A1GainKey {
    fn validate(self) -> Result<()> {
        ensure!(
            self.sample < MAX_A1_GAIN_SAMPLES,
            "Номер точки выходит за допустимые 120 секунд A1"
        );
        ensure!(
            self.gain_permille <= MAX_A1_GAIN_PERMILLE,
            "Амплитуда точки A1 должна быть в диапазоне 0–{MAX_A1_GAIN_PERMILLE}‰"
        );
        Ok(())
    }
}

impl A1GainEnvelope {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.clip_id != 0, "Огибающая A1 требует ID аудиоклипа");
        ensure!(
            (MIN_A1_GAIN_SAMPLES..=MAX_A1_GAIN_SAMPLES).contains(&self.visible_samples),
            "Огибающая A1 требует от {MIN_A1_GAIN_SAMPLES} до {MAX_A1_GAIN_SAMPLES} стереоотсчётов"
        );
        ensure!(
            (2..=MAX_A1_GAIN_KEYS).contains(&self.keys.len()),
            "Огибающая A1 требует от 2 до {MAX_A1_GAIN_KEYS} точек"
        );
        ensure!(
            self.keys[0].sample == 0
                && self.keys[self.keys.len() - 1].sample == self.visible_samples - 1,
            "Точки огибающей A1 должны начинаться в 0 и заканчиваться на последнем отсчёте"
        );
        ensure!(
            self.keys
                .windows(2)
                .all(|pair| pair[0].sample < pair[1].sample),
            "Точки огибающей A1 должны быть строго упорядочены без совпадающих отсчётов"
        );
        for &key in &self.keys {
            key.validate()?;
        }
        Ok(())
    }

    /// A valid, explicitly constant identity envelope can keep the old mix
    /// graph byte-for-byte. Malformed data never qualifies as unity.
    pub fn is_unity(&self) -> bool {
        self.keys
            .iter()
            .all(|key| key.gain_permille == A1_GAIN_UNITY_PERMILLE)
            && self.validate().is_ok()
    }

    /// Exact sample coordinate for a validated envelope. End is exclusive;
    /// explicit key values apply at their sample, with no extrapolation.
    pub fn gain_at(&self, sample: u64) -> Option<f64> {
        if sample >= self.visible_samples {
            return None;
        }
        let right = self.keys.partition_point(|key| key.sample <= sample);
        let left = self.keys.get(right.checked_sub(1)?)?;
        if sample == left.sample {
            return Some(f64::from(left.gain_permille) / f64::from(A1_GAIN_UNITY_PERMILLE));
        }
        let right = self.keys.get(right)?;
        let offset = sample.checked_sub(left.sample)?;
        let span = right.sample.checked_sub(left.sample)?;
        let remaining = span.checked_sub(offset)?;
        // At the admitted sample cap, both numerator and denominator
        // are exactly representable as f64 integers. One final divide
        // converts to gain; no intermediate float/ramp accumulation.
        let numerator = u64::from(left.gain_permille)
            .checked_mul(remaining)?
            .checked_add(u64::from(right.gain_permille).checked_mul(offset)?)?;
        let denominator = u64::from(A1_GAIN_UNITY_PERMILLE).checked_mul(span)?;
        (denominator != 0).then(|| numerator as f64 / denominator as f64)
    }
}

// A named-only envelope/key is intentional. Derive alone would also accept
// positional tuples in some deserializers. No alternate wire spelling for
// authored sample indices, and no unbounded Vec deserialize underneath.
fn deserialize_named<'de, D, Wire>(
    deserializer: D,
    label: &'static str,
) -> std::result::Result<Wire, D::Error>
where
    D: Deserializer<'de>,
    Wire: Deserialize<'de>,
{
    struct Named<Wire>(&'static str, PhantomData<fn() -> Wire>);
    impl<'de, Wire: Deserialize<'de>> Visitor<'de> for Named<Wire> {
        type Value = Wire;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }

        fn visit_map<M: MapAccess<'de>>(self, map: M) -> std::result::Result<Wire, M::Error> {
            Wire::deserialize(de::value::MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(Named(label, PhantomData))
}

impl<'de> Deserialize<'de> for A1GainKey {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            sample: u64,
            gain_permille: u16,
        }
        let wire: Wire = deserialize_named(d, "a named A1 gain point")?;
        let key = Self {
            sample: wire.sample,
            gain_permille: wire.gain_permille,
        };
        key.validate().map_err(de::Error::custom)?;
        Ok(key)
    }
}

impl<'de> Deserialize<'de> for A1GainEnvelope {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            clip_id: u64,
            visible_samples: u64,
            #[serde(deserialize_with = "bounded_keys")]
            keys: Vec<A1GainKey>,
        }
        let wire: Wire = deserialize_named(d, "a named A1 gain envelope")?;
        let envelope = Self {
            clip_id: wire.clip_id,
            visible_samples: wire.visible_samples,
            keys: wire.keys,
        };
        envelope.validate().map_err(de::Error::custom)?;
        Ok(envelope)
    }
}

fn bounded_keys<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Vec<A1GainKey>, D::Error> {
    const LIMIT: &str = "Огибающая A1 поддерживает не более 8 точек";
    struct Excess;
    impl<'de> Deserialize<'de> for Excess {
        fn deserialize<D: Deserializer<'de>>(_: D) -> std::result::Result<Self, D::Error> {
            // Do not consume even the contents of a ninth value. In
            // particular it might be an arbitrarily nested hostile value.
            Err(de::Error::custom(LIMIT))
        }
    }

    struct Keys;
    impl<'de> Visitor<'de> for Keys {
        type Value = Vec<A1GainKey>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "at most {MAX_A1_GAIN_KEYS} A1 gain points")
        }

        fn visit_seq<S: SeqAccess<'de>>(
            self,
            mut seq: S,
        ) -> std::result::Result<Self::Value, S::Error> {
            // Do not trust the stream's size hint, even for capacity.
            let mut keys = Vec::new();
            for _ in 0..MAX_A1_GAIN_KEYS {
                let Some(key) = seq.next_element()? else {
                    return Ok(keys);
                };
                keys.push(key);
            }
            if seq.next_element::<Excess>()?.is_some() {
                return Err(de::Error::custom(LIMIT));
            }
            Ok(keys)
        }
    }

    d.deserialize_seq(Keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope(visible_samples: u64, keys: &[(u64, u16)]) -> A1GainEnvelope {
        A1GainEnvelope {
            clip_id: 72,
            visible_samples,
            keys: keys
                .iter()
                .map(|&(sample, gain_permille)| A1GainKey {
                    sample,
                    gain_permille,
                })
                .collect(),
        }
    }

    #[test]
    fn each_integer_sample_interpolates_only_between_its_two_exact_keys() -> Result<()> {
        let mark = envelope(11, &[(0, 0), (3, 2000), (7, 1001), (10, 502)]);
        mark.validate()?;
        let expected = [
            0.0,
            2.0 / 3.0,
            4.0 / 3.0,
            2.0,
            7001.0 / 4000.0,
            6002.0 / 4000.0,
            5003.0 / 4000.0,
            1.001,
            2504.0 / 3000.0,
            2005.0 / 3000.0,
            0.502,
        ];
        let measured: Vec<_> = (0..mark.visible_samples)
            .map(|i| mark.gain_at(i).unwrap())
            .collect();
        assert_eq!(measured, expected);
        assert_eq!(mark.gain_at(11), None);
        assert_eq!(mark.gain_at(u64::MAX), None);

        // Adjacent samples are legal keys: there is no inserted intermediate
        // sample, layout-dependent shifting or end-of-span extrapolation.
        let two = envelope(2, &[(0, 2000), (1, 0)]);
        two.validate()?;
        assert_eq!(
            [two.gain_at(0), two.gain_at(1), two.gain_at(2)],
            [Some(2.0), Some(0.0), None]
        );
        Ok(())
    }

    #[test]
    fn sparse_full_120_seconds_matches_an_independent_slope_without_accumulation() -> Result<()> {
        let last = MAX_A1_GAIN_SAMPLES - 1;
        let down = envelope(MAX_A1_GAIN_SAMPLES, &[(0, 2000), (last, 0)]);
        down.validate()?;
        assert_eq!(down.gain_at(last - 1), Some(2.0 / last as f64));
        assert_eq!(down.gain_at(last), Some(0.0));
        assert_eq!(down.gain_at(last + 1), None);

        let points = [
            (0, 81),
            (43, 1250),
            (48_000 + 17, 999),
            (2_778_129, 2_000),
            (3_100_103, 4),
            (4_222_801, 0),
            (last - 83, 950),
            (last, 1101),
        ];
        let sparse = envelope(MAX_A1_GAIN_SAMPLES, &points);
        sparse.validate()?;
        for pair in points.windows(2) {
            let [(x0, y0), (x1, y1)] = [pair[0], pair[1]];
            let span = x1 - x0;
            for step in 0..=97 {
                let x = x0 + (span * step) / 97;
                let t = (x - x0) as f64 / span as f64;
                let low = f64::from(y0) / 1000.0;
                let high = f64::from(y1) / 1000.0;
                let expected = low + (high - low) * t;
                assert!((sparse.gain_at(x).unwrap() - expected).abs() <= 4e-16);
            }
        }
        Ok(())
    }

    #[test]
    fn unity_is_exact_and_never_turns_malformed_shapes_into_bypass() -> Result<()> {
        let mut mark = envelope(8, &[(0, 1000), (2, 1000), (7, 1000)]);
        assert!(mark.is_unity());
        assert!((0..8).all(|sample| mark.gain_at(sample) == Some(1.0)));
        mark.keys[1].gain_permille = 999;
        mark.validate()?;
        assert!(!mark.is_unity());
        mark.keys[1].gain_permille = 1001;
        assert!(!mark.is_unity());
        mark.keys[1].gain_permille = 1000;
        mark.keys[1].sample = 0;
        assert!(mark.validate().is_err());
        assert!(!mark.is_unity());
        mark.keys.clear();
        assert!(mark.validate().is_err());
        assert!(!mark.is_unity());
        Ok(())
    }

    #[test]
    fn object_only_wire_rejects_missing_duplicate_out_of_bounds_and_unordered_fields() -> Result<()>
    {
        let valid = r#"{"keys":[{"gain_permille":0,"sample":0},{"sample":12,"gain_permille":2000}],"visible_samples":13,"clip_id":72}"#;
        let parsed = serde_json::from_reader::<_, A1GainEnvelope>(valid.as_bytes())?;
        assert_eq!(parsed, envelope(13, &[(0, 0), (12, 2000)]));
        assert_eq!(
            serde_json::from_slice::<A1GainEnvelope>(&serde_json::to_vec(&parsed)?)?,
            parsed
        );
        for bad in [
            valid.replace("\"clip_id\":72", "\"clip_id\":0"),
            valid.replace("\"clip_id\":72", "\"clip_id\":72,\"clip_id\":72"),
            valid.replace("\"clip_id\":72", "\"fps\":120"),
            valid.replace("\"visible_samples\":13", "\"visible_samples\":1"),
            valid.replace("\"visible_samples\":13", "\"visible_samples\":5760001"),
            valid.replace("\"sample\":12", "\"sample\":13"),
            valid.replace("\"sample\":12", "\"sample\":0"),
            valid.replace("\"sample\":12", "\"sample\":11"),
            valid.replace("\"sample\":0", "\"sample\":1"),
            valid.replace("\"sample\":0", "\"sample\":0,\"sample\":0"),
            valid.replace("\"sample\":0", "\"n\":0"),
            valid.replace("\"gain_permille\":2000", "\"gain_permille\":2001"),
            valid.replace("\"gain_permille\":2000", "\"gain_permille\":2000.0"),
            valid.replace("\"gain_permille\":2000", "\"gain_permille\":-1"),
            valid.replace("\"gain_permille\":2000", "\"gain_permille\":\"2000\""),
            valid.replace("\"gain_permille\":2000", "\"gain\":2000"),
            valid.replace("{\"sample\":12,\"gain_permille\":2000}", "[12,2000]"),
            r#"{"clip_id":72,"visible_samples":13,"keys":null}"#.into(),
            r#"{"clip_id":72,"visible_samples":13,"keys":[]}"#.into(),
            r#"{"clip_id":72,"visible_samples":13}"#.into(),
            r#"{"clip_id":72,"visible_samples":13,"keys":[{"sample":0,"gain_permille":1000}]}"#
                .into(),
            r#"[72,13,[{"sample":0,"gain_permille":0},{"sample":12,"gain_permille":2000}]]"#.into(),
        ] {
            assert!(
                serde_json::from_reader::<_, A1GainEnvelope>(bad.as_bytes()).is_err(),
                "{bad}"
            );
        }
        assert!(serde_json::from_str::<A1GainKey>(r#"[0,1000]"#).is_err());
        assert!(
            serde_json::from_str::<A1GainKey>(r#"{"sample":5760000,"gain_permille":1000}"#)
                .is_err()
        );
        assert!(serde_json::from_str::<A1GainKey>(r#"{"sample":0,"gain_permille":2001}"#).is_err());
        assert!(envelope(13, &[(0, 0), (7, 1000), (6, 1000), (12, 2000)])
            .validate()
            .is_err());
        Ok(())
    }

    #[test]
    fn sequence_allocation_ignores_a_hostile_hint_and_never_reads_the_ninth_value() -> Result<()> {
        use serde::de::value::{Error, MapDeserializer, SeqDeserializer};

        struct HostileHint(u64);
        impl Iterator for HostileHint {
            type Item =
                MapDeserializer<'static, std::array::IntoIter<(&'static str, u64), 2>, Error>;

            fn next(&mut self) -> Option<Self::Item> {
                if self.0 == 2 {
                    return None;
                }
                let at = self.0;
                self.0 += 1;
                Some(MapDeserializer::new(
                    [("sample", at), ("gain_permille", 1000)].into_iter(),
                ))
            }

            fn size_hint(&self) -> (usize, Option<usize>) {
                (usize::MAX, Some(usize::MAX))
            }
        }
        let keys = bounded_keys(SeqDeserializer::<_, Error>::new(HostileHint(0)))?;
        assert_eq!(keys, envelope(2, &[(0, 1000), (1, 1000)]).keys);

        let eight = (0_u64..8).map(|at| (at, 1000)).collect::<Vec<_>>();
        let tied = envelope(8, &eight);
        let valid = serde_json::to_string(&tied)?;
        assert_eq!(serde_json::from_str::<A1GainEnvelope>(&valid)?, tied);
        let above = format!(
            "{}{},{}0{}]}}",
            valid.trim_end_matches("]}"),
            "",
            "[".repeat(180),
            "]".repeat(180),
        );
        let reject = serde_json::from_reader::<_, A1GainEnvelope>(above.as_bytes()).unwrap_err();
        assert!(reject.to_string().contains("не более 8"), "{reject}");
        Ok(())
    }
}
