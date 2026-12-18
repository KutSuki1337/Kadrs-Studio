//! Path-free identity for one strictly reviewed V1 source.
//! This module validates only the stored identity's shape. A source
//! witness must separately measure an original's bytes and SHA-256.

use anyhow::{ensure, Result};
use serde::{
    de::{self, MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::fmt;

pub const MAX_RELINK_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RelinkFingerprint {
    pub bytes: u64,
    pub sha256: String,
}

impl RelinkFingerprint {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            valid_byte_count(self.bytes),
            "Отпечаток исходника требует размер от 1 байта до 256 МиБ"
        );
        ensure!(
            canonical_sha256(&self.sha256),
            "SHA-256 исходника должен содержать ровно 64 строчные шестнадцатеричные цифры"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RelinkPin {
    pub clip_id: u64,
    pub fingerprint: RelinkFingerprint,
}

impl RelinkPin {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.clip_id != 0,
            "Для отпечатка исходника нужен ID клипа V1"
        );
        self.fingerprint.validate()
    }
}

fn valid_byte_count(bytes: u64) -> bool {
    (1..=MAX_RELINK_BYTES).contains(&bytes)
}

fn canonical_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

// Read identifiers without retaining arbitrary input. Diagnostic strings
// also remain bounded rather than copying arbitrary rejected field names.
enum Field {
    Bytes,
    Sha256,
    ClipId,
    Fingerprint,
}

impl<'de> Deserialize<'de> for Field {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Name;
        impl<'de> Visitor<'de> for Name {
            type Value = Field;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a named original-media identity field")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<Field, E> {
                match value {
                    "bytes" => Ok(Field::Bytes),
                    "sha256" => Ok(Field::Sha256),
                    "clip_id" => Ok(Field::ClipId),
                    "fingerprint" => Ok(Field::Fingerprint),
                    _ => Err(E::custom("unknown original-media identity field")),
                }
            }
        }
        d.deserialize_identifier(Name)
    }
}

fn read_sha256<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    struct Sha256;
    impl<'de> Visitor<'de> for Sha256 {
        type Value = String;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("exactly 64 lowercase ASCII hexadecimal digits")
        }

        fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<String, E> {
            if canonical_sha256(value) {
                // Borrowing deserializers take only this bounded owned
                // allocation. Rejected input is not copied by this model.
                Ok(value.to_owned())
            } else {
                Err(E::custom("invalid lowercase SHA-256 for original media"))
            }
        }
    }
    d.deserialize_str(Sha256)
}

struct CheckedDigest(String);
impl<'de> Deserialize<'de> for CheckedDigest {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        read_sha256(d).map(Self)
    }
}

impl<'de> Deserialize<'de> for RelinkFingerprint {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Named;
        impl<'de> Visitor<'de> for Named {
            type Value = RelinkFingerprint;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a named original-media fingerprint")
            }

            fn visit_map<M: MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let mut bytes = None;
                let mut sha256 = None;
                while let Some(field) = map.next_key::<Field>()? {
                    match field {
                        Field::Bytes => {
                            if bytes.is_some() {
                                return Err(de::Error::duplicate_field("bytes"));
                            }
                            let value = map.next_value::<u64>()?;
                            if !valid_byte_count(value) {
                                return Err(de::Error::custom("original-media bytes out of range"));
                            }
                            bytes = Some(value);
                        }
                        Field::Sha256 => {
                            if sha256.is_some() {
                                return Err(de::Error::duplicate_field("sha256"));
                            }
                            sha256 = Some(map.next_value::<CheckedDigest>()?.0);
                        }
                        _ => {
                            return Err(de::Error::custom(
                                "unknown original-media fingerprint field",
                            ))
                        }
                    }
                }
                Ok(RelinkFingerprint {
                    bytes: bytes.ok_or_else(|| de::Error::missing_field("bytes"))?,
                    sha256: sha256.ok_or_else(|| de::Error::missing_field("sha256"))?,
                })
            }
        }

        d.deserialize_map(Named)
    }
}

impl<'de> Deserialize<'de> for RelinkPin {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Named;
        impl<'de> Visitor<'de> for Named {
            type Value = RelinkPin;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a named original-media pin")
            }

            fn visit_map<M: MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let mut clip_id = None;
                let mut fingerprint = None;
                while let Some(field) = map.next_key::<Field>()? {
                    match field {
                        Field::ClipId => {
                            if clip_id.is_some() {
                                return Err(de::Error::duplicate_field("clip_id"));
                            }
                            let id = map.next_value::<u64>()?;
                            if id == 0 {
                                return Err(de::Error::custom(
                                    "original-media pin requires a positive clip ID",
                                ));
                            }
                            clip_id = Some(id);
                        }
                        Field::Fingerprint => {
                            if fingerprint.is_some() {
                                return Err(de::Error::duplicate_field("fingerprint"));
                            }
                            fingerprint = Some(map.next_value::<RelinkFingerprint>()?);
                        }
                        _ => return Err(de::Error::custom("unknown original-media pin field")),
                    }
                }
                Ok(RelinkPin {
                    clip_id: clip_id.ok_or_else(|| de::Error::missing_field("clip_id"))?,
                    fingerprint: fingerprint
                        .ok_or_else(|| de::Error::missing_field("fingerprint"))?,
                })
            }
        }

        d.deserialize_map(Named)
    }
}

/// At most sixteen V1 instances of the one reviewed local original.
pub const MAX_RELINK_GROUP_CLIPS: usize = 16;
const MIN_RELINK_GROUP_CLIPS: usize = 2;

/// Path-free shared identity. The group stores stable IDs in numerical
/// order; the timeline separately proves that they are the entire group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RelinkGroupPin {
    pub clip_ids: Vec<u64>,
    pub fingerprint: RelinkFingerprint,
}

impl RelinkGroupPin {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (MIN_RELINK_GROUP_CLIPS..=MAX_RELINK_GROUP_CLIPS).contains(&self.clip_ids.len()),
            "Групповой отпечаток требует от {MIN_RELINK_GROUP_CLIPS} до {MAX_RELINK_GROUP_CLIPS} клипов V1"
        );
        ensure!(
            self.clip_ids[0] != 0 && self.clip_ids.windows(2).all(|pair| pair[0] < pair[1]),
            "ID группы должны быть положительными, уникальными и строго возрастающими"
        );
        self.fingerprint.validate()
    }
}

enum GroupField {
    ClipIds,
    Fingerprint,
}

impl<'de> Deserialize<'de> for GroupField {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Name;
        impl<'de> Visitor<'de> for Name {
            type Value = GroupField;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a named original-media group field")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<GroupField, E> {
                match value {
                    "clip_ids" => Ok(GroupField::ClipIds),
                    "fingerprint" => Ok(GroupField::Fingerprint),
                    _ => Err(E::custom("unknown original-media group field")),
                }
            }
        }
        d.deserialize_identifier(Name)
    }
}

struct SortedClipIds(Vec<u64>);

impl<'de> Deserialize<'de> for SortedClipIds {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Bounded;
        impl<'de> Visitor<'de> for Bounded {
            type Value = SortedClipIds;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(
                    f,
                    "{MIN_RELINK_GROUP_CLIPS} to {MAX_RELINK_GROUP_CLIPS} ascending positive V1 clip IDs"
                )
            }

            fn visit_seq<A: de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                // Don't trust size_hint or allocate from an untrusted
                // count. At most 128 bytes of ID scratch; one owned Vec
                // of the exact valid length only once the list ends.
                let mut ids = [0u64; MAX_RELINK_GROUP_CLIPS];
                let mut count = 0;
                let mut previous = 0;
                for slot in &mut ids {
                    let Some(id) = seq.next_element::<u64>()? else {
                        break;
                    };
                    if id <= previous {
                        return Err(de::Error::custom(
                            "original-media group clip IDs must be positive and strictly increasing",
                        ));
                    }
                    *slot = id;
                    previous = id;
                    count += 1;
                }
                if count == MAX_RELINK_GROUP_CLIPS {
                    struct TooMany;
                    impl<'de> Deserialize<'de> for TooMany {
                        fn deserialize<D: Deserializer<'de>>(
                            _: D,
                        ) -> std::result::Result<Self, D::Error> {
                            // Refuse a seventeenth position before parsing
                            // an arbitrary payload at that position.
                            Err(de::Error::custom("too many original-media group clip IDs"))
                        }
                    }
                    seq.next_element::<TooMany>()?;
                }
                if count < MIN_RELINK_GROUP_CLIPS {
                    return Err(de::Error::custom("too few original-media group clip IDs"));
                }
                Ok(SortedClipIds(ids[..count].to_vec()))
            }
        }

        d.deserialize_seq(Bounded)
    }
}

impl<'de> Deserialize<'de> for RelinkGroupPin {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Named;
        impl<'de> Visitor<'de> for Named {
            type Value = RelinkGroupPin;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a named original-media group pin")
            }

            fn visit_map<M: MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let mut clip_ids = None;
                let mut fingerprint = None;
                while let Some(field) = map.next_key::<GroupField>()? {
                    match field {
                        GroupField::ClipIds => {
                            if clip_ids.is_some() {
                                return Err(de::Error::duplicate_field("clip_ids"));
                            }
                            clip_ids = Some(map.next_value::<SortedClipIds>()?.0);
                        }
                        GroupField::Fingerprint => {
                            if fingerprint.is_some() {
                                return Err(de::Error::duplicate_field("fingerprint"));
                            }
                            fingerprint = Some(map.next_value::<RelinkFingerprint>()?);
                        }
                    }
                }
                Ok(RelinkGroupPin {
                    clip_ids: clip_ids.ok_or_else(|| de::Error::missing_field("clip_ids"))?,
                    fingerprint: fingerprint
                        .ok_or_else(|| de::Error::missing_field("fingerprint"))?,
                })
            }
        }

        d.deserialize_map(Named)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_str, to_string};

    const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn named(bytes: u64) -> String {
        format!(r#"{{"bytes":{bytes},"sha256":"{HASH}"}}"#)
    }

    #[test]
    fn wire_round_trip_has_only_inclusive_byte_extent_digest_and_nonzero_id() -> Result<()> {
        for bytes in [1, MAX_RELINK_BYTES] {
            let encoded = named(bytes);
            let value = RelinkFingerprint {
                bytes,
                sha256: HASH.to_owned(),
            };
            value.validate()?;
            assert_eq!(from_str::<RelinkFingerprint>(&encoded)?, value);
            assert_eq!(to_string(&value)?, encoded);

            let pin = RelinkPin {
                clip_id: u64::MAX,
                fingerprint: value,
            };
            let pin_wire = format!(r#"{{"clip_id":18446744073709551615,"fingerprint":{encoded}}}"#);
            pin.validate()?;
            assert_eq!(from_str::<RelinkPin>(&pin_wire)?, pin);
            assert_eq!(to_string(&pin)?, pin_wire);
            assert_eq!(
                from_str::<RelinkPin>(&format!(
                    r#"{{"fingerprint":{encoded},"clip_id":18446744073709551615}}"#
                ))?,
                pin
            );
        }
        assert_eq!(MAX_RELINK_BYTES, 268_435_456);
        Ok(())
    }

    #[test]
    fn direct_construction_and_wire_reject_invalid_extents_and_digest_text() {
        for bytes in [0, MAX_RELINK_BYTES + 1, u64::MAX] {
            assert!(RelinkFingerprint {
                bytes,
                sha256: HASH.to_owned()
            }
            .validate()
            .is_err());
            assert!(from_str::<RelinkFingerprint>(&named(bytes)).is_err());
        }
        for wrong in [
            String::new(),
            HASH.to_ascii_uppercase(),
            format!(" {HASH}"),
            format!("{HASH}\n"),
            format!("g{}", &HASH[1..]),
            format!("é{}", &HASH[2..]), // same byte length, non-ASCII
            HASH[..63].to_owned(),
            "0".repeat(64 * 1024),
        ] {
            let err = RelinkFingerprint {
                bytes: 2,
                sha256: wrong,
            };
            assert!(err.validate().is_err());
            let input = to_string(&err).unwrap();
            let failure = from_str::<RelinkFingerprint>(&input).unwrap_err();
            assert!(failure.to_string().starts_with("invalid lowercase SHA-256"));
            assert!(failure.to_string().len() < 112);
        }

        assert!(RelinkPin {
            clip_id: 0,
            fingerprint: from_str(&named(1)).unwrap()
        }
        .validate()
        .is_err());
        for wire in [
            format!(r#"{{"bytes":-1,"sha256":"{HASH}"}}"#),
            format!(r#"{{"bytes":1.0,"sha256":"{HASH}"}}"#),
            format!(r#"{{"bytes":"1","sha256":"{HASH}"}}"#),
            format!(r#"{{"bytes":18446744073709551616,"sha256":"{HASH}"}}"#),
            r#"{"bytes":1,"sha256":null}"#.to_owned(),
            r#"{"bytes":1,"sha256":[1,2]}"#.to_owned(),
        ] {
            assert!(from_str::<RelinkFingerprint>(&wire).is_err(), "{wire}");
        }
    }

    #[test]
    fn named_only_at_both_levels_with_no_paths_duplicates_nulls_or_aliases() {
        let valid = named(17);
        for wire in [
            "null".to_owned(),
            "{}".to_owned(),
            format!(r#"[17,"{HASH}"]"#),
            format!(r#"{{"bytes":17,"sha256":"{HASH}","path":"candidate.mov"}}"#),
            format!(r#"{{"bytes":17,"bytes":17,"sha256":"{HASH}"}}"#),
            format!(r#"{{"bytes":17,"sha256":"{HASH}","sha256":"{HASH}"}}"#),
            format!(r#"{{"bytes":17,"sha256":"{HASH}","clip_id":21}}"#),
            format!(r#"{{"byte_size":17,"sha256":"{HASH}"}}"#),
            format!(r#"{{"sha256":"{HASH}"}}"#),
            r#"{"bytes":17}"#.to_owned(),
        ] {
            assert!(from_str::<RelinkFingerprint>(&wire).is_err(), "{wire}");
            let wrapper = format!(r#"{{"clip_id":12,"fingerprint":{wire}}}"#);
            assert!(from_str::<RelinkPin>(&wrapper).is_err(), "{wrapper}");
        }
        for wire in [
            "null".to_owned(),
            "{}".to_owned(),
            format!(r#"[12,{valid}]"#),
            format!(r#"{{"clip_id":0,"fingerprint":{valid}}}"#),
            format!(r#"{{"clip_id":-1,"fingerprint":{valid}}}"#),
            format!(r#"{{"clip_id":1.0,"fingerprint":{valid}}}"#),
            format!(r#"{{"clip_id":1,"clip_id":1,"fingerprint":{valid}}}"#),
            format!(r#"{{"clip_id":1,"fingerprint":{valid},"fingerprint":{valid}}}"#),
            format!(r#"{{"clip_id":1,"fingerprint":{valid},"path":"relative.mov"}}"#),
            format!(r#"{{"clip_id":1,"fingerprint":{valid},"bytes":17}}"#),
            format!(r#"{{"id":1,"fingerprint":{valid}}}"#),
            format!(r#"{{"fingerprint":{valid}}}"#),
            r#"{"clip_id":12}"#.to_owned(),
        ] {
            assert!(from_str::<RelinkPin>(&wire).is_err(), "{wire}");
        }
    }

    #[test]
    fn refuses_unexpected_keys_and_duplicate_values_before_reading_hostile_payload() {
        let deeply_nested = format!("{}0{}", "[".repeat(256), "]".repeat(256));
        let invalid = format!(
            r#"{{"bytes":17,"sha256":"{HASH}","{}":{deeply_nested}}}"#,
            "x".repeat(8_192)
        );
        let err = from_str::<RelinkFingerprint>(&invalid)
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("unknown original-media identity field"));
        assert!(err.len() < 112);

        let duplicate = format!(r#"{{"bytes":17,"sha256":"{HASH}","sha256":{deeply_nested}}}"#);
        let err = from_str::<RelinkFingerprint>(&duplicate)
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("duplicate field"));
        let duplicate = format!(
            r#"{{"fingerprint":{},"clip_id":1,"fingerprint":{deeply_nested}}}"#,
            named(17)
        );
        let err = from_str::<RelinkPin>(&duplicate).unwrap_err().to_string();
        assert!(err.starts_with("duplicate field"));
    }
}

#[cfg(test)]
mod group_tests {
    use super::*;
    use serde_json::{from_str, to_string};

    const FINGERPRINT: &str = r#"{"bytes":268435456,"sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}"#;

    fn named(ids: &str) -> String {
        format!(r#"{{"clip_ids":{ids},"fingerprint":{FINGERPRINT}}}"#)
    }

    #[test]
    fn group_min_max_and_stable_order_round_trip_without_changing_single_wire() -> Result<()> {
        let pair = vec![12, u64::MAX];
        let full = (101..=116).collect::<Vec<u64>>();
        assert_eq!(full.len(), MAX_RELINK_GROUP_CLIPS);
        for ids in [pair, full] {
            let id_wire = to_string(&ids)?;
            let wire = named(&id_wire);
            let pin = RelinkGroupPin {
                clip_ids: ids,
                fingerprint: from_str(FINGERPRINT)?,
            };
            pin.validate()?;
            assert_eq!(to_string(&pin)?, wire);
            assert_eq!(from_str::<RelinkGroupPin>(&wire)?, pin);
            let swapped = format!(r#"{{"fingerprint":{FINGERPRINT},"clip_ids":{id_wire}}}"#);
            assert_eq!(from_str::<RelinkGroupPin>(&swapped)?, pin);
            assert!(from_str::<RelinkPin>(&wire).is_err());
        }
        let one = format!(r#"{{"clip_id":12,"fingerprint":{FINGERPRINT}}}"#);
        let pin: RelinkPin = from_str(&one)?;
        pin.validate()?;
        assert_eq!(to_string(&pin)?, one);
        assert!(from_str::<RelinkGroupPin>(&one).is_err());
        Ok(())
    }

    #[test]
    fn rejects_illegal_membership_at_wire_and_direct_validation_boundaries() -> Result<()> {
        let fingerprint: RelinkFingerprint = from_str(FINGERPRINT)?;
        let too_many = (1..=17).collect::<Vec<u64>>();
        for clip_ids in [
            vec![],
            vec![1],
            vec![0, 1],
            vec![1, 0],
            vec![1, 1],
            vec![2, 1],
            vec![1, u64::MAX, 3],
            too_many,
        ] {
            assert!(from_str::<RelinkGroupPin>(&named(&to_string(&clip_ids)?)).is_err());
            assert!(RelinkGroupPin {
                clip_ids,
                fingerprint: fingerprint.clone(),
            }
            .validate()
            .is_err());
        }
        for bad_list in [
            "null",
            "12",
            "true",
            r#"{"0":1,"1":2}"#,
            r#"[1,"2"]"#,
            "[1,2.0]",
            "[1,-2]",
            "[1,18446744073709551616]",
            "[1,[2]]",
        ] {
            assert!(
                from_str::<RelinkGroupPin>(&named(bad_list)).is_err(),
                "{bad_list}"
            );
        }
        for fingerprint in [
            RelinkFingerprint {
                bytes: 0,
                ..fingerprint.clone()
            },
            RelinkFingerprint {
                sha256: fingerprint.sha256.to_ascii_uppercase(),
                ..fingerprint.clone()
            },
        ] {
            let pin = RelinkGroupPin {
                clip_ids: vec![1, 2],
                fingerprint,
            };
            assert!(pin.validate().is_err());
            assert!(from_str::<RelinkGroupPin>(&to_string(&pin)?).is_err());
        }
        Ok(())
    }

    #[test]
    fn refuses_alternate_nested_shapes_nulls_missing_aliases_and_unexpected_fields() {
        for wire in [
            "null".to_owned(),
            "{}".to_owned(),
            format!(r#"[[1,2],{FINGERPRINT}]"#),
            format!(r#"{{"fingerprint":{FINGERPRINT}}}"#),
            r#"{"clip_ids":[1,2]}"#.to_owned(),
            r#"{"clip_ids":[1,2],"fingerprint":null}"#.to_owned(),
            r#"{"clip_ids":[1,2],"fingerprint":[1,"fake"]}"#.to_owned(),
            format!(r#"{{"ids":[1,2],"fingerprint":{FINGERPRINT}}}"#),
            format!(r#"{{"clip_ids":[1,2],"fingerprint":{FINGERPRINT},"path":"replacement.mov"}}"#),
            format!(r#"{{"clip_ids":[1,2],"fingerprint":{FINGERPRINT},"clip_id":1}}"#),
            format!(r#"{{"clip_ids":[1,2],"clip_ids":[1,2],"fingerprint":{FINGERPRINT}}}"#),
            format!(
                r#"{{"clip_ids":[1,2],"fingerprint":{FINGERPRINT},"fingerprint":{FINGERPRINT}}}"#
            ),
        ] {
            assert!(from_str::<RelinkGroupPin>(&wire).is_err(), "{wire}");
        }
    }

    #[test]
    fn bounded_reader_ignores_huge_hints_and_refuses_before_hostile_seventeenth_value() {
        struct InflatedHint(u64);
        impl<'de> de::SeqAccess<'de> for InflatedHint {
            type Error = de::value::Error;

            fn next_element_seed<T: de::DeserializeSeed<'de>>(
                &mut self,
                seed: T,
            ) -> std::result::Result<Option<T::Value>, Self::Error> {
                match self.0 {
                    4 | 8 => {
                        let id = self.0;
                        self.0 += 4;
                        seed.deserialize(de::value::U64Deserializer::new(id))
                            .map(Some)
                    }
                    _ => Ok(None),
                }
            }

            fn size_hint(&self) -> Option<usize> {
                Some(usize::MAX)
            }
        }
        let valid =
            SortedClipIds::deserialize(de::value::SeqAccessDeserializer::new(InflatedHint(4)))
                .unwrap();
        assert_eq!(valid.0, vec![4, 8]);
        let full = (1..=16)
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let payload = format!("{}0{}", "[".repeat(300), "]".repeat(300));
        let too_many = named(&format!("[{full},{payload}]"));
        let err = from_str::<RelinkGroupPin>(&too_many)
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("too many original-media group clip IDs"),
            "{err}"
        );
        let duplicate =
            format!(r#"{{"clip_ids":[1,2],"fingerprint":{FINGERPRINT},"clip_ids":{payload}}}"#);
        let err = from_str::<RelinkGroupPin>(&duplicate)
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("duplicate field"), "{err}");
    }
}
