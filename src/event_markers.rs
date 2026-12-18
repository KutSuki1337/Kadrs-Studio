//! Standalone authored Program observations. They neither reference an edit
//! clip nor affect trimming, rendering, snapping, Rhythm or Impact.

use crate::{
    cue_draft::SourceSeal,
    killfeed_source::{Stamp, MAX_FRAMES},
};
use anyhow::{ensure, Result};
use serde::{
    de::{self, value::MapAccessDeserializer, IgnoredAny, MapAccess, SeqAccess, Visitor},
    ser::SerializeStruct,
    Deserialize, Deserializer, Serialize, Serializer,
};
use std::cmp::Ordering;
use std::fmt;
use std::marker::PhantomData;

pub const MAX_EVENT_MARKERS: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventMarker {
    /// Original Program frame ordinate on the authored grid, not the
    /// currently selected output/export cadence.
    pub frame: u64,
    pub fps: u32,
    pub source: SourceSeal,
    pub stamp: Stamp,
}

pub const fn supports_fps(fps: u32) -> bool {
    matches!(fps, 24 | 30 | 60 | 120)
}

fn common_divisor(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

pub(crate) fn validate_program_time(frame: u64, fps: u32) -> Result<()> {
    ensure!(
        supports_fps(fps) && u128::from(frame) * 1_000 <= u128::from(u64::MAX) * u128::from(fps),
        "Метка наблюдения вне точной шкалы Program 24/30/60/120"
    );
    Ok(())
}

pub(crate) fn compare_time(a_frame: u64, a_fps: u32, b_frame: u64, b_fps: u32) -> Ordering {
    (u128::from(a_frame) * u128::from(b_fps)).cmp(&(u128::from(b_frame) * u128::from(a_fps)))
}

impl EventMarker {
    pub fn validate(&self) -> Result<()> {
        validate_program_time(self.frame, self.fps)?;
        self.source.validate()?;
        let Stamp {
            ordinal,
            pts,
            num,
            den,
        } = self.stamp;
        ensure!(
            ordinal < MAX_FRAMES
                && pts >= 0
                && (1..=i32::MAX as u32).contains(&num)
                && (1..=i32::MAX as u32).contains(&den)
                && common_divisor(num, den) == 1
                && (pts as u128) * u128::from(num) < 60 * u128::from(den)
                && (pts as u128) * u128::from(num) * u128::from(self.fps)
                    == u128::from(ordinal) * u128::from(den),
            "Наблюдённый PTS не совпадает с исходным кадром на точной сетке Program"
        );
        Ok(())
    }

    pub(crate) fn time_cmp(&self, other: &Self) -> Ordering {
        compare_time(self.frame, self.fps, other.frame, other.fps)
    }
}

pub(crate) fn validate_event_markers(markers: &[EventMarker]) -> Result<()> {
    ensure!(
        markers.len() <= MAX_EVENT_MARKERS,
        "В проекте поддерживается не больше {MAX_EVENT_MARKERS} меток наблюдений"
    );
    for marker in markers {
        marker.validate()?;
    }
    ensure!(
        markers
            .windows(2)
            .all(|pair| pair[0].time_cmp(&pair[1]).is_lt()),
        "Метки наблюдений должны иметь разные точные времена Program в возрастающем порядке"
    );
    Ok(())
}

impl Serialize for EventMarker {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        self.validate().map_err(serde::ser::Error::custom)?;
        #[derive(Serialize)]
        struct Seal<'a> {
            bytes: u64,
            sha256: &'a str,
        }
        let mut state = serializer.serialize_struct("EventMarker", 4)?;
        state.serialize_field("frame", &self.frame)?;
        state.serialize_field("fps", &self.fps)?;
        state.serialize_field(
            "source",
            &Seal {
                bytes: self.source.bytes,
                sha256: &self.source.sha256,
            },
        )?;
        state.serialize_field("stamp", &self.stamp)?;
        state.end()
    }
}

// Request an actual JSON object at each level, not the tuple form
// accepted by serde's derived struct deserializer. Duplicate keys are
// rejected by the derived DTO; don't turn them into a JSON Value first.
struct Named<T>(T);
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Named<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Object<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
            type Value = Named<T>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a named event marker object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Named)
            }
        }
        d.deserialize_map(Object(PhantomData))
    }
}

fn digest<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    struct Sha256;
    impl Visitor<'_> for Sha256 {
        type Value = String;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a lowercase 64-digit SHA-256")
        }
        fn visit_str<E: de::Error>(self, s: &str) -> std::result::Result<Self::Value, E> {
            if s.len() != 64 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                return Err(E::custom("invalid event marker SHA-256"));
            }
            Ok(s.to_owned())
        }
    }
    d.deserialize_str(Sha256)
}

impl<'de> Deserialize<'de> for EventMarker {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Seal {
            bytes: u64,
            #[serde(deserialize_with = "digest")]
            sha256: String,
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Position {
            ordinal: u32,
            pts: i64,
            num: u32,
            den: u32,
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            frame: u64,
            fps: u32,
            source: Named<Seal>,
            stamp: Named<Position>,
        }

        let Named(Wire {
            frame,
            fps,
            source: Named(source),
            stamp: Named(stamp),
        }) = Named::<Wire>::deserialize(d)?;
        let marker = Self {
            frame,
            fps,
            source: SourceSeal {
                bytes: source.bytes,
                sha256: source.sha256,
            },
            stamp: Stamp {
                ordinal: stamp.ordinal,
                pts: stamp.pts,
                num: stamp.num,
                den: stamp.den,
            },
        };
        marker.validate().map_err(de::Error::custom)?;
        Ok(marker)
    }
}

pub(crate) fn deserialize_event_markers<'de, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<Vec<EventMarker>, D::Error> {
    struct Markers;
    impl<'de> Visitor<'de> for Markers {
        type Value = Vec<EventMarker>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "a nonempty sorted list of at most {MAX_EVENT_MARKERS} event markers"
            )
        }
        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut rows: Vec<EventMarker> = Vec::new();
            while rows.len() < MAX_EVENT_MARKERS {
                match seq.next_element::<EventMarker>()? {
                    Some(marker) => {
                        if rows.last().is_some_and(|p| !p.time_cmp(&marker).is_lt()) {
                            return Err(de::Error::custom(
                                "event markers must be ordered with unique Program times",
                            ));
                        }
                        rows.push(marker);
                    }
                    None if rows.is_empty() => {
                        return Err(de::Error::custom(
                            "omit the event_markers field if there are no observations",
                        ));
                    }
                    None => return Ok(rows),
                }
            }
            if seq.next_element::<IgnoredAny>()?.is_some() {
                return Err(de::Error::custom("too many event markers"));
            }
            Ok(rows)
        }
    }
    d.deserialize_seq(Markers)
}
