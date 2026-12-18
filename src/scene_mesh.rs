//! Bounded immutable triangle payloads for a Scene3D document.
//! Project/history copies share geometry through Arc; imported paths, glTF
//! loading state, and external resources are never part of these types.

use anyhow::{ensure, Context, Result};
use serde::de::{self, DeserializeSeed, Error as _, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::{fmt, marker::PhantomData, sync::Arc};

pub const MAX_MESH_VERTICES: usize = 4_096;
pub const MAX_MESH_TRIANGLES: usize = 2_048;
pub const MAX_MESH_POSITION_ABS: f32 = 100.0;
pub const MAX_SCENE_MESHES: usize = 8;
pub const MAX_SCENE_MESH_VERTICES: usize = 8_192;
pub const MAX_SCENE_MESH_TRIANGLES: usize = 4_096;
pub const MAX_PROJECT_MESH_VERTICES: usize = 16_384;
pub const MAX_PROJECT_MESH_TRIANGLES: usize = 8_192;
pub const MAX_PROJECT_MESH_ASSETS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SceneMeshId(pub u64);

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SceneMesh {
    pub positions: Vec<[f32; 3]>,
    pub triangles: Vec<MeshTriangle>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeshTriangle {
    /// Right-handed vertex winding, zero-based indices into positions.
    pub indices: [u32; 3],
    /// Face color in the renderer's authored RGB byte space, before tint.
    pub color: [u8; 3],
    pub double_sided: bool,
}

impl SceneMesh {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (3..=MAX_MESH_VERTICES).contains(&self.positions.len()),
            "Scene mesh needs 3–{MAX_MESH_VERTICES} vertices"
        );
        ensure!(
            (1..=MAX_MESH_TRIANGLES).contains(&self.triangles.len()),
            "Scene mesh needs 1–{MAX_MESH_TRIANGLES} triangles"
        );
        ensure!(
            self.positions.iter().flatten().all(|coordinate| {
                (-MAX_MESH_POSITION_ABS..=MAX_MESH_POSITION_ABS).contains(coordinate)
            }),
            "Scene mesh positions must be finite and within ±{MAX_MESH_POSITION_ABS}"
        );
        for (index, triangle) in self.triangles.iter().enumerate() {
            let [a, b, c] = triangle.indices;
            ensure!(
                a != b && b != c && a != c,
                "Scene mesh triangle {index} repeats a vertex index"
            );
            let vertex = |i: u32| -> Result<[f64; 3]> {
                usize::try_from(i)
                    .ok()
                    .and_then(|i| self.positions.get(i))
                    .map(|p| p.map(f64::from))
                    .with_context(|| {
                        format!("Scene mesh triangle {index} has vertex index {i} out of bounds")
                    })
            };
            let (a, b, c) = (vertex(a)?, vertex(b)?, vertex(c)?);
            let u: [f64; 3] = std::array::from_fn(|i| b[i] - a[i]);
            let v: [f64; 3] = std::array::from_fn(|i| c[i] - a[i]);
            let cross = [
                u[1] * v[2] - u[2] * v[1],
                u[2] * v[0] - u[0] * v[2],
                u[0] * v[1] - u[1] * v[0],
            ];
            ensure!(
                cross.iter().any(|&axis| axis != 0.0),
                "Scene mesh triangle {index} has zero area"
            );
        }
        Ok(())
    }
}

pub(crate) fn check_scene_mesh_budget(
    assets: &BTreeMap<SceneMeshId, Arc<SceneMesh>>,
    extra: Option<&SceneMesh>,
) -> Result<()> {
    ensure!(
        assets.len() <= MAX_SCENE_MESHES - usize::from(extra.is_some()),
        "At most {MAX_SCENE_MESHES} mesh assets are supported per scene"
    );
    let mut budget = MeshBudget::default();
    for mesh in assets.values().map(Arc::as_ref).chain(extra) {
        budget.add(mesh)?;
    }
    Ok(())
}

#[derive(Default)]
struct MeshBudget {
    vertices: usize,
    triangles: usize,
}

impl MeshBudget {
    fn add(&mut self, mesh: &SceneMesh) -> Result<()> {
        self.vertices = self
            .vertices
            .checked_add(mesh.positions.len())
            .context("Scene vertex count overflow")?;
        self.triangles = self
            .triangles
            .checked_add(mesh.triangles.len())
            .context("Scene triangle count overflow")?;
        ensure!(
            self.vertices <= MAX_SCENE_MESH_VERTICES && self.triangles <= MAX_SCENE_MESH_TRIANGLES,
            "At most {MAX_SCENE_MESH_VERTICES} mesh vertices and {MAX_SCENE_MESH_TRIANGLES} triangles are supported per scene"
        );
        Ok(())
    }

    fn remaining(&self) -> MeshSeed {
        MeshSeed {
            vertices: (MAX_SCENE_MESH_VERTICES - self.vertices).min(MAX_MESH_VERTICES),
            triangles: (MAX_SCENE_MESH_TRIANGLES - self.triangles).min(MAX_MESH_TRIANGLES),
        }
    }
}

pub(crate) fn deserialize_mesh_assets<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<SceneMeshId, Arc<SceneMesh>>, D::Error> {
    struct Assets;
    impl<'de> Visitor<'de> for Assets {
        type Value = BTreeMap<SceneMeshId, Arc<SceneMesh>>;

        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                out,
                "a map of at most {MAX_SCENE_MESHES} distinct scene meshes"
            )
        }

        fn visit_map<A: MapAccess<'de>>(self, mut source: A) -> Result<Self::Value, A::Error> {
            if source
                .size_hint()
                .is_some_and(|size| size > MAX_SCENE_MESHES)
            {
                return Err(de::Error::custom("Too many mesh assets in this 3D scene"));
            }
            let mut assets = BTreeMap::new();
            let mut budget = MeshBudget::default();
            while let Some(id) = source.next_key::<SceneMeshId>()? {
                if id.0 == 0 || assets.contains_key(&id) {
                    return Err(de::Error::custom(format!(
                        "Zero or repeated scene mesh ID {}",
                        id.0
                    )));
                }
                if assets.len() == MAX_SCENE_MESHES {
                    return Err(de::Error::custom("Too many mesh assets in this 3D scene"));
                }
                let remaining = budget.remaining();
                if remaining.vertices < 3 || remaining.triangles == 0 {
                    return Err(de::Error::custom("No more scene-wide mesh geometry budget"));
                }

                // Pass the remaining scene budget *into* the mesh's list
                // visitors, so an over-budget mesh is not first allocated.
                let value = source.next_value_seed(remaining)?;
                budget.add(&value).map_err(A::Error::custom)?;
                assets.insert(id, Arc::new(value));
            }
            Ok(assets)
        }
    }

    d.deserialize_map(Assets)
}

struct MeshSeed {
    vertices: usize,
    triangles: usize,
}

impl<'de> Deserialize<'de> for SceneMesh {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        MeshSeed {
            vertices: MAX_MESH_VERTICES,
            triangles: MAX_MESH_TRIANGLES,
        }
        .deserialize(d)
    }
}

impl<'de> DeserializeSeed<'de> for MeshSeed {
    type Value = SceneMesh;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Positions,
            Triangles,
        }

        struct MeshFields(MeshSeed);

        impl<'de> Visitor<'de> for MeshFields {
            type Value = SceneMesh;

            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("indexed triangle mesh geometry")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut source: A) -> Result<SceneMesh, A::Error> {
                let mut positions = None;
                let mut triangles = None;
                while let Some(key) = source.next_key::<Field>()? {
                    match key {
                        Field::Positions => {
                            if positions.is_some() {
                                return Err(de::Error::duplicate_field("positions"));
                            }
                            positions = Some(source.next_value_seed(BoundedList::new(
                                self.0.vertices,
                                "mesh vertices",
                            ))?);
                        }
                        Field::Triangles => {
                            if triangles.is_some() {
                                return Err(de::Error::duplicate_field("triangles"));
                            }
                            triangles = Some(source.next_value_seed(BoundedList::new(
                                self.0.triangles,
                                "mesh triangles",
                            ))?);
                        }
                    }
                }
                let mesh = SceneMesh {
                    positions: positions.ok_or_else(|| de::Error::missing_field("positions"))?,
                    triangles: triangles.ok_or_else(|| de::Error::missing_field("triangles"))?,
                };
                mesh.validate().map_err(A::Error::custom)?;
                Ok(mesh)
            }
        }

        // Project storage uses a strictly named map; mesh payloads do not use
        // positional structs or additional fields.
        d.deserialize_struct("SceneMesh", &["positions", "triangles"], MeshFields(self))
    }
}

struct BoundedList<T> {
    limit: usize,
    name: &'static str,
    marker: PhantomData<T>,
}

impl<T> BoundedList<T> {
    fn new(limit: usize, name: &'static str) -> Self {
        Self {
            limit,
            name,
            marker: PhantomData,
        }
    }
}

impl<'de, T: Deserialize<'de>> DeserializeSeed<'de> for BoundedList<T> {
    type Value = Vec<T>;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de, T: Deserialize<'de>> Visitor<'de> for BoundedList<T> {
    type Value = Vec<T>;

    fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "at most {} {}", self.limit, self.name)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut source: A) -> Result<Self::Value, A::Error> {
        let size = source.size_hint().unwrap_or(0);
        if size > self.limit {
            return Err(de::Error::invalid_length(size, &self));
        }
        let mut values = Vec::with_capacity(size);
        while values.len() < self.limit {
            let Some(value) = source.next_element()? else {
                return Ok(values);
            };
            if values.len() == values.capacity() {
                let reserve = values.len().max(4).min(self.limit - values.len());
                values.reserve_exact(reserve);
            }
            values.push(value);
        }
        if source.next_element::<IgnoredAny>()?.is_some() {
            return Err(de::Error::invalid_length(self.limit + 1, &self));
        }
        Ok(values)
    }
}
