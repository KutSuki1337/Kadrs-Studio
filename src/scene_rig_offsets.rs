//! Bounded, authored parent-space translations layered over an immutable rig.

use crate::{
    scene_mesh::SceneMeshId,
    scene_rig::{SceneRig, MAX_RIG_JOINTS, MAX_RIG_TIME_US, MAX_SCENE_RIGS},
};
use anyhow::{ensure, Result};
use serde::de::{Error as _, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::{collections::BTreeMap, fmt, marker::PhantomData, sync::Arc};

pub const MAX_RIG_OFFSET_TRACKS: usize = 4;
pub const MAX_RIG_OFFSET_KEYS: usize = 32;
pub const MAX_RIG_OFFSET_ABS: f32 = 10.0;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RigOffsetKey {
    pub time_us: u32,
    pub delta: [f32; 3],
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RigOffsetTrack {
    pub node: u16,
    #[serde(deserialize_with = "read_keys")]
    pub keys: Vec<RigOffsetKey>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RigOffsetTracks {
    #[serde(deserialize_with = "read_tracks")]
    pub tracks: Vec<RigOffsetTrack>,
}

impl RigOffsetTracks {
    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn track(&self, node: u16) -> Option<&RigOffsetTrack> {
        self.tracks.iter().find(|track| track.node == node)
    }

    pub fn validate(&self, rig: &SceneRig, duration_ms: u64) -> Result<()> {
        self.validate_up_to(rig, u128::from(duration_ms) * 1_000)
    }

    pub(crate) fn validate_for_rig(&self, rig: &SceneRig) -> Result<()> {
        self.validate_up_to(rig, u128::from(MAX_RIG_TIME_US))
    }

    fn validate_up_to(&self, rig: &SceneRig, max_time_us: u128) -> Result<()> {
        ensure!(
            self.tracks.len() <= MAX_RIG_OFFSET_TRACKS,
            "At most {MAX_RIG_OFFSET_TRACKS} joint offset tracks per rig"
        );
        ensure!(rig.joints.len() <= MAX_RIG_JOINTS, "Too many rig joints");
        let mut seen = [None; MAX_RIG_OFFSET_TRACKS];
        for (i, track) in self.tracks.iter().enumerate() {
            ensure!(
                rig.joints.iter().any(|joint| joint.node == track.node),
                "Rig offset targets missing or non-joint node {}",
                track.node
            );
            ensure!(
                !seen[..i].contains(&Some(track.node)),
                "Duplicate rig offset track for joint {}",
                track.node
            );
            seen[i] = Some(track.node);
            ensure!(
                (1..=MAX_RIG_OFFSET_KEYS).contains(&track.keys.len()),
                "Joint offset track needs 1–{MAX_RIG_OFFSET_KEYS} keys"
            );
            let mut last_time = None;
            for key in &track.keys {
                ensure!(
                    key.time_us <= MAX_RIG_TIME_US && u128::from(key.time_us) <= max_time_us,
                    "Joint offset key is outside the scene duration (maximum 60 seconds)"
                );
                ensure!(
                    last_time.is_none_or(|old| old < key.time_us),
                    "Joint offset key times must be strictly increasing and unique"
                );
                ensure!(
                    key.delta
                        .iter()
                        .all(|v| (-MAX_RIG_OFFSET_ABS..=MAX_RIG_OFFSET_ABS).contains(v)),
                    "Joint offset components must be finite and within ±{MAX_RIG_OFFSET_ABS}"
                );
                last_time = Some(key.time_us);
            }
        }
        Ok(())
    }
}

impl RigOffsetTrack {
    /// Called only on validated storage at a finite nonnegative sample.
    pub(crate) fn sample(&self, time_us: f64) -> [f64; 3] {
        let next = self
            .keys
            .partition_point(|key| f64::from(key.time_us) <= time_us);
        let (from, first) = if next == 0 {
            (0., [0.; 3])
        } else {
            let key = self.keys[next - 1];
            (f64::from(key.time_us), key.delta.map(f64::from))
        };
        let Some(key) = self.keys.get(next) else {
            return first;
        };
        let phase = (time_us - from) / (f64::from(key.time_us) - from);
        std::array::from_fn(|i| first[i] + (f64::from(key.delta[i]) - first[i]) * phase)
    }
}

pub(crate) fn deserialize_rig_offsets<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<SceneMeshId, Arc<RigOffsetTracks>>, D::Error> {
    struct Assets;
    impl<'de> Visitor<'de> for Assets {
        type Value = BTreeMap<SceneMeshId, Arc<RigOffsetTracks>>;
        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                out,
                "at most {MAX_SCENE_RIGS} rigs with authored joint offsets"
            )
        }
        fn visit_map<A: MapAccess<'de>>(self, mut source: A) -> Result<Self::Value, A::Error> {
            if source
                .size_hint()
                .is_some_and(|count| count > MAX_SCENE_RIGS)
            {
                return Err(A::Error::custom("Too many rigs with joint offsets"));
            }
            let mut result = BTreeMap::new();
            while let Some(id) = source.next_key::<SceneMeshId>()? {
                if id.0 == 0 || result.contains_key(&id) || result.len() >= MAX_SCENE_RIGS {
                    return Err(A::Error::custom(
                        "Zero, duplicate or excessive rig offset asset ID",
                    ));
                }
                let tracks: RigOffsetTracks = source.next_value()?;
                if tracks.is_empty() {
                    return Err(A::Error::custom("Empty rig offset asset must be omitted"));
                }
                result.insert(id, Arc::new(tracks));
            }
            Ok(result)
        }
    }
    d.deserialize_map(Assets)
}

fn read_tracks<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<RigOffsetTrack>, D::Error> {
    let tracks = read_bounded::<D, RigOffsetTrack, MAX_RIG_OFFSET_TRACKS>(d)?;
    for (i, track) in tracks.iter().enumerate() {
        if tracks[..i].iter().any(|other| other.node == track.node) {
            return Err(D::Error::custom("Duplicate rig offset track"));
        }
    }
    Ok(tracks)
}

fn read_keys<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<RigOffsetKey>, D::Error> {
    let keys = read_bounded::<D, RigOffsetKey, MAX_RIG_OFFSET_KEYS>(d)?;
    if keys.is_empty() {
        return Err(D::Error::custom("Empty rig offset track must be omitted"));
    }
    if keys
        .windows(2)
        .any(|pair| pair[0].time_us >= pair[1].time_us)
    {
        return Err(D::Error::custom("Duplicate or unordered joint offset key"));
    }
    Ok(keys)
}

fn read_bounded<'de, D, T, const LIMIT: usize>(d: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Entries<T, const LIMIT: usize>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const LIMIT: usize> Visitor<'de> for Entries<T, LIMIT> {
        type Value = Vec<T>;
        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(out, "at most {LIMIT} rig offset entries")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut source: A) -> Result<Self::Value, A::Error> {
            let size = source.size_hint().unwrap_or(0);
            if size > LIMIT {
                return Err(A::Error::invalid_length(size, &self));
            }
            let mut entries = Vec::with_capacity(size);
            while entries.len() < LIMIT {
                let Some(entry) = source.next_element()? else {
                    return Ok(entries);
                };
                if entries.len() == entries.capacity() {
                    entries.reserve_exact(entries.len().max(4).min(LIMIT - entries.len()));
                }
                entries.push(entry);
            }
            if source.next_element::<IgnoredAny>()?.is_some() {
                return Err(A::Error::invalid_length(LIMIT + 1, &self));
            }
            Ok(entries)
        }
    }
    d.deserialize_seq(Entries::<T, LIMIT>(PhantomData))
}
