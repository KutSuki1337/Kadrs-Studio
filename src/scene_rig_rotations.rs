//! Authored rotations relative to each sampled TRS joint's local frame.

use crate::{
    scene_mesh::SceneMeshId,
    scene_rig::{SceneRig, MAX_RIG_JOINTS, MAX_RIG_TIME_US, MAX_SCENE_RIGS},
};
use anyhow::{ensure, Result};
use serde::de::{Error as _, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::{collections::BTreeMap, fmt, marker::PhantomData, sync::Arc};

pub const MAX_RIG_ROTATION_TRACKS: usize = 4;
pub const MAX_RIG_ROTATION_KEYS: usize = 32;
/// Allowed absolute error in quaternion norm, not in squared norm.
pub const RIG_ROTATION_UNIT_TOLERANCE: f64 = 1e-3;
const IDENTITY: [f64; 4] = [0., 0., 0., 1.];

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RigRotationKey {
    pub time_us: u32,
    pub rotation_xyzw: [f32; 4],
}

impl RigRotationKey {
    /// Explicit signed axis angle. Axis is normalized; at ±180 degrees
    /// the first nonzero vector component selects a stable hemisphere.
    pub fn from_axis_angle(time_us: u32, axis: [f32; 3], degrees: f32) -> Result<Self> {
        ensure!(
            (-180.0..=180.0).contains(&degrees),
            "Joint rotation angle must be finite and between -180 and 180 degrees"
        );
        let xyz = axis.map(f64::from);
        let length = dot(xyz, xyz).sqrt();
        ensure!(
            length.is_finite() && length > 0.,
            "Joint rotation axis must be finite and nonzero"
        );
        let half = f64::from(degrees).to_radians() * 0.5;
        let s = half.sin() / length;
        let w = if degrees.abs() == 180.0 {
            0.
        } else {
            half.cos()
        };
        let q = hemisphere([xyz[0] * s, xyz[1] * s, xyz[2] * s, w]);
        let key = Self {
            time_us,
            rotation_xyzw: q.map(|v| if v == 0. { 0. } else { v as f32 }),
        };
        key.validate()?;
        Ok(key)
    }

    /// Canonical unsigned angle [0,180] with its corresponding signed axis.
    /// The identity displays as zero degrees about the default +Z axis.
    pub fn axis_angle_degrees(&self) -> Result<([f32; 3], f32)> {
        self.validate()?;
        let [x, y, z, w] = hemisphere(normalized(self.rotation_xyzw.map(f64::from)));
        let v = [x, y, z];
        let length = dot(v, v).sqrt();
        if length == 0. {
            return Ok(([0., 0., 1.], 0.));
        }
        let axis = v.map(|value| (value / length) as f32);
        Ok((axis, (2. * length.atan2(w)).to_degrees() as f32))
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.time_us <= MAX_RIG_TIME_US,
            "Joint rotation key is past 60 seconds"
        );
        let q = self.rotation_xyzw.map(f64::from);
        let norm = dot(q, q).sqrt();
        ensure!(
            (1. - RIG_ROTATION_UNIT_TOLERANCE..=1. + RIG_ROTATION_UNIT_TOLERANCE).contains(&norm),
            "Joint rotation quaternion must be finite and near unit length (norm tolerance ±{RIG_ROTATION_UNIT_TOLERANCE})"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RigRotationTrack {
    pub node: u16,
    #[serde(deserialize_with = "read_keys")]
    pub keys: Vec<RigRotationKey>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RigRotationTracks {
    #[serde(deserialize_with = "read_tracks")]
    pub tracks: Vec<RigRotationTrack>,
}

impl RigRotationTracks {
    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn track(&self, node: u16) -> Option<&RigRotationTrack> {
        self.tracks.iter().find(|track| track.node == node)
    }

    /// Constancy uses exact orientation equality, not a dot/tolerance cutout.
    /// Products of two finite f32 operands are represented exactly in f64.
    pub fn is_temporal(&self) -> bool {
        self.tracks.iter().any(|track| {
            let Some(first) = track.keys.first() else {
                return false;
            };
            (first.time_us > 0 && first.rotation_xyzw[..3] != [0.; 3])
                || track.keys[1..]
                    .iter()
                    .any(|key| !same_orientation(first.rotation_xyzw, key.rotation_xyzw))
        })
    }

    pub fn validate(&self, rig: &SceneRig, duration_ms: u64) -> Result<()> {
        self.validate_up_to(rig, u128::from(duration_ms) * 1_000)
    }

    pub(crate) fn validate_for_rig(&self, rig: &SceneRig) -> Result<()> {
        self.validate_up_to(rig, u128::from(MAX_RIG_TIME_US))
    }

    fn validate_up_to(&self, rig: &SceneRig, max_time_us: u128) -> Result<()> {
        ensure!(
            self.tracks.len() <= MAX_RIG_ROTATION_TRACKS,
            "Too many joint rotation tracks"
        );
        ensure!(rig.joints.len() <= MAX_RIG_JOINTS, "Too many rig joints");
        let mut seen = [None; MAX_RIG_ROTATION_TRACKS];
        for (i, track) in self.tracks.iter().enumerate() {
            ensure!(
                rig.is_rotation_joint(track.node),
                "Manual rotation needs a real TRS joint; matrix-authored or missing joint {}",
                track.node
            );
            ensure!(
                !seen[..i].contains(&Some(track.node)),
                "Duplicate joint rotation track"
            );
            seen[i] = Some(track.node);
            ensure!(
                (1..=MAX_RIG_ROTATION_KEYS).contains(&track.keys.len()),
                "Joint rotation track needs 1–{MAX_RIG_ROTATION_KEYS} keys"
            );
            let mut last_time = None;
            for key in &track.keys {
                key.validate()?;
                ensure!(
                    u128::from(key.time_us) <= max_time_us,
                    "Joint rotation key is outside the scene duration"
                );
                ensure!(
                    last_time.is_none_or(|old| old < key.time_us),
                    "Joint rotation key times must be strictly increasing and unique"
                );
                last_time = Some(key.time_us);
            }
        }
        Ok(())
    }
}

impl RigRotationTrack {
    /// Called only on validated storage at a finite nonnegative sample.
    pub(crate) fn sample(&self, time_us: f64) -> [f64; 4] {
        let next = self
            .keys
            .partition_point(|key| f64::from(key.time_us) <= time_us);
        let (from, first) = if next == 0 {
            (0., IDENTITY)
        } else {
            let key = self.keys[next - 1];
            (
                f64::from(key.time_us),
                normalized(key.rotation_xyzw.map(f64::from)),
            )
        };
        let Some(key) = self.keys.get(next) else {
            return first;
        };
        let target = normalized(key.rotation_xyzw.map(f64::from));
        let phase = (time_us - from) / (f64::from(key.time_us) - from);
        slerp(first, target, phase)
    }
}

fn same_orientation(a: [f32; 4], b: [f32; 4]) -> bool {
    let a = a.map(f64::from);
    let b = b.map(f64::from);
    let Some(i) = a.iter().position(|&component| component != 0.) else {
        return false;
    };
    b[i] != 0. && a.into_iter().zip(b).all(|(x, y)| x * b[i] == y * a[i])
}

fn hemisphere(q: [f64; 4]) -> [f64; 4] {
    if q[3] < 0. || (q[3] == 0. && q[..3].iter().find(|&&x| x != 0.).is_some_and(|&x| x < 0.)) {
        q.map(|x| -x)
    } else {
        q
    }
}

fn dot<const N: usize>(a: [f64; N], b: [f64; N]) -> f64 {
    a.into_iter().zip(b).map(|(x, y)| x * y).sum()
}

fn normalized(q: [f64; 4]) -> [f64; 4] {
    let norm = dot(q, q).sqrt();
    q.map(|x| x / norm)
}

fn slerp(a: [f64; 4], mut b: [f64; 4], t: f64) -> [f64; 4] {
    let mut cosine = dot(a, b);
    if cosine < 0. {
        cosine = -cosine;
        b = b.map(|x| -x);
    }
    if t == 0. {
        return a;
    }
    if t == 1. {
        return b;
    }
    let perpendicular: [f64; 4] = std::array::from_fn(|i| b[i] - cosine * a[i]);
    let sine = dot(perpendicular, perpendicular).sqrt();
    if sine <= 1e-14 {
        // Coincident to working precision; interpolation still retains
        // any representable delta rather than discarding small motion.
        return normalized(std::array::from_fn(|i| a[i] + t * (b[i] - a[i])));
    }
    let (sin_t, cos_t) = (t * sine.atan2(cosine)).sin_cos();
    normalized(std::array::from_fn(|i| {
        cos_t * a[i] + sin_t / sine * perpendicular[i]
    }))
}

pub(crate) fn deserialize_rig_rotations<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<SceneMeshId, Arc<RigRotationTracks>>, D::Error> {
    struct Assets;
    impl<'de> Visitor<'de> for Assets {
        type Value = BTreeMap<SceneMeshId, Arc<RigRotationTracks>>;
        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                out,
                "at most {MAX_SCENE_RIGS} rigs with authored joint rotations"
            )
        }
        fn visit_map<A: MapAccess<'de>>(self, mut source: A) -> Result<Self::Value, A::Error> {
            if source
                .size_hint()
                .is_some_and(|count| count > MAX_SCENE_RIGS)
            {
                return Err(A::Error::custom("Too many rigs with joint rotations"));
            }
            let mut result = BTreeMap::new();
            while let Some(id) = source.next_key::<SceneMeshId>()? {
                if id.0 == 0 || result.contains_key(&id) || result.len() >= MAX_SCENE_RIGS {
                    return Err(A::Error::custom(
                        "Zero, duplicate or excessive rig rotation asset ID",
                    ));
                }
                let tracks: RigRotationTracks = source.next_value()?;
                if tracks.is_empty() {
                    return Err(A::Error::custom("Empty rig rotation asset must be omitted"));
                }
                result.insert(id, Arc::new(tracks));
            }
            Ok(result)
        }
    }
    d.deserialize_map(Assets)
}

fn read_tracks<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<RigRotationTrack>, D::Error> {
    let tracks = read_bounded::<D, RigRotationTrack, MAX_RIG_ROTATION_TRACKS>(d)?;
    for (i, track) in tracks.iter().enumerate() {
        if tracks[..i].iter().any(|other| other.node == track.node) {
            return Err(D::Error::custom("Duplicate rig rotation track"));
        }
    }
    Ok(tracks)
}

fn read_keys<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<RigRotationKey>, D::Error> {
    let keys = read_bounded::<D, RigRotationKey, MAX_RIG_ROTATION_KEYS>(d)?;
    if keys.is_empty() {
        return Err(D::Error::custom("Empty rig rotation track must be omitted"));
    }
    for key in &keys {
        key.validate().map_err(D::Error::custom)?;
    }
    if keys
        .windows(2)
        .any(|pair| pair[0].time_us >= pair[1].time_us)
    {
        return Err(D::Error::custom(
            "Duplicate or unordered joint rotation key",
        ));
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
            write!(out, "at most {LIMIT} rig rotation entries")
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
