//! Bounded scene-local skeletons and deterministic CPU linear-blend skinning.
//! The matrix convention is column-major and transforms column vectors.
//! glTF mesh-local positions are transformed by global joint × inverse bind;
//! the editor's object transform is applied later by its regular renderer.

use crate::scene_mesh::{SceneMesh, SceneMeshId};
use crate::scene_rig_offsets::RigOffsetTracks;
use crate::scene_rig_rotations::RigRotationTracks;
use anyhow::{bail, ensure, Context, Result};
use serde::de::{self, DeserializeSeed, Error as _, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{fmt, marker::PhantomData, sync::Arc};

pub const MAX_SCENE_RIGS: usize = 2;
pub const MAX_PROJECT_RIGS: usize = 8;
pub const MAX_RIG_NODES: usize = 32;
pub const MAX_RIG_JOINTS: usize = 16;
pub const MAX_RIG_CHANNELS: usize = 48;
pub const MAX_RIG_KEYS_PER_CHANNEL: usize = 96;
pub const MAX_RIG_KEYS: usize = 1_536;
pub const MAX_RIG_VERTICES: usize = 1_024;
pub const MAX_RIG_TRIANGLES: usize = 1_536;
pub const MAX_RIG_TIME_US: u32 = 60_000_000;
pub const RIG_WEIGHT_TOLERANCE: f64 = 0.01;
pub const MIN_RIG_SCALE: f32 = 0.0001;
pub const MAX_RIG_SCALE: f32 = 100.0;
pub const MAX_RIG_TRANSLATION_ABS: f32 = 100.0;
pub const MAX_RIG_MATRIX_ABS: f32 = 10_000.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneRig {
    #[serde(deserialize_with = "read_nodes")]
    pub nodes: Vec<RigNode>,
    #[serde(deserialize_with = "read_joints")]
    pub joints: Vec<RigJoint>,
    #[serde(deserialize_with = "read_influences")]
    pub influences: Vec<RigInfluence>,
    #[serde(deserialize_with = "read_animation")]
    pub animation: Vec<RigChannel>,
    pub motion_amount: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RigNode {
    /// Index in nodes, strictly preceding this node when present.
    pub parent: Option<u16>,
    pub bind: RigLocal,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum RigLocal {
    Matrix([f32; 16]),
    Trs {
        translation: [f32; 3],
        rotation_xyzw: [f32; 4],
        scale: [f32; 3],
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RigJoint {
    pub node: u16,
    pub inverse_bind: [f32; 16],
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RigInfluence {
    /// Indices in the rig's joint table, not node indices.
    pub joints: [u16; 4],
    pub weights: [f32; 4],
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RigChannel {
    pub node: u16,
    pub target: RigProperty,
    pub interpolation: RigInterpolation,
    pub keys: Vec<RigKey>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RigProperty {
    Translation,
    Rotation,
    Scale,
}

impl RigProperty {
    fn slot(self) -> usize {
        match self {
            Self::Translation => 0,
            Self::Rotation => 1,
            Self::Scale => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RigInterpolation {
    Linear,
    Step,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RigKey {
    pub time_us: u32,
    pub value: [f32; 4],
}

impl SceneRig {
    pub fn has_motion(&self) -> bool {
        self.motion_amount > 0.0 && !self.animation.is_empty()
    }

    pub fn duration_us(&self) -> u32 {
        self.animation
            .iter()
            .flat_map(|channel| channel.keys.iter().map(|key| key.time_us))
            .max()
            .unwrap_or(0)
    }

    pub fn key_count(&self) -> usize {
        self.animation
            .iter()
            .map(|channel| channel.keys.len())
            .fold(0, usize::saturating_add)
    }

    /// Check storage, graph/weights and the actual bind result, not a
    /// substituted static shape. Other samples are independently checked.
    pub fn validate(&self, mesh: &SceneMesh) -> Result<()> {
        self.validate_structure(mesh, None)?;
        self.deform(mesh, 0.0, 0.0, None, None, None)
            .context("Invalid rigged bind geometry")?;
        Ok(())
    }

    /// Evaluate at a scene-local fractional microsecond. Just like the
    /// stored mesh, output must remain finite, bounded, and nondegenerate.
    /// No source Arc, topology, face color or winding is modified.
    pub fn skin_mesh(
        &self,
        mesh: &SceneMesh,
        time_us: f64,
        cancel: &AtomicBool,
    ) -> Result<SceneMesh> {
        self.skin_mesh_with_offsets(mesh, time_us, None, cancel)
    }

    /// Apply manual joint translations after imported TRS blend, preserving
    /// the original rig, weighting, face attributes and mesh topology.
    pub fn skin_mesh_with_offsets(
        &self,
        mesh: &SceneMesh,
        time_us: f64,
        offsets: Option<&RigOffsetTracks>,
        cancel: &AtomicBool,
    ) -> Result<SceneMesh> {
        self.skin_mesh_with_layers(mesh, time_us, offsets, None, cancel)
    }

    pub fn is_rotation_joint(&self, node: u16) -> bool {
        self.joints.iter().any(|joint| joint.node == node)
            && self
                .nodes
                .get(usize::from(node))
                .is_some_and(|node| matches!(node.bind, RigLocal::Trs { .. }))
    }

    /// Independent parent-space translation and post-import joint-local
    /// rotation applied before hierarchy/skin solve.
    pub fn skin_mesh_with_layers(
        &self,
        mesh: &SceneMesh,
        time_us: f64,
        offsets: Option<&RigOffsetTracks>,
        rotations: Option<&RigRotationTracks>,
        cancel: &AtomicBool,
    ) -> Result<SceneMesh> {
        check_cancel(Some(cancel))?;
        check_sample_time(time_us)?;
        self.validate_structure(mesh, Some(cancel))?;
        self.validate_layers(offsets, rotations)?;
        self.deform(
            mesh,
            time_us,
            f64::from(self.motion_amount),
            offsets,
            rotations,
            Some(cancel),
        )
    }

    /// True selected-source world joint origins before inverse bind or
    /// the editor object transform; retained 0.31 translation API.
    pub fn joint_world_positions(
        &self,
        time_us: f64,
        offsets: Option<&RigOffsetTracks>,
        cancel: &AtomicBool,
    ) -> Result<Vec<(u16, [f32; 3])>> {
        self.joint_world_positions_with_layers(time_us, offsets, None, cancel)
    }

    pub fn joint_world_positions_with_layers(
        &self,
        time_us: f64,
        offsets: Option<&RigOffsetTracks>,
        rotations: Option<&RigRotationTracks>,
        cancel: &AtomicBool,
    ) -> Result<Vec<(u16, [f32; 3])>> {
        let world = self.joint_pose_world(time_us, offsets, rotations, cancel)?;
        self.joints
            .iter()
            .map(|joint| {
                let m = &world[usize::from(joint.node)];
                Ok((joint.node, represent_point([m[12], m[13], m[14]])?))
            })
            .collect()
    }

    /// Joint origin and transformed unit-X/Y/Z endpoints, all in real
    /// selected-source world space before inverse bind and object transform.
    pub fn joint_world_axes_with_layers(
        &self,
        node: u16,
        time_us: f64,
        offsets: Option<&RigOffsetTracks>,
        rotations: Option<&RigRotationTracks>,
        cancel: &AtomicBool,
    ) -> Result<([f32; 3], [[f32; 3]; 3])> {
        let world = self.joint_pose_world(time_us, offsets, rotations, cancel)?;
        ensure!(
            self.joints.iter().any(|joint| joint.node == node),
            "Selected rig node is not a joint"
        );
        let m = &world[usize::from(node)];
        let origin = represent_point([m[12], m[13], m[14]])?;
        let endpoints = [
            represent_point(transform(m, [1., 0., 0.]))?,
            represent_point(transform(m, [0., 1., 0.]))?,
            represent_point(transform(m, [0., 0., 1.]))?,
        ];
        Ok((origin, endpoints))
    }

    fn joint_pose_world(
        &self,
        time_us: f64,
        offsets: Option<&RigOffsetTracks>,
        rotations: Option<&RigRotationTracks>,
        cancel: &AtomicBool,
    ) -> Result<[Mat4; MAX_RIG_NODES]> {
        check_cancel(Some(cancel))?;
        check_sample_time(time_us)?;
        self.validate_pose_graph(Some(cancel))?;
        self.validate_layers(offsets, rotations)?;
        self.pose_world(
            time_us,
            f64::from(self.motion_amount),
            offsets,
            rotations,
            Some(cancel),
        )
    }

    fn validate_layers(
        &self,
        offsets: Option<&RigOffsetTracks>,
        rotations: Option<&RigRotationTracks>,
    ) -> Result<()> {
        if let Some(offsets) = offsets {
            offsets.validate_for_rig(self)?;
        }
        if let Some(rotations) = rotations {
            rotations.validate_for_rig(self)?;
        }
        Ok(())
    }

    fn validate_structure(&self, mesh: &SceneMesh, cancel: Option<&AtomicBool>) -> Result<()> {
        ensure!(
            mesh.positions.len() <= MAX_RIG_VERTICES && mesh.triangles.len() <= MAX_RIG_TRIANGLES,
            "At most {MAX_RIG_VERTICES} vertices and {MAX_RIG_TRIANGLES} triangles per rig"
        );
        mesh.validate()?;
        ensure!(
            self.influences.len() == mesh.positions.len(),
            "Rig needs exactly one influence record per mesh vertex"
        );
        self.validate_pose_graph(cancel)?;
        for (vertex, influence) in self.influences.iter().enumerate() {
            if vertex % 32 == 0 {
                check_cancel(cancel)?;
            }
            ensure!(
                influence
                    .joints
                    .iter()
                    .all(|&joint| usize::from(joint) < self.joints.len()),
                "Vertex {vertex} refers to an unknown joint slot"
            );
            ensure!(
                influence
                    .weights
                    .iter()
                    .all(|weight| (0.0..=1.0).contains(weight)),
                "Vertex {vertex} has a nonfinite, negative or excessive skin weight"
            );
            let total: f64 = influence.weights.into_iter().map(f64::from).sum();
            ensure!(
                (1.0 - RIG_WEIGHT_TOLERANCE..=1.0 + RIG_WEIGHT_TOLERANCE).contains(&total),
                "Vertex {vertex} skin weights do not sum to one within tolerance"
            );
            for i in 0..4 {
                for j in i + 1..4 {
                    ensure!(
                        influence.weights[i] == 0.0
                            || influence.weights[j] == 0.0
                            || influence.joints[i] != influence.joints[j],
                        "Vertex {vertex} repeats a nonzero joint influence"
                    );
                }
            }
        }

        check_cancel(cancel)
    }

    fn validate_pose_graph(&self, cancel: Option<&AtomicBool>) -> Result<()> {
        ensure!(
            (0.0..=1.0).contains(&self.motion_amount),
            "Rig motion amount must be finite and between 0 and 1"
        );
        ensure!(
            (1..=MAX_RIG_NODES).contains(&self.nodes.len())
                && (1..=MAX_RIG_JOINTS).contains(&self.joints.len()),
            "Rig needs 1–{MAX_RIG_NODES} nodes and 1–{MAX_RIG_JOINTS} joints"
        );
        ensure!(
            self.animation.len() <= MAX_RIG_CHANNELS && self.key_count() <= MAX_RIG_KEYS,
            "Rig is limited to {MAX_RIG_CHANNELS} channels and {MAX_RIG_KEYS} total keys"
        );

        let mut roots = [0; MAX_RIG_NODES];
        for (i, node) in self.nodes.iter().enumerate() {
            check_cancel(cancel)?;
            ensure!(
                node.parent.is_none_or(|parent| usize::from(parent) < i),
                "Rig node {i} must follow its parent in topological order"
            );
            roots[i] = node.parent.map_or(i, |p| roots[usize::from(p)]);
            match node.bind {
                RigLocal::Matrix(m) => check_matrix(m)
                    .with_context(|| format!("Invalid bind matrix for rig node {i}"))?,
                RigLocal::Trs {
                    translation,
                    rotation_xyzw,
                    scale,
                } => {
                    check_translation(translation)?;
                    check_quaternion(rotation_xyzw)?;
                    check_scale(scale)?;
                }
            }
        }

        let mut joint_nodes = [false; MAX_RIG_NODES];
        let mut skin_nodes = [false; MAX_RIG_NODES];
        let mut shared_root = None;
        for (i, joint) in self.joints.iter().enumerate() {
            let at = usize::from(joint.node);
            ensure!(
                at < self.nodes.len() && !joint_nodes[at],
                "Rig joint {i} has a missing or repeated node"
            );
            joint_nodes[at] = true;
            ensure!(
                shared_root.is_none_or(|root| root == roots[at]),
                "All rig joints must belong to one retained tree"
            );
            shared_root = Some(roots[at]);
            check_matrix(joint.inverse_bind)
                .with_context(|| format!("Invalid inverse bind for rig joint {i}"))?;
            let mut cursor = Some(joint.node);
            while let Some(node) = cursor {
                let index = usize::from(node);
                if skin_nodes[index] {
                    break;
                }
                skin_nodes[index] = true;
                cursor = self.nodes[index].parent;
            }
        }

        let mut channels = [[false; 3]; MAX_RIG_NODES];
        for channel in &self.animation {
            check_cancel(cancel)?;
            let index = usize::from(channel.node);
            let slot = channel.target.slot();
            ensure!(
                index < self.nodes.len() && skin_nodes[index] && !channels[index][slot],
                "Rig channel targets an unrelated/missing node or repeats its property"
            );
            channels[index][slot] = true;
            ensure!(
                matches!(self.nodes[index].bind, RigLocal::Trs { .. }),
                "Matrix-bound rig nodes cannot receive animation channels"
            );
            ensure!(
                (1..=MAX_RIG_KEYS_PER_CHANNEL).contains(&channel.keys.len()),
                "Rig channel needs 1–{MAX_RIG_KEYS_PER_CHANNEL} keys"
            );
            let mut previous = None;
            for key in &channel.keys {
                ensure!(
                    key.time_us <= MAX_RIG_TIME_US && previous.is_none_or(|p| p < key.time_us),
                    "Rig key times must be strictly increasing and within 0–60 seconds"
                );
                let [x, y, z, w] = key.value;
                match channel.target {
                    RigProperty::Translation => {
                        ensure!(w == 0.0, "Rig translation key padding must be zero");
                        check_translation([x, y, z])?;
                    }
                    RigProperty::Scale => {
                        ensure!(w == 0.0, "Rig scale key padding must be zero");
                        check_scale([x, y, z])?;
                    }
                    RigProperty::Rotation => check_quaternion(key.value)?,
                }
                previous = Some(key.time_us);
            }
        }
        check_cancel(cancel)
    }

    fn pose_world(
        &self,
        time_us: f64,
        amount: f64,
        offsets: Option<&RigOffsetTracks>,
        rotations: Option<&RigRotationTracks>,
        cancel: Option<&AtomicBool>,
    ) -> Result<[Mat4; MAX_RIG_NODES]> {
        check_cancel(cancel)?;
        let mut locals = [Local::Matrix(IDENTITY); MAX_RIG_NODES];
        for (local, node) in locals.iter_mut().zip(&self.nodes) {
            *local = match node.bind {
                RigLocal::Matrix(m) => Local::Matrix(m.map(f64::from)),
                RigLocal::Trs {
                    translation,
                    rotation_xyzw,
                    scale,
                } => Local::Trs {
                    translation: translation.map(f64::from),
                    rotation: normalize(rotation_xyzw.map(f64::from)),
                    scale: scale.map(f64::from),
                },
            };
        }
        if amount > 0.0 {
            for channel in &self.animation {
                let Local::Trs {
                    translation,
                    rotation,
                    scale,
                } = &mut locals[usize::from(channel.node)]
                else {
                    bail!("Matrix-bound rig nodes cannot receive animation channels");
                };
                let value = sample(channel, time_us);
                let xyz: [f64; 3] = [value[0], value[1], value[2]];
                match channel.target {
                    RigProperty::Translation => *translation = lerp(*translation, xyz, amount),
                    RigProperty::Scale => *scale = lerp(*scale, xyz, amount),
                    RigProperty::Rotation => *rotation = slerp(*rotation, value, amount),
                }
            }
        }

        if let Some(rotations) = rotations {
            for track in &rotations.tracks {
                let Local::Trs { rotation, .. } = &mut locals[usize::from(track.node)] else {
                    bail!("Matrix-bound rig nodes cannot receive manual rotation");
                };
                // Active xyzw quaternions on column vectors: local manual
                // rotation first, then sampled source joint orientation.
                let manual = track.sample(time_us);
                if manual[..3] == [0.; 3] && manual[3].abs() == 1. {
                    // Preserve the v22 sampled source bits for a neutral
                    // control, including antipodes and interpolation phases.
                    continue;
                }
                *rotation = normalize(quaternion_product(*rotation, manual));
            }
        }

        let mut deltas = [None; MAX_RIG_NODES];
        if let Some(offsets) = offsets {
            for track in &offsets.tracks {
                deltas[usize::from(track.node)] = Some(track.sample(time_us));
            }
        }
        let mut world = [IDENTITY; MAX_RIG_NODES];
        for (i, node) in self.nodes.iter().enumerate() {
            let mut local = locals[i].matrix();
            if let Some(delta) = deltas[i] {
                // Add in parent axes, not after globalJoint and not through
                // the joint's own rotation/scale. Also works on affine binds.
                for (axis, value) in delta.into_iter().enumerate() {
                    local[12 + axis] += value;
                }
            }
            world[i] = node
                .parent
                .map_or(local, |p| mul(&world[usize::from(p)], &local));
        }
        check_cancel(cancel)?;
        Ok(world)
    }

    fn deform(
        &self,
        mesh: &SceneMesh,
        time_us: f64,
        amount: f64,
        offsets: Option<&RigOffsetTracks>,
        rotations: Option<&RigRotationTracks>,
        cancel: Option<&AtomicBool>,
    ) -> Result<SceneMesh> {
        let world = self.pose_world(time_us, amount, offsets, rotations, cancel)?;
        let mut palette = [IDENTITY; MAX_RIG_JOINTS];
        for (entry, joint) in palette.iter_mut().zip(&self.joints) {
            *entry = mul(
                &world[usize::from(joint.node)],
                &joint.inverse_bind.map(f64::from),
            );
        }

        let mut positions = Vec::with_capacity(mesh.positions.len());
        for (i, (point, influence)) in mesh.positions.iter().zip(&self.influences).enumerate() {
            if i % 16 == 0 {
                check_cancel(cancel)?;
            }
            let point = point.map(f64::from);
            let total: f64 = influence.weights.into_iter().map(f64::from).sum();
            let mut result = [0.0; 3];
            for (slot, weight) in influence.joints.into_iter().zip(influence.weights) {
                if weight > 0.0 {
                    let p = transform(&palette[usize::from(slot)], point);
                    let weight = f64::from(weight) / total;
                    for axis in 0..3 {
                        result[axis] += p[axis] * weight;
                    }
                }
            }
            positions.push(result.map(|v| v as f32));
        }
        let mesh = SceneMesh {
            positions,
            triangles: mesh.triangles.clone(),
        };
        mesh.validate().context("Invalid deformed rig geometry")?;
        check_cancel(cancel)?;
        Ok(mesh)
    }
}

fn represent_point(point: [f64; 3]) -> Result<[f32; 3]> {
    let point = point.map(|value| value as f32);
    ensure!(
        point.iter().all(|v| v.is_finite()),
        "Joint world point is not representable"
    );
    Ok(point)
}

fn quaternion_product([ax, ay, az, aw]: [f64; 4], [bx, by, bz, bw]: [f64; 4]) -> [f64; 4] {
    [
        aw * bx + ax * bw + ay * bz - az * by,
        aw * by - ax * bz + ay * bw + az * bx,
        aw * bz + ax * by - ay * bx + az * bw,
        aw * bw - ax * bx - ay * by - az * bz,
    ]
}

fn check_sample_time(time_us: f64) -> Result<()> {
    ensure!(
        (0.0..=f64::from(MAX_RIG_TIME_US)).contains(&time_us),
        "Rig sample time must be within 0–60 seconds"
    );
    Ok(())
}

fn check_cancel(cancel: Option<&AtomicBool>) -> Result<()> {
    ensure!(
        !cancel.is_some_and(|stop| stop.load(Ordering::Relaxed)),
        "Rig pose evaluation canceled"
    );
    Ok(())
}

fn check_matrix(matrix: [f32; 16]) -> Result<()> {
    ensure!(
        matrix
            .iter()
            .all(|v| (-MAX_RIG_MATRIX_ABS..=MAX_RIG_MATRIX_ABS).contains(v)),
        "Rig matrices must have finite, bounded components"
    );
    ensure!(
        (matrix[3], matrix[7], matrix[11], matrix[15]) == (0.0, 0.0, 0.0, 1.0),
        "Rig matrix must be column-major affine"
    );
    let [a, b, c] = [0, 4, 8].map(|i| [matrix[i], matrix[i + 1], matrix[i + 2]].map(f64::from));
    let volume = [
        b[1] * c[2] - b[2] * c[1],
        b[2] * c[0] - b[0] * c[2],
        b[0] * c[1] - b[1] * c[0],
    ];
    let factor = dot(a, a).sqrt() * dot(b, b).sqrt() * dot(c, c).sqrt();
    ensure!(
        factor > 0.0 && dot(a, volume) > factor * 1e-8,
        "Rig matrix must be nonsingular and orientation-preserving"
    );
    Ok(())
}

fn check_translation(t: [f32; 3]) -> Result<()> {
    ensure!(
        t.iter()
            .all(|x| (-MAX_RIG_TRANSLATION_ABS..=MAX_RIG_TRANSLATION_ABS).contains(x)),
        "Rig translations must have finite, bounded components"
    );
    Ok(())
}

fn check_scale(scale: [f32; 3]) -> Result<()> {
    ensure!(
        scale
            .iter()
            .all(|s| (MIN_RIG_SCALE..=MAX_RIG_SCALE).contains(s)),
        "Rig scales must be finite, positive and within {MIN_RIG_SCALE}–{MAX_RIG_SCALE}"
    );
    Ok(())
}

fn check_quaternion(q: [f32; 4]) -> Result<()> {
    ensure!(
        q.iter()
            .all(|v| (-MAX_RIG_MATRIX_ABS..=MAX_RIG_MATRIX_ABS).contains(v))
            && q.iter().any(|&v| v != 0.0),
        "Rig quaternion needs finite, bounded components and a nonzero norm"
    );
    Ok(())
}

type Mat4 = [f64; 16];
const IDENTITY: Mat4 = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];

#[derive(Clone, Copy)]
enum Local {
    Matrix(Mat4),
    Trs {
        translation: [f64; 3],
        rotation: [f64; 4],
        scale: [f64; 3],
    },
}

impl Local {
    fn matrix(self) -> Mat4 {
        let ([tx, ty, tz], [x, y, z, w], [sx, sy, sz]) = match self {
            Self::Matrix(matrix) => return matrix,
            Self::Trs {
                translation,
                rotation,
                scale,
            } => (translation, rotation, scale),
        };
        [
            sx * (1.0 - 2.0 * (y * y + z * z)),
            sx * 2.0 * (x * y + w * z),
            sx * 2.0 * (x * z - w * y),
            0.0,
            sy * 2.0 * (x * y - w * z),
            sy * (1.0 - 2.0 * (x * x + z * z)),
            sy * 2.0 * (y * z + w * x),
            0.0,
            sz * 2.0 * (x * z + w * y),
            sz * 2.0 * (y * z - w * x),
            sz * (1.0 - 2.0 * (x * x + y * y)),
            0.0,
            tx,
            ty,
            tz,
            1.0,
        ]
    }
}

fn mul(a: &Mat4, b: &Mat4) -> Mat4 {
    std::array::from_fn(|i| {
        let (row, column) = (i % 4, i / 4);
        (0..4).map(|k| a[k * 4 + row] * b[column * 4 + k]).sum()
    })
}

fn transform(m: &Mat4, p: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|i| m[i] * p[0] + m[4 + i] * p[1] + m[8 + i] * p[2] + m[12 + i])
}

fn dot<const N: usize>(a: [f64; N], b: [f64; N]) -> f64 {
    a.into_iter().zip(b).map(|(x, y)| x * y).sum()
}

fn lerp<const N: usize>(a: [f64; N], b: [f64; N], t: f64) -> [f64; N] {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

fn normalize(q: [f64; 4]) -> [f64; 4] {
    let n = dot(q, q).sqrt();
    q.map(|v| v / n)
}

fn slerp(a: [f64; 4], b: [f64; 4], t: f64) -> [f64; 4] {
    let a = normalize(a);
    let mut b = normalize(b);
    let mut cosine = dot(a, b);
    if cosine < 0.0 {
        b = b.map(|x| -x);
        cosine = -cosine;
    }
    cosine = cosine.clamp(0.0, 1.0);
    if cosine > 0.9995 {
        // Numerically stable limit for almost coincident rotations.
        return normalize(lerp(a, b, t));
    }
    let theta = cosine.acos();
    let den = theta.sin();
    let wa = ((1.0 - t) * theta).sin() / den;
    let wb = (t * theta).sin() / den;
    normalize(std::array::from_fn(|i| wa * a[i] + wb * b[i]))
}

fn sample(channel: &RigChannel, time_us: f64) -> [f64; 4] {
    let keys = &channel.keys; // nonempty and strictly increasing after validation
    let i = keys.partition_point(|key| f64::from(key.time_us) <= time_us);
    if i == 0 {
        return keys[0].value.map(f64::from);
    }
    let a = &keys[i - 1];
    let va = a.value.map(f64::from);
    if channel.interpolation == RigInterpolation::Step || i == keys.len() {
        return va;
    }
    let b = &keys[i];
    let vb = b.value.map(f64::from);
    let phase = (time_us - f64::from(a.time_us)) / f64::from(b.time_us - a.time_us);
    match channel.target {
        RigProperty::Rotation => slerp(va, vb, phase),
        _ => lerp(va, vb, phase),
    }
}

pub(crate) fn deserialize_rigs<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<SceneMeshId, Arc<SceneRig>>, D::Error> {
    struct Rigs;
    impl<'de> Visitor<'de> for Rigs {
        type Value = BTreeMap<SceneMeshId, Arc<SceneRig>>;
        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(out, "at most {MAX_SCENE_RIGS} separate scene rigs")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut source: A) -> Result<Self::Value, A::Error> {
            if source.size_hint().is_some_and(|n| n > MAX_SCENE_RIGS) {
                return Err(de::Error::custom("Too many scene rigs"));
            }
            let mut result = BTreeMap::new();
            while let Some(id) = source.next_key::<SceneMeshId>()? {
                if id.0 == 0 || result.contains_key(&id) || result.len() >= MAX_SCENE_RIGS {
                    return Err(de::Error::custom(
                        "Zero, duplicate or excessive scene rig ID",
                    ));
                }
                result.insert(id, Arc::new(source.next_value()?));
            }
            Ok(result)
        }
    }

    d.deserialize_map(Rigs)
}

fn read_nodes<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<RigNode>, D::Error> {
    BoundedList::new(MAX_RIG_NODES, "rig nodes").deserialize(d)
}

fn read_joints<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<RigJoint>, D::Error> {
    BoundedList::new(MAX_RIG_JOINTS, "rig joints").deserialize(d)
}

fn read_influences<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<RigInfluence>, D::Error> {
    BoundedList::new(MAX_RIG_VERTICES, "rig influences").deserialize(d)
}

fn read_animation<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<RigChannel>, D::Error> {
    struct Animation;
    impl<'de> Visitor<'de> for Animation {
        type Value = Vec<RigChannel>;

        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                out,
                "at most {MAX_RIG_CHANNELS} rig channels and {MAX_RIG_KEYS} total keys"
            )
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut source: A) -> Result<Self::Value, A::Error> {
            let size = source.size_hint().unwrap_or(0);
            if size > MAX_RIG_CHANNELS {
                return Err(de::Error::invalid_length(size, &self));
            }
            let mut remaining = MAX_RIG_KEYS;
            let mut channels = Vec::with_capacity(size);
            while channels.len() < MAX_RIG_CHANNELS && remaining > 0 {
                let Some(channel) = source
                    .next_element_seed(ChannelSeed(remaining.min(MAX_RIG_KEYS_PER_CHANNEL)))?
                else {
                    return Ok(channels);
                };
                remaining -= channel.keys.len();
                channels.push(channel);
            }
            if source.next_element::<IgnoredAny>()?.is_some() {
                return Err(A::Error::custom(
                    "Rig aggregate channel or key budget exhausted",
                ));
            }
            Ok(channels)
        }
    }
    d.deserialize_seq(Animation)
}

impl<'de> Deserialize<'de> for RigChannel {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        ChannelSeed(MAX_RIG_KEYS_PER_CHANNEL).deserialize(d)
    }
}

struct ChannelSeed(usize);
impl<'de> DeserializeSeed<'de> for ChannelSeed {
    type Value = RigChannel;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "snake_case")]
        enum Field {
            Node,
            Target,
            Interpolation,
            Keys,
        }

        struct Channel(usize);
        impl<'de> Visitor<'de> for Channel {
            type Value = RigChannel;
            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("a typed rig animation channel")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut source: A) -> Result<RigChannel, A::Error> {
                let (mut node, mut target, mut interpolation, mut keys) = (None, None, None, None);
                while let Some(field) = source.next_key::<Field>()? {
                    match field {
                        Field::Node if node.is_none() => node = Some(source.next_value()?),
                        Field::Target if target.is_none() => target = Some(source.next_value()?),
                        Field::Interpolation if interpolation.is_none() => {
                            interpolation = Some(source.next_value()?)
                        }
                        Field::Keys if keys.is_none() => {
                            keys =
                                Some(source.next_value_seed(BoundedList::<RigKey>::new(
                                    self.0, "rig keys",
                                ))?)
                        }
                        Field::Node => return Err(de::Error::duplicate_field("node")),
                        Field::Target => return Err(de::Error::duplicate_field("target")),
                        Field::Interpolation => {
                            return Err(de::Error::duplicate_field("interpolation"))
                        }
                        Field::Keys => return Err(de::Error::duplicate_field("keys")),
                    }
                }
                let keys = keys.ok_or_else(|| de::Error::missing_field("keys"))?;
                if keys.is_empty() {
                    return Err(A::Error::custom("Rig channel must have at least one key"));
                }
                Ok(RigChannel {
                    node: node.ok_or_else(|| de::Error::missing_field("node"))?,
                    target: target.ok_or_else(|| de::Error::missing_field("target"))?,
                    interpolation: interpolation
                        .ok_or_else(|| de::Error::missing_field("interpolation"))?,
                    keys,
                })
            }
        }
        d.deserialize_struct(
            "RigChannel",
            &["node", "target", "interpolation", "keys"],
            Channel(self.0),
        )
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
                values.reserve_exact(values.len().max(4).min(self.limit - values.len()));
            }
            values.push(value);
        }
        if source.next_element::<IgnoredAny>()?.is_some() {
            return Err(de::Error::invalid_length(self.limit + 1, &self));
        }
        Ok(values)
    }
}
