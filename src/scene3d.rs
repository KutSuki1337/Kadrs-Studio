//! Editable, path-free static 3D assets and their half-open S1 placements.
//!
//! The coordinate system is right-handed and Y-up. Local object rotations
//! apply X, then Y, then Z, in degrees. Cube sides and the finite XZ plane
//! are one unit wide; the sphere diameter is one unit. Geometry and lighting
//! are bounded before preview/export; no scene data is an executable script.

use crate::scene3d_motion::SceneAnimation;
use crate::scene_material::{
    check_scene_material_budget, deserialize_materials, serialize_materials, ProjectMaterialBudget,
    SceneMaterial, MAX_MATERIAL_GAIN_PERCENT,
};
use crate::scene_mesh::{
    check_scene_mesh_budget, deserialize_mesh_assets, SceneMesh, SceneMeshId,
    MAX_PROJECT_MESH_ASSETS, MAX_PROJECT_MESH_TRIANGLES, MAX_PROJECT_MESH_VERTICES,
};
use crate::scene_rig::{deserialize_rigs, SceneRig, MAX_PROJECT_RIGS, MAX_SCENE_RIGS};
use crate::scene_rig_offsets::{
    deserialize_rig_offsets, RigOffsetKey, RigOffsetTrack, RigOffsetTracks, MAX_RIG_OFFSET_KEYS,
    MAX_RIG_OFFSET_TRACKS,
};
use crate::scene_rig_rotations::{
    deserialize_rig_rotations, RigRotationKey, RigRotationTrack, RigRotationTracks,
    MAX_RIG_ROTATION_KEYS, MAX_RIG_ROTATION_TRACKS,
};
use anyhow::{ensure, Context, Result};
use serde::de::{Error as _, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::{fmt, marker::PhantomData, sync::Arc};

pub const MAX_SCENES_3D: usize = 16;
pub const MAX_SCENE_OBJECTS: usize = 16;
pub const MAX_SCENE_CLIPS: usize = 32;
pub const MAX_SCENE_NAME_CHARS: usize = 64;
pub const MAX_SCENE_DURATION_MS: u64 = 60_000;
pub const MAX_SCENE_TIMELINE_MS: u64 = 24 * 60 * 60 * 1_000;
pub const DEFAULT_SCENE_DURATION_MS: u64 = 4_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SceneId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScenePrimitive {
    Cube,
    Sphere,
    Plane,
    Mesh(SceneMeshId),
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneTransform {
    pub translation: [f32; 3],
    pub rotation_deg: [f32; 3],
    pub scale: [f32; 3],
}

impl Default for SceneTransform {
    fn default() -> Self {
        Self {
            translation: [0.0; 3],
            rotation_deg: [0.0; 3],
            scale: [1.0; 3],
        }
    }
}

impl SceneTransform {
    pub fn validate(&self) -> Result<()> {
        vector_in(self.translation, -100.0, 100.0, "translation")?;
        vector_in(self.rotation_deg, -360.0, 360.0, "rotation")?;
        vector_in(self.scale, 0.01, 50.0, "scale")?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneCamera {
    pub position: [f32; 3],
    pub target: [f32; 3],
    pub fov_y_degrees: f32,
}

impl Default for SceneCamera {
    fn default() -> Self {
        Self {
            position: [4.0, 3.0, 7.0],
            target: [0.0, 0.5, 0.0],
            fov_y_degrees: 40.0,
        }
    }
}

impl SceneCamera {
    pub fn validate(&self) -> Result<()> {
        vector_in(self.position, -100.0, 100.0, "camera position")?;
        vector_in(self.target, -100.0, 100.0, "camera target")?;
        ensure!(
            (15.0..=110.0).contains(&self.fov_y_degrees),
            "Scene vertical field of view must be between 15 and 110 degrees"
        );
        let distance_squared: f64 = self
            .position
            .iter()
            .zip(self.target)
            .map(|(&from, to)| (f64::from(from) - f64::from(to)).powi(2))
            .sum();
        ensure!(
            distance_squared >= f64::from(0.05_f32).powi(2),
            "Scene camera position must be at least 0.05 units from the target"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneLight {
    /// Direction from a surface toward the directional light.
    pub direction: [f32; 3],
    pub intensity: f32,
    pub ambient: f32,
}

impl Default for SceneLight {
    fn default() -> Self {
        Self {
            direction: [-0.5, 1.0, 0.55],
            intensity: 1.1,
            ambient: 0.24,
        }
    }
}

impl SceneLight {
    pub fn validate(&self) -> Result<()> {
        vector_in(self.direction, -100.0, 100.0, "light direction")?;
        let length_squared: f64 = self.direction.iter().map(|&v| f64::from(v).powi(2)).sum();
        ensure!(
            length_squared >= f64::from(0.001_f32).powi(2),
            "Scene light needs a nonzero direction (length of at least 0.001)"
        );
        ensure!(
            (0.0..=4.0).contains(&self.intensity) && (0.0..=1.0).contains(&self.ambient),
            "Scene light intensity must be 0–4 and ambient must be 0–1"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneObject {
    pub id: u64,
    pub name: String,
    pub primitive: ScenePrimitive,
    pub transform: SceneTransform,
    pub color: [u8; 3],
}

impl SceneObject {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.id != 0, "Scene object ID cannot be zero");
        if let ScenePrimitive::Mesh(id) = self.primitive {
            ensure!(id.0 != 0, "Scene mesh ID cannot be zero");
        }
        validate_name(&self.name)?;
        self.transform.validate()?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneDocument {
    pub id: SceneId,
    pub name: String,
    /// Increments once per successful changed asset edit, not per placement.
    pub revision: u64,
    pub duration_ms: u64,
    pub camera: SceneCamera,
    pub light: SceneLight,
    pub background: [u8; 3],
    #[serde(deserialize_with = "deserialize_scene_objects")]
    pub objects: Vec<SceneObject>,
    /// Scene-local immutable geometry. Unreferenced assets are retained and
    /// count against the same budgets; source import paths are not stored.
    #[serde(
        default,
        deserialize_with = "deserialize_mesh_assets",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub mesh_assets: BTreeMap<SceneMeshId, Arc<SceneMesh>>,
    /// Optional scene-local rigs for particular mesh resources, including
    /// valid unplaced or uninstanced assets retained for the project.
    #[serde(
        default,
        deserialize_with = "deserialize_rigs",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub mesh_rigs: BTreeMap<SceneMeshId, Arc<SceneRig>>,
    /// Optional manual offsets, separate from the immutable imported rig.
    #[serde(
        default,
        deserialize_with = "deserialize_rig_offsets",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub mesh_rig_offsets: BTreeMap<SceneMeshId, Arc<RigOffsetTracks>>,
    /// Optional manual TRS rotations, independent from XYZ and imported keys.
    #[serde(
        default,
        deserialize_with = "deserialize_rig_rotations",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub mesh_rig_rotations: BTreeMap<SceneMeshId, Arc<RigRotationTracks>>,
    /// Optional embedded RGB/UV, never a texture path; gains and history share pixels.
    #[serde(
        default,
        deserialize_with = "deserialize_materials",
        serialize_with = "serialize_materials",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub mesh_materials: BTreeMap<SceneMeshId, Arc<SceneMaterial>>,
    /// Source-local linear camera and object animation, shared by live S1 clips.
    /// Omit a static scene's empty animation for byte-compatible v16 projects.
    #[serde(default, skip_serializing_if = "SceneAnimation::is_empty")]
    pub animation: SceneAnimation,
    /// A camera ray that misses all geometry reveals the underlying edit.
    /// Keep the authored RGB background intact for the opaque mode.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub transparent_background: bool,
}

impl Default for SceneDocument {
    fn default() -> Self {
        Self::new(SceneId(1), "Новая 3D-сцена".into())
    }
}

impl SceneDocument {
    /// Media-free starter scene. Gives the user a floor, two objects and
    /// working authored framing; objects are editable and removable.
    pub fn new(id: SceneId, name: String) -> Self {
        let objects = vec![
            SceneObject {
                id: 1,
                name: "Площадка".into(),
                primitive: ScenePrimitive::Plane,
                transform: SceneTransform {
                    translation: [0.0, -0.015, 0.0],
                    scale: [8.0, 1.0, 7.0],
                    ..SceneTransform::default()
                },
                color: [104, 119, 142],
            },
            SceneObject {
                id: 2,
                name: "Куб".into(),
                primitive: ScenePrimitive::Cube,
                transform: SceneTransform {
                    translation: [-0.85, 0.65, 0.0],
                    rotation_deg: [0.0, 26.0, 0.0],
                    scale: [1.3; 3],
                },
                color: [232, 103, 55],
            },
            SceneObject {
                id: 3,
                name: "Сфера".into(),
                primitive: ScenePrimitive::Sphere,
                transform: SceneTransform {
                    translation: [0.85, 0.60, -0.05],
                    scale: [1.2; 3],
                    ..SceneTransform::default()
                },
                color: [50, 154, 224],
            },
        ];
        Self {
            id,
            name: name.trim().to_owned(),
            revision: 1,
            duration_ms: DEFAULT_SCENE_DURATION_MS,
            camera: SceneCamera::default(),
            light: SceneLight::default(),
            background: [27, 38, 53],
            objects,
            mesh_assets: BTreeMap::new(),
            mesh_rigs: BTreeMap::new(),
            mesh_rig_offsets: BTreeMap::new(),
            mesh_rig_rotations: BTreeMap::new(),
            mesh_materials: BTreeMap::new(),
            animation: SceneAnimation::default(),
            transparent_background: false,
        }
    }

    /// Eligibility for the currently authored state, regardless of the flag.
    /// This keeps the static and primitive-only keyed tiers separate from
    /// the opt-in shape for one existing imported, animated GLB rig.
    pub fn supports_transparent_background(&self) -> bool {
        if !self.mesh_rigs.is_empty() {
            self.supports_imported_rig_transparent_background()
        } else if self.animation.is_empty() {
            self.has_no_rig_resources()
        } else {
            self.supports_animated_transparent_background()
        }
    }

    /// Whether camera/object keys can coexist with a transparent background.
    /// This also works before the first key is written. Dormant imported
    /// resources count, not just meshes instantiated by the current pose.
    pub fn supports_animated_transparent_background(&self) -> bool {
        self.mesh_assets.is_empty()
            && self.mesh_materials.is_empty()
            && self.has_no_rig_resources()
            && self.objects.iter().all(|object| {
                matches!(
                    object.primitive,
                    ScenePrimitive::Cube | ScenePrimitive::Sphere | ScenePrimitive::Plane
                )
            })
    }

    /// Authored storage tier, not a check for visible motion or placement.
    pub fn has_animated_transparent_background(&self) -> bool {
        self.transparent_background && !self.animation.is_empty()
    }

    /// Eligibility for imported skeletal animation with transparent
    /// background. This shape check does not replace full mesh/rig validation.
    /// The stored resource counts even with zero motion amount or no instance.
    pub fn supports_imported_rig_transparent_background(&self) -> bool {
        let Some((&mesh, rig)) = self.mesh_rigs.first_key_value() else {
            return false;
        };
        if self.mesh_rigs.len() != 1
            || self.mesh_assets.len() != 1
            || !self.mesh_assets.contains_key(&mesh)
            || self.mesh_materials.keys().any(|&id| id != mesh)
            || !self.mesh_rig_offsets.is_empty()
            || !self.mesh_rig_rotations.is_empty()
            || !self.animation.is_empty()
            // Validated channel timestamps are ascending. Checking one
            // endpoint per channel avoids rescanning all keys while posing.
            || !rig
                .animation
                .iter()
                .any(|channel| channel.keys.last().is_some_and(|key| key.time_us > 0))
        {
            return false;
        }
        let mut instances = self
            .objects
            .iter()
            .filter_map(|object| match object.primitive {
                ScenePrimitive::Mesh(id) => Some(id),
                ScenePrimitive::Cube | ScenePrimitive::Sphere | ScenePrimitive::Plane => None,
            });
        instances
            .next()
            .is_none_or(|id| id == mesh && instances.next().is_none())
    }

    /// Authored v61 contents; deciding whether to render a timed pose
    /// also requires the independent existing has_temporal_content predicate.
    pub fn has_rigged_transparent_background(&self) -> bool {
        self.transparent_background && !self.mesh_rigs.is_empty()
    }

    fn has_no_rig_resources(&self) -> bool {
        self.mesh_rigs.is_empty()
            && self.mesh_rig_offsets.is_empty()
            && self.mesh_rig_rotations.is_empty()
    }

    fn check_mesh_insert_scope(&self) -> Result<()> {
        ensure!(
            !self.has_animated_transparent_background(),
            "Для импорта сетки отключите прозрачный фон или удалите ключи 3D-сцены"
        );
        ensure!(
            !self.has_rigged_transparent_background(),
            "Для импорта сетки в сцену со скелетом отключите прозрачный фон"
        );
        Ok(())
    }

    fn check_manual_rig_layer_insert_scope(&self) -> Result<()> {
        ensure!(
            !self.has_rigged_transparent_background(),
            "Для добавления ручных ключей скелета отключите прозрачный фон"
        );
        Ok(())
    }

    /// Insert one path-free mesh and a white-tinted editable instance.
    /// The caller commits this candidate through Timeline::update_scene_3d,
    /// which owns the single revision increment. Errors leave self intact.
    pub fn insert_mesh(&mut self, mesh: SceneMesh, name: &str) -> Result<(SceneMeshId, u64)> {
        self.check_mesh_insert_scope()?;
        let name = name.trim();
        validate_name(name)?;
        self.validate()?;
        ensure!(
            self.objects.len() < MAX_SCENE_OBJECTS,
            "At most {MAX_SCENE_OBJECTS} objects are supported per scene"
        );
        mesh.validate()?;
        check_scene_mesh_budget(&self.mesh_assets, Some(&mesh))?;
        let mesh_id = SceneMeshId(
            self.mesh_assets
                .keys()
                .next_back()
                .map(|id| id.0)
                .unwrap_or(0)
                .checked_add(1)
                .context("No more scene mesh IDs are available")?,
        );
        let object_id = self.fresh_object_id()?;
        let object = SceneObject {
            id: object_id,
            name: name.to_owned(),
            primitive: ScenePrimitive::Mesh(mesh_id),
            transform: SceneTransform::default(),
            color: [255; 3],
        };
        self.mesh_assets.insert(mesh_id, Arc::new(mesh));
        self.objects.push(object);
        Ok((mesh_id, object_id))
    }

    /// Insert one verified skinned mesh and an editable white-tinted object.
    /// No scene duration, existing S1 placement or revision is changed.
    /// Extend the scene draft separately when its authored keys need more
    /// time. All recoverable checks finish before changing the document.
    pub fn insert_skin(
        &mut self,
        mesh: SceneMesh,
        rig: SceneRig,
        name: &str,
    ) -> Result<(SceneMeshId, u64)> {
        ensure!(
            !self.transparent_background,
            "Отключите прозрачный фон перед добавлением скелета в 3D-сцену"
        );
        ensure!(
            self.mesh_rigs.len() < MAX_SCENE_RIGS,
            "At most {MAX_SCENE_RIGS} rigs are supported per scene"
        );
        rig.validate(&mesh)?;
        self.check_rig_duration(&rig)?;
        let rig = Arc::new(rig);
        let (asset, object) = self.insert_mesh(mesh, name)?;
        self.mesh_rigs.insert(asset, rig);
        Ok((asset, object))
    }

    /// Insert one editable mesh or skin and its optional embedded base color.
    /// Preflight the texture, then keep the legacy insertion checks on a
    /// candidate; errors cannot consume object IDs or alter the draft.
    pub fn insert_mesh_with_material(
        &mut self,
        mesh: SceneMesh,
        rig: Option<SceneRig>,
        material: Option<SceneMaterial>,
        name: &str,
    ) -> Result<(SceneMeshId, u64)> {
        let Some(material) = material else {
            return match rig {
                Some(rig) => self.insert_skin(mesh, rig, name),
                None => self.insert_mesh(mesh, name),
            };
        };
        self.check_mesh_insert_scope()?;
        material.validate_for(&mesh)?;
        check_scene_material_budget(&self.mesh_materials, Some(&material))?;
        let mut candidate = self.clone();
        let ids = match rig {
            Some(rig) => candidate.insert_skin(mesh, rig, name)?,
            None => candidate.insert_mesh(mesh, name)?,
        };
        candidate.mesh_materials.insert(ids.0, Arc::new(material));
        candidate.validate()?;
        *self = candidate;
        Ok(ids)
    }

    /// Editable gain is separate from texture pixels and corner UVs. A
    /// draft/history clone stays untouched, and a repeated value is a no-op.
    pub fn set_mesh_material_gain(&mut self, mesh: SceneMeshId, gain_percent: u16) -> Result<bool> {
        ensure!(
            gain_percent <= MAX_MATERIAL_GAIN_PERCENT,
            "Material gain must be 0–{MAX_MATERIAL_GAIN_PERCENT}%"
        );
        self.validate()?;
        let material = self
            .mesh_materials
            .get_mut(&mesh)
            .with_context(|| format!("Scene mesh {} has no embedded material", mesh.0))?;
        if material.gain_percent == gain_percent {
            return Ok(false);
        }
        Arc::make_mut(material).gain_percent = gain_percent;
        Ok(true)
    }

    /// Edit the authored animation amount without changing either mesh
    /// geometry or earlier history snapshots. Timeline owns the revision.
    pub fn set_rig_motion_amount(&mut self, id: SceneMeshId, amount: f32) -> Result<()> {
        ensure!(
            (0.0..=1.0).contains(&amount),
            "Rig motion amount must be finite and between 0 and 1"
        );
        self.validate()?;
        let rig = self
            .mesh_rigs
            .get_mut(&id)
            .with_context(|| format!("Missing scene rig {}", id.0))?;
        if rig.motion_amount != amount {
            Arc::make_mut(rig).motion_amount = amount;
        }
        Ok(())
    }

    /// Insert or replace one exact microsecond key in a scene draft.
    /// No source rig, unrelated key or history snapshot is mutated.
    pub fn set_rig_joint_offset_key(
        &mut self,
        mesh: SceneMeshId,
        node: u16,
        key: RigOffsetKey,
    ) -> Result<()> {
        self.check_manual_rig_layer_insert_scope()?;
        self.validate()?;
        let rig = self
            .mesh_rigs
            .get(&mesh)
            .with_context(|| format!("Missing scene rig {}", mesh.0))?;
        let mut edited = self
            .mesh_rig_offsets
            .get(&mesh)
            .map(|tracks| tracks.as_ref().clone())
            .unwrap_or_default();
        if let Some(track) = edited.tracks.iter_mut().find(|track| track.node == node) {
            match track
                .keys
                .binary_search_by_key(&key.time_us, |old| old.time_us)
            {
                Ok(i) if track.keys[i] == key => return Ok(()),
                Ok(i) => track.keys[i] = key,
                Err(i) => {
                    ensure!(
                        track.keys.len() < MAX_RIG_OFFSET_KEYS,
                        "Too many joint offset keys"
                    );
                    track.keys.insert(i, key);
                }
            }
        } else {
            ensure!(
                edited.tracks.len() < MAX_RIG_OFFSET_TRACKS,
                "Too many offset joints on this rig"
            );
            edited.tracks.push(RigOffsetTrack {
                node,
                keys: vec![key],
            });
            edited.tracks.sort_by_key(|track| track.node);
        }
        edited.validate(rig, self.duration_ms)?;
        self.mesh_rig_offsets.insert(mesh, Arc::new(edited));
        Ok(())
    }

    /// Remove one exact key. Canonicalize absence all the way to the map
    /// so the last deletion restores the ordinary v21 asset shape.
    pub fn remove_rig_joint_offset_key(
        &mut self,
        mesh: SceneMeshId,
        node: u16,
        time_us: u32,
    ) -> Result<bool> {
        let Some(old) = self.mesh_rig_offsets.get(&mesh) else {
            return Ok(false);
        };
        self.validate()?;
        let Some(track_index) = old.tracks.iter().position(|track| track.node == node) else {
            return Ok(false);
        };
        let Ok(key_index) = old.tracks[track_index]
            .keys
            .binary_search_by_key(&time_us, |key| key.time_us)
        else {
            return Ok(false);
        };
        let mut edited = old.as_ref().clone();
        edited.tracks[track_index].keys.remove(key_index);
        if edited.tracks[track_index].keys.is_empty() {
            edited.tracks.remove(track_index);
        }
        if edited.is_empty() {
            self.mesh_rig_offsets.remove(&mesh);
        } else {
            self.mesh_rig_offsets.insert(mesh, Arc::new(edited));
        }
        Ok(true)
    }

    /// Insert or replace one exact microsecond key in a scene draft.
    /// No source rig, unrelated key or history snapshot is mutated.
    pub fn set_rig_joint_rotation_key(
        &mut self,
        mesh: SceneMeshId,
        node: u16,
        key: RigRotationKey,
    ) -> Result<()> {
        self.check_manual_rig_layer_insert_scope()?;
        self.validate()?;
        let rig = self
            .mesh_rigs
            .get(&mesh)
            .with_context(|| format!("Missing scene rig {}", mesh.0))?;
        let mut edited = self
            .mesh_rig_rotations
            .get(&mesh)
            .map(|tracks| tracks.as_ref().clone())
            .unwrap_or_default();
        if let Some(track) = edited.tracks.iter_mut().find(|track| track.node == node) {
            match track
                .keys
                .binary_search_by_key(&key.time_us, |old| old.time_us)
            {
                Ok(i) if track.keys[i] == key => return Ok(()),
                Ok(i) => track.keys[i] = key,
                Err(i) => {
                    ensure!(
                        track.keys.len() < MAX_RIG_ROTATION_KEYS,
                        "Too many joint rotation keys"
                    );
                    track.keys.insert(i, key);
                }
            }
        } else {
            ensure!(
                edited.tracks.len() < MAX_RIG_ROTATION_TRACKS,
                "Too many rotation joints on this rig"
            );
            edited.tracks.push(RigRotationTrack {
                node,
                keys: vec![key],
            });
            edited.tracks.sort_by_key(|track| track.node);
        }
        edited.validate(rig, self.duration_ms)?;
        self.mesh_rig_rotations.insert(mesh, Arc::new(edited));
        Ok(())
    }

    /// Remove one exact key. Canonicalize absence all the way to the map
    /// so the last deletion restores the previous v22/v21 shape.
    pub fn remove_rig_joint_rotation_key(
        &mut self,
        mesh: SceneMeshId,
        node: u16,
        time_us: u32,
    ) -> Result<bool> {
        let Some(old) = self.mesh_rig_rotations.get(&mesh) else {
            return Ok(false);
        };
        self.validate()?;
        let Some(track_index) = old.tracks.iter().position(|track| track.node == node) else {
            return Ok(false);
        };
        let Ok(key_index) = old.tracks[track_index]
            .keys
            .binary_search_by_key(&time_us, |key| key.time_us)
        else {
            return Ok(false);
        };
        let mut edited = old.as_ref().clone();
        edited.tracks[track_index].keys.remove(key_index);
        if edited.tracks[track_index].keys.is_empty() {
            edited.tracks.remove(track_index);
        }
        if edited.is_empty() {
            self.mesh_rig_rotations.remove(&mesh);
        } else {
            self.mesh_rig_rotations.insert(mesh, Arc::new(edited));
        }
        Ok(true)
    }

    fn check_rig_duration(&self, rig: &SceneRig) -> Result<()> {
        let needed = u64::from(rig.duration_us()).div_ceil(1_000);
        ensure!(
            self.duration_ms >= needed,
            "Rig keys need a scene duration of at least {needed} ms; extend the scene draft explicitly"
        );
        Ok(())
    }

    pub fn fresh_object_id(&self) -> Result<u64> {
        self.objects
            .iter()
            .map(|object| object.id)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .context("No more scene object IDs are available")
    }

    fn validate_materials(&self) -> Result<()> {
        check_scene_material_budget(&self.mesh_materials, None)?;
        for (&id, material) in &self.mesh_materials {
            let mesh = self
                .mesh_assets
                .get(&id)
                .with_context(|| format!("Scene material {} refers to a missing mesh", id.0))?;
            ensure!(id.0 != 0, "Scene material ID cannot be zero");
            material
                .validate_for(mesh)
                .with_context(|| format!("Invalid scene material for mesh {}", id.0))?;
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(self.id.0 != 0, "Scene asset ID cannot be zero");
        ensure!(self.revision != 0, "Scene revision cannot be zero");
        ensure!(
            !self.transparent_background || self.supports_transparent_background(),
            "Прозрачный фон недоступен для этой комбинации 3D-ресурсов и ключей"
        );
        validate_name(&self.name)?;
        ensure!(
            (1..=MAX_SCENE_DURATION_MS).contains(&self.duration_ms),
            "Scene duration must be from 1 to {MAX_SCENE_DURATION_MS} ms"
        );
        self.camera.validate()?;
        self.light.validate()?;
        ensure!(
            self.objects.len() <= MAX_SCENE_OBJECTS,
            "At most {MAX_SCENE_OBJECTS} objects are supported per scene"
        );
        check_scene_mesh_budget(&self.mesh_assets, None)?;
        for (&id, mesh) in &self.mesh_assets {
            ensure!(id.0 != 0, "Scene mesh ID cannot be zero");
            mesh.validate()
                .with_context(|| format!("Invalid scene mesh {}", id.0))?;
        }
        self.validate_materials()?;
        ensure!(
            self.mesh_rigs.len() <= MAX_SCENE_RIGS,
            "At most {MAX_SCENE_RIGS} rigs are supported per scene"
        );
        for (&id, rig) in &self.mesh_rigs {
            let mesh = self
                .mesh_assets
                .get(&id)
                .with_context(|| format!("Scene rig {} refers to a missing mesh", id.0))?;
            rig.validate(mesh)
                .with_context(|| format!("Invalid scene rig {}", id.0))?;
            self.check_rig_duration(rig)?;
        }
        ensure!(
            self.mesh_rig_offsets.len() <= MAX_SCENE_RIGS,
            "At most {MAX_SCENE_RIGS} rigs with joint offsets per scene"
        );
        for (&id, tracks) in &self.mesh_rig_offsets {
            let rig = self.mesh_rigs.get(&id).with_context(|| {
                format!("Joint offset asset {} has no matching scene rig", id.0)
            })?;
            ensure!(
                !tracks.is_empty(),
                "Empty joint offset asset must be omitted"
            );
            tracks
                .validate(rig, self.duration_ms)
                .with_context(|| format!("Invalid joint offsets for rig {}", id.0))?;
        }
        ensure!(
            self.mesh_rig_rotations.len() <= MAX_SCENE_RIGS,
            "At most {MAX_SCENE_RIGS} rigs with joint rotations per scene"
        );
        for (&id, tracks) in &self.mesh_rig_rotations {
            let rig = self.mesh_rigs.get(&id).with_context(|| {
                format!("Joint rotation asset {} has no matching scene rig", id.0)
            })?;
            ensure!(
                !tracks.is_empty(),
                "Empty joint rotation asset must be omitted"
            );
            tracks
                .validate(rig, self.duration_ms)
                .with_context(|| format!("Invalid joint rotations for rig {}", id.0))?;
        }
        let mut ids = HashSet::with_capacity(self.objects.len());
        for object in &self.objects {
            ensure!(
                ids.insert(object.id),
                "Duplicate scene object ID {}",
                object.id
            );
            object
                .validate()
                .with_context(|| format!("Invalid scene object {}", object.id))?;
            if let ScenePrimitive::Mesh(id) = object.primitive {
                ensure!(
                    self.mesh_assets.contains_key(&id),
                    "Scene object {} refers to missing mesh {}",
                    object.id,
                    id.0
                );
            }
        }
        self.animation
            .validate(self)
            .context("Invalid 3D scene animation")?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneClip {
    pub id: u64,
    pub scene_id: SceneId,
    pub start_ms: u64,
    pub in_ms: u64,
    pub out_ms: u64,
}

impl SceneClip {
    /// Saturating display-only duration. Validation uses the checked form.
    pub const fn duration_ms(&self) -> u64 {
        self.out_ms.saturating_sub(self.in_ms)
    }

    /// Saturating display-only end. Validation uses the checked form.
    pub const fn end_ms(&self) -> u64 {
        self.start_ms.saturating_add(self.duration_ms())
    }

    pub fn checked_duration_ms(&self) -> Result<u64> {
        ensure!(
            self.in_ms < self.out_ms,
            "Scene source range must be nonempty"
        );
        Ok(self.out_ms - self.in_ms)
    }

    pub fn checked_end_ms(&self) -> Result<u64> {
        self.start_ms
            .checked_add(self.checked_duration_ms()?)
            .context("Scene clip end exceeds u64 milliseconds")
    }

    /// Convert a contained authored time to the scene's source clock.
    /// The last endpoint is excluded, even when another S1 clip touches it.
    pub fn source_ms_at(&self, timeline_ms: u64) -> Option<u64> {
        let relative = timeline_ms.checked_sub(self.start_ms)?;
        (relative < self.duration_ms()).then(|| self.in_ms + relative)
    }
}

fn vector_in(vector: [f32; 3], min: f32, max: f32, what: &str) -> Result<()> {
    ensure!(
        vector.iter().all(|v| (min..=max).contains(v)),
        "Scene {what} components must be finite and between {min} and {max}"
    );
    Ok(())
}

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty() && name == name.trim()
            && name.chars().count() <= MAX_SCENE_NAME_CHARS
            && !name.chars().any(char::is_control),
        "Scene and object names must be trimmed, contain 1–{MAX_SCENE_NAME_CHARS} characters and no control characters"
    );
    Ok(())
}

pub(crate) fn serialize_scenes<S: serde::Serializer>(
    scenes: &BTreeMap<SceneId, SceneDocument>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::Error as _;
    let mut budget = ProjectMaterialBudget::default();
    for scene in scenes.values() {
        scene.validate_materials().map_err(S::Error::custom)?;
        budget
            .account(&scene.mesh_materials)
            .map_err(S::Error::custom)?;
    }
    scenes.serialize(serializer)
}

pub(crate) fn deserialize_scenes<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<SceneId, SceneDocument>, D::Error> {
    struct Scenes;
    impl<'de> Visitor<'de> for Scenes {
        type Value = BTreeMap<SceneId, SceneDocument>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "a map of at most {MAX_SCENES_3D} distinct 3D assets")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
            let mut scenes = BTreeMap::new();
            let (mut mesh_assets, mut vertices, mut triangles) = (0_usize, 0_usize, 0_usize);
            let mut rigs = 0_usize;
            let mut material_budget = ProjectMaterialBudget::default();
            while let Some(id) = access.next_key::<SceneId>()? {
                if scenes.contains_key(&id) {
                    return Err(A::Error::custom(format!(
                        "Repeated 3D scene asset {}",
                        id.0
                    )));
                }
                if scenes.len() == MAX_SCENES_3D {
                    return Err(A::Error::custom(format!(
                        "At most {MAX_SCENES_3D} 3D assets are supported"
                    )));
                }
                let scene: SceneDocument = access.next_value()?;
                scene.validate_materials().map_err(A::Error::custom)?;
                material_budget
                    .account(&scene.mesh_materials)
                    .map_err(A::Error::custom)?;
                // This scene has already been decoded with strict local
                // budgets. Never retain more than the global mesh budget in
                // the map; one additional individually bounded scene may
                // be allocated while checking the next map entry.
                let add = |before: usize, delta: usize| {
                    before
                        .checked_add(delta)
                        .ok_or_else(|| A::Error::custom("Project mesh geometry count overflow"))
                };
                rigs = add(rigs, scene.mesh_rigs.len())?;
                if rigs > MAX_PROJECT_RIGS {
                    return Err(A::Error::custom(format!(
                        "Project supports at most {MAX_PROJECT_RIGS} rigs"
                    )));
                }
                mesh_assets = add(mesh_assets, scene.mesh_assets.len())?;
                for mesh in scene.mesh_assets.values() {
                    vertices = add(vertices, mesh.positions.len())?;
                    triangles = add(triangles, mesh.triangles.len())?;
                }
                if mesh_assets > MAX_PROJECT_MESH_ASSETS
                    || vertices > MAX_PROJECT_MESH_VERTICES
                    || triangles > MAX_PROJECT_MESH_TRIANGLES
                {
                    return Err(A::Error::custom(format!(
                        "Project supports at most {MAX_PROJECT_MESH_ASSETS} mesh assets, {MAX_PROJECT_MESH_VERTICES} mesh vertices and {MAX_PROJECT_MESH_TRIANGLES} mesh triangles"
                    )));
                }
                scenes.insert(id, scene);
            }
            Ok(scenes)
        }
    }
    deserializer.deserialize_map(Scenes)
}

pub(crate) fn deserialize_scene_clips<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<SceneClip>, D::Error> {
    deserialize_bounded_vec::<D, SceneClip, MAX_SCENE_CLIPS>(deserializer)
}

fn deserialize_scene_objects<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<SceneObject>, D::Error> {
    deserialize_bounded_vec::<D, SceneObject, MAX_SCENE_OBJECTS>(deserializer)
}

fn deserialize_bounded_vec<'de, D, T, const LIMIT: usize>(
    deserializer: D,
) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Bounded<T, const LIMIT: usize>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>, const LIMIT: usize> Visitor<'de> for Bounded<T, LIMIT> {
        type Value = Vec<T>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "a 3D list of at most {LIMIT} entries")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
            let mut values = Vec::new();
            while values.len() < LIMIT {
                match access.next_element()? {
                    Some(value) => values.push(value),
                    None => return Ok(values),
                }
            }
            if access.next_element::<IgnoredAny>()?.is_some() {
                return Err(A::Error::custom(format!(
                    "At most {LIMIT} entries are supported in this 3D list"
                )));
            }
            Ok(values)
        }
    }

    deserializer.deserialize_seq(Bounded::<T, LIMIT>(PhantomData))
}
