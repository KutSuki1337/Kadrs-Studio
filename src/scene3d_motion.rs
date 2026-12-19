//! Source-local keyframe evaluation for real Scene3D geometry. Authored
//! keys are bounded, binary searched on an exact rational sample time,
//! and evaluated as componentwise linear TRS/camera values.

use crate::{
    scene3d::{
        SceneCamera, SceneClip, SceneDocument, SceneObject, ScenePrimitive, SceneTransform,
        MAX_SCENE_OBJECTS,
    },
    scene3d_render::{
        check_raster_canvas, mesh_render_work, project_object_axes, project_object_point,
        render_scene_rgb, render_scene_rgb_prepared, render_scene_rgb_reusing_prepared,
        render_scene_rgba, render_scene_rgba_prepared, render_scene_rgba_reusing_prepared,
        PreparedSceneMeshes,
    },
    scene_material::MAX_SCENE_MATERIALS,
    scene_mesh::{SceneMesh, SceneMeshId, MAX_SCENE_MESHES},
    scene_rig::{SceneRig, MAX_SCENE_RIGS},
    scene_rig_offsets::RigOffsetTracks,
    scene_rig_rotations::RigRotationTracks,
};
use anyhow::{ensure, Context, Result};
use serde::de::{Error as _, IgnoredAny, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::marker::PhantomData;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

pub const MAX_SCENE_KEYS: usize = 32;
pub const MAX_SCENE_OBJECT_TRACKS: usize = 16;
const MAX_SCENE_FRAME_RATE: u32 = 240;
const MIN_CAMERA_DISTANCE: f64 = 0.05_f32 as f64;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneAnimation {
    #[serde(default, deserialize_with = "camera_keys")]
    pub camera: Vec<SceneCameraKey>,
    #[serde(default, deserialize_with = "object_tracks")]
    pub objects: Vec<SceneObjectTrack>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneCameraKey {
    pub ms: u64,
    pub value: SceneCamera,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneObjectTrack {
    pub object_id: u64,
    #[serde(deserialize_with = "transform_keys")]
    pub keys: Vec<SceneTransformKey>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneTransformKey {
    pub ms: u64,
    pub value: SceneTransform,
}

impl SceneAnimation {
    pub fn is_empty(&self) -> bool {
        self.camera.is_empty() && self.objects.is_empty()
    }

    /// Validate stored tracks and the continuous camera curve. This is safe
    /// to call from SceneDocument::validate: it never validates the document
    /// recursively. An anchor at duration_ms is an interpolation target,
    /// not an extra displayed frame.
    pub fn validate(&self, scene: &SceneDocument) -> Result<()> {
        ensure!(
            self.camera.len() <= MAX_SCENE_KEYS,
            "At most {MAX_SCENE_KEYS} scene camera keys"
        );
        ensure!(
            self.objects.len() <= MAX_SCENE_OBJECT_TRACKS,
            "At most {MAX_SCENE_OBJECT_TRACKS} scene object tracks"
        );

        let previous_static = self
            .camera
            .first()
            .filter(|key| key.ms > 0)
            .map(|_| scene.camera);
        if let Some(camera) = previous_static {
            camera.validate()?;
        }
        let mut previous_camera = previous_static;
        let mut previous_time = None;
        for key in &self.camera {
            check_key_time(previous_time, key.ms, scene.duration_ms)?;
            key.value
                .validate()
                .with_context(|| format!("Invalid scene camera key at {} ms", key.ms))?;
            if let Some(before) = previous_camera {
                safe_camera_segment(before, key.value).with_context(|| {
                    format!("Unsafe scene camera segment ending at {} ms", key.ms)
                })?;
            }
            previous_camera = Some(key.value);
            previous_time = Some(key.ms);
        }

        let mut seen = HashSet::with_capacity(self.objects.len());
        for track in &self.objects {
            ensure!(
                track.object_id != 0
                    && seen.insert(track.object_id)
                    && scene
                        .objects
                        .iter()
                        .any(|object| object.id == track.object_id),
                "Unknown or duplicate object {} in scene animation",
                track.object_id
            );
            ensure!(
                (1..=MAX_SCENE_KEYS).contains(&track.keys.len()),
                "Scene object {} needs 1–{MAX_SCENE_KEYS} transform keys",
                track.object_id
            );
            let mut previous_time = None;
            for key in &track.keys {
                check_key_time(previous_time, key.ms, scene.duration_ms)?;
                key.value.validate().with_context(|| {
                    format!(
                        "Invalid transform key for scene object {} at {} ms",
                        track.object_id, key.ms
                    )
                })?;
                previous_time = Some(key.ms);
            }
        }
        Ok(())
    }
}

fn check_key_time(previous: Option<u64>, next: u64, duration_ms: u64) -> Result<()> {
    ensure!(
        next <= duration_ms,
        "Scene key at {next} ms exceeds its {duration_ms} ms source duration"
    );
    ensure!(
        previous.is_none_or(|old| old < next),
        "Scene key times must be strictly increasing and unique"
    );
    Ok(())
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a.into_iter().zip(b).map(|(x, y)| x * y).sum()
}

fn closest_parameter(origin: [f64; 3], delta: [f64; 3], lo: f64, hi: f64) -> f64 {
    let v2 = dot(delta, delta);
    if v2 == 0.0 {
        lo
    } else {
        (-dot(origin, delta) / v2).clamp(lo, hi)
    }
}

fn point(origin: [f64; 3], delta: [f64; 3], t: f64) -> [f64; 3] {
    std::array::from_fn(|i| origin[i] + delta[i] * t)
}

fn safe_camera_segment(a: SceneCamera, b: SceneCamera) -> Result<()> {
    // At every interpolation time the target displacement is d0+t*delta.
    // Its nearest point to the origin may be in the actual segment interior,
    // even when both endpoint view directions are individually valid.
    let d0 = std::array::from_fn(|i| f64::from(a.target[i]) - f64::from(a.position[i]));
    let d1: [f64; 3] = std::array::from_fn(|i| f64::from(b.target[i]) - f64::from(b.position[i]));
    let delta = std::array::from_fn(|i| d1[i] - d0[i]);
    let minimum = point(d0, delta, closest_parameter(d0, delta, 0.0, 1.0));
    let required = MIN_CAMERA_DISTANCE * MIN_CAMERA_DISTANCE;
    ensure!(
        dot(minimum, minimum) >= required,
        "Camera passes within 0.05 units of its target between keys"
    );

    // A pose eventually stores f32 positions again. Bound nearest rounding
    // of each varying position/target coordinate. Constant coordinates are
    // exact. The nearest point in each resulting coordinate error box has
    // abs(component)=max(abs(d_i)-error_i, 0). Check the analytic minimum
    // of that piecewise quadratic too, not just fixed temporal samples.
    fn half_ulp_bound(a: f32, b: f32) -> f64 {
        if a == b {
            0.0
        } else {
            f64::from(a.abs().max(b.abs())) * f64::from(f32::EPSILON) * 0.5
        }
    }
    let error: [f64; 3] = std::array::from_fn(|i| {
        half_ulp_bound(a.position[i], b.position[i]) + half_ulp_bound(a.target[i], b.target[i])
    });
    let mut breaks = [0.0_f64; 8];
    breaks[1] = 1.0;
    let mut n = 2;
    for i in 0..3 {
        if delta[i] == 0.0 || error[i] == 0.0 {
            continue;
        }
        for edge in [-error[i], error[i]] {
            let time = (edge - d0[i]) / delta[i];
            if time > 0.0 && time < 1.0 {
                breaks[n] = time;
                n += 1;
            }
        }
    }
    breaks[..n].sort_unstable_by(f64::total_cmp);
    for domain in breaks[..n].windows(2) {
        let middle = point(d0, delta, (domain[0] + domain[1]) * 0.5);
        let mut origin = [0.0; 3];
        let mut slope = [0.0; 3];
        for i in 0..3 {
            if error[i] == 0.0 {
                origin[i] = d0[i];
                slope[i] = delta[i];
            } else if middle[i] > error[i] {
                origin[i] = d0[i] - error[i];
                slope[i] = delta[i];
            } else if middle[i] < -error[i] {
                origin[i] = d0[i] + error[i];
                slope[i] = delta[i];
            }
        }
        let t = closest_parameter(origin, slope, domain[0], domain[1]);
        let eps = point(d0, delta, t);
        let lower: [f64; 3] = std::array::from_fn(|i| (eps[i].abs() - error[i]).max(0.0));
        ensure!(
            dot(lower, lower) >= required,
            "Camera is too close to its target for stable interpolation precision"
        );
    }
    Ok(())
}

impl SceneDocument {
    /// Actual authored temporal data: camera/object keys or a skin with
    /// active imported or manual motion on a mesh instance. Constant
    /// solutions, including a fixed manual pose from t=0, can still be
    /// rasterized once. Stored, uninstanced rigs do not make it temporal.
    pub fn has_temporal_content(&self) -> bool {
        !self.animation.is_empty()
            || self
                .referenced_mesh_rigs()
                .any(|(id, rig)| self.rig_pose_is_temporal(id, rig))
    }

    pub(crate) fn rig_pose_is_temporal(&self, id: SceneMeshId, rig: &SceneRig) -> bool {
        rig.has_motion()
            || self.mesh_rig_offsets.get(&id).is_some_and(|offsets| {
                offsets.tracks.iter().any(|track| {
                    let Some(first) = track.keys.first() else {
                        return false;
                    };
                    (first.time_us > 0 && first.delta != [0.0; 3])
                        || track.keys[1..].iter().any(|key| key.delta != first.delta)
                })
            })
            || self
                .mesh_rig_rotations
                .get(&id)
                .is_some_and(|rotations| rotations.is_temporal())
    }

    pub(crate) fn referenced_mesh_rigs(
        &self,
    ) -> impl Iterator<Item = (SceneMeshId, &Arc<SceneRig>)> + '_ {
        self.mesh_rigs.iter().filter_map(|(&id, rig)| {
            self.objects
                .iter()
                .any(|object| object.primitive == ScenePrimitive::Mesh(id))
                .then_some((id, rig))
        })
    }
}

/// Canonical nonnegative millisecond rational. An integer time and the
/// same time sampled from a CFR placement compare equal without an epsilon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SceneTime {
    numerator_ms: u128,
    denominator: u32,
}

impl SceneTime {
    pub const fn at_ms(ms: u64) -> Self {
        Self {
            numerator_ms: ms as u128,
            denominator: 1,
        }
    }

    /// Construct an exact authored key clock without rounding to whole ms.
    pub fn at_us(us: u32) -> Self {
        Self::reduce(u128::from(us), 1_000)
    }

    /// Sample the checked half-open placement at an absolute output frame.
    /// The placement starts and ends on the canonically rounded frame
    /// boundaries (half up); if they coincide, no frame is occupied.
    /// Inside that window source time advances by exactly 1000/fps ms.
    pub fn for_clip_frame(clip: &SceneClip, at_frame: u64, fps: u32) -> Result<Self> {
        ensure!(
            (1..=MAX_SCENE_FRAME_RATE).contains(&fps),
            "Invalid scene output frame rate"
        );
        let length = clip
            .out_ms
            .checked_sub(clip.in_ms)
            .filter(|length| *length > 0)
            .context("Scene placement source trim must be nonempty")?;
        let timeline_end = clip
            .start_ms
            .checked_add(length)
            .context("Scene placement end exceeds the clock")?;
        let rate = u128::from(fps);
        let frame = |ms| {
            u64::try_from((u128::from(ms) * rate + 500) / 1_000)
                .context("Scene placement frame exceeds the clock")
        };
        let first = frame(clip.start_ms)?;
        let end = frame(timeline_end)?;
        ensure!(
            (first..end).contains(&at_frame),
            "Frame {at_frame} is outside the scene placement"
        );
        let raw = u128::from(clip.in_ms) * rate + u128::from(at_frame - first) * 1_000;
        let numerator = raw.min(u128::from(clip.out_ms) * rate - 1);
        Ok(Self::reduce(numerator, fps))
    }

    /// Nearest whole millisecond, half up, for displaying a UI field. Keep
    /// the exact SceneTime itself when evaluating poses or comparing frames.
    pub const fn rounded_ms(self) -> u64 {
        ((self.numerator_ms + (self.denominator / 2) as u128) / self.denominator as u128) as u64
    }

    /// The exact authored sample phase converted once to fractional
    /// microseconds, without passing through rounded milliseconds.
    /// The scene's bounded time range is checked before invoking a skin.
    pub fn as_microseconds_f64(self) -> f64 {
        (self.numerator_ms as f64) * 1_000.0 / f64::from(self.denominator)
    }

    fn reduce(numerator: u128, denominator: u32) -> Self {
        let mut a = denominator;
        let mut b = (numerator % u128::from(denominator)) as u32;
        while b != 0 {
            (a, b) = (b, a % b);
        }
        Self {
            numerator_ms: numerator / u128::from(a),
            denominator: denominator / a,
        }
    }

    fn unit(self, ms: u64) -> u128 {
        u128::from(ms) * u128::from(self.denominator)
    }

    fn require_in(self, duration_ms: u64) -> Result<()> {
        ensure!(
            self.numerator_ms <= self.unit(duration_ms),
            "Scene time exceeds its source duration"
        );
        Ok(())
    }
}

fn mix_axis(a: f32, b: f32, t: f64) -> f32 {
    (f64::from(a) + (f64::from(b) - f64::from(a)) * t) as f32
}

fn mix_vec(a: [f32; 3], b: [f32; 3], t: f64) -> [f32; 3] {
    std::array::from_fn(|i| mix_axis(a[i], b[i], t))
}

fn mix_camera(a: SceneCamera, b: SceneCamera, t: f64) -> SceneCamera {
    SceneCamera {
        position: mix_vec(a.position, b.position, t),
        target: mix_vec(a.target, b.target, t),
        fov_y_degrees: mix_axis(a.fov_y_degrees, b.fov_y_degrees, t),
    }
}

fn mix_transform(a: SceneTransform, b: SceneTransform, t: f64) -> SceneTransform {
    SceneTransform {
        translation: mix_vec(a.translation, b.translation, t),
        rotation_deg: mix_vec(a.rotation_deg, b.rotation_deg, t),
        scale: mix_vec(a.scale, b.scale, t),
    }
}

fn sample<K, T: Copy>(
    base: T,
    keys: &[K],
    time: SceneTime,
    timestamp: impl Fn(&K) -> u64,
    value: impl Fn(&K) -> T,
    mix: impl Fn(T, T, f64) -> T,
) -> Result<T> {
    ensure!(
        keys.len() <= MAX_SCENE_KEYS,
        "Too many scene keys to evaluate"
    );
    let next = keys.partition_point(|key| time.unit(timestamp(key)) <= time.numerator_ms);
    let Some(b) = keys.get(next) else {
        return Ok(keys.last().map_or(base, value));
    };
    let (begin, a) = if next == 0 {
        (0, base)
    } else {
        (timestamp(&keys[next - 1]), value(&keys[next - 1]))
    };
    let lo = time.unit(begin);
    let hi = time.unit(timestamp(b));
    ensure!(
        lo <= time.numerator_ms && time.numerator_ms < hi,
        "Invalid scene key order for interpolation"
    );
    if time.numerator_ms == lo {
        return Ok(a);
    }
    // Subtract exact integers before converting: no loss of the fine phase
    // to large absolute timeline or source coordinates.
    let phase = (time.numerator_ms - lo) as f64 / (hi - lo) as f64;
    Ok(mix(a, value(b), phase))
}

fn sampled_camera(scene: &SceneDocument, time: SceneTime) -> Result<SceneCamera> {
    sample(
        scene.camera,
        &scene.animation.camera,
        time,
        |key| key.ms,
        |key| key.value,
        mix_camera,
    )
}

fn sampled_transform(
    scene: &SceneDocument,
    object: &SceneObject,
    time: SceneTime,
) -> Result<SceneTransform> {
    if let Some(track) = scene
        .animation
        .objects
        .iter()
        .find(|track| track.object_id == object.id)
    {
        sample(
            object.transform,
            &track.keys,
            time,
            |key| key.ms,
            |key| key.value,
            mix_transform,
        )
    } else {
        Ok(object.transform)
    }
}

/// Origin and visible endpoints of the actual local X, Y, Z axes, in
/// normalized screen coordinates (top-left origin).
pub type ProjectedRigAxes = ([f32; 2], [Option<[f32; 2]>; 3]);

fn editor_rig<'a>(
    doc: &'a SceneDocument,
    time: SceneTime,
    object_id: u64,
    width: u32,
    height: u32,
    cancel: &AtomicBool,
) -> Result<(SceneMeshId, &'a SceneRig, SceneCamera, SceneTransform)> {
    check_raster_canvas(width, height, cancel)?;
    time.require_in(doc.duration_ms)?;
    ensure!(
        doc.objects.len() <= MAX_SCENE_OBJECTS
            && doc.animation.objects.len() <= MAX_SCENE_OBJECT_TRACKS,
        "Too many 3D objects or animation tracks"
    );
    let object = doc
        .objects
        .iter()
        .find(|object| object.id == object_id)
        .context("Selected 3D object does not exist")?;
    let ScenePrimitive::Mesh(id) = object.primitive else {
        return Err(anyhow::anyhow!("Selected 3D object is not a skinned mesh"));
    };
    let rig = doc
        .mesh_rigs
        .get(&id)
        .context("Selected 3D mesh has no rig")?;
    Ok((
        id,
        rig,
        sampled_camera(doc, time)?,
        sampled_transform(doc, object, time)?,
    ))
}

/// Project an actual sampled joint into the editor viewport. Coordinates
/// are normalized [0,1] with top-left origin, using the same camera and
/// instance transform as the RGB raster. Behind-camera/outside points
/// produce None. A handle may show through preceding geometry; this does
/// not modify the scene, Program Preview or a rendered frame.
pub fn project_rig_joint(
    doc: &SceneDocument,
    time: SceneTime,
    object_id: u64,
    node: u16,
    width: u32,
    height: u32,
    cancel: &AtomicBool,
) -> Result<Option<[f32; 2]>> {
    let (id, rig, camera, transform) = editor_rig(doc, time, object_id, width, height, cancel)?;
    let positions = rig.joint_world_positions_with_layers(
        time.as_microseconds_f64(),
        doc.mesh_rig_offsets.get(&id).map(Arc::as_ref),
        doc.mesh_rig_rotations.get(&id).map(Arc::as_ref),
        cancel,
    )?;
    let position = positions
        .into_iter()
        .find_map(|(id, position)| (id == node).then_some(position))
        .context("Selected rig node is not a joint")?;
    project_object_point(camera, transform, position, width, height, cancel)
}

/// Project the evaluated joint origin and local unit axes from the actual
/// pre-inverse-bind hierarchy. When the origin is in view, each axis is
/// clipped in 3D against the camera frustum before projecting its endpoint.
/// Invisible origins and screen-degenerate axes are omitted. Like the
/// point marker this is editor-only and is not occlusion tested.
pub fn project_rig_joint_axes(
    doc: &SceneDocument,
    time: SceneTime,
    object_id: u64,
    node: u16,
    width: u32,
    height: u32,
    cancel: &AtomicBool,
) -> Result<Option<ProjectedRigAxes>> {
    let (id, rig, camera, transform) = editor_rig(doc, time, object_id, width, height, cancel)?;
    let (origin, endpoints) = rig.joint_world_axes_with_layers(
        node,
        time.as_microseconds_f64(),
        doc.mesh_rig_offsets.get(&id).map(Arc::as_ref),
        doc.mesh_rig_rotations.get(&id).map(Arc::as_ref),
        cancel,
    )?;
    project_object_axes(
        camera,
        transform,
        (origin, endpoints),
        width,
        height,
        cancel,
    )
}

fn same_layer<T>(a: Option<&Arc<T>>, b: Option<&Arc<T>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

struct BoundSkin {
    raw: Arc<SceneMesh>,
    rig: Arc<SceneRig>,
    offsets: Option<Arc<RigOffsetTracks>>,
    rotations: Option<Arc<RigRotationTracks>>,
    posed: Arc<SceneMesh>,
}

/// Cache for exactly one active scene document in an export/draft job.
/// Only immutable unrigged and constant-bind shapes are retained; moving
/// meshes are evaluated and rasterized per frame, then dropped.
pub(crate) struct SceneFrameCache<'scene> {
    binds: BTreeMap<SceneMeshId, BoundSkin>,
    static_bvhs: PreparedSceneMeshes,
    // Only the RGBA constructor borrows the fully checked authored input.
    // The borrow keeps the same document immutable for the cache lifetime.
    rgba_source: Option<&'scene SceneDocument>,
}

impl<'scene> SceneFrameCache<'scene> {
    pub(crate) fn new(scene: &SceneDocument, cancel: &AtomicBool) -> Result<Self> {
        let mut static_bvhs = if scene.mesh_rigs.is_empty() {
            PreparedSceneMeshes::new(scene, cancel)?
        } else {
            PreparedSceneMeshes::new_unrigged_source(scene, cancel)?
        };
        let mut binds = BTreeMap::new();
        for (id, rig) in scene.referenced_mesh_rigs() {
            ensure!(!cancel.load(Ordering::Relaxed), "Scene rendering canceled");
            if scene.rig_pose_is_temporal(id, rig) {
                continue;
            }
            let offsets = scene.mesh_rig_offsets.get(&id);
            let rotations = scene.mesh_rig_rotations.get(&id);
            let raw = scene
                .mesh_assets
                .get(&id)
                .context("Skin refers to a missing 3D mesh")?;
            let mesh = Arc::new(
                rig.skin_mesh_with_layers(
                    raw,
                    0.0,
                    offsets.map(Arc::as_ref),
                    rotations.map(Arc::as_ref),
                    cancel,
                )
                .with_context(|| format!("Cannot evaluate constant 3D rig {:?}", id))?,
            );
            static_bvhs.add_bind_mesh(id, &mesh, cancel)?;
            binds.insert(
                id,
                BoundSkin {
                    raw: Arc::clone(raw),
                    rig: Arc::clone(rig),
                    offsets: offsets.cloned(),
                    rotations: rotations.cloned(),
                    posed: mesh,
                },
            );
        }
        Ok(Self {
            binds,
            static_bvhs,
            rgba_source: None,
        })
    }

    /// Check the authored source once per active immutable job scene, not
    /// on each frame (validating a rig already evaluates its bind geometry).
    pub(crate) fn new_for_rgba(scene: &'scene SceneDocument, cancel: &AtomicBool) -> Result<Self> {
        ensure!(!cancel.load(Ordering::Relaxed), "Scene rendering canceled");
        ensure!(
            scene.transparent_background,
            "RGBA scene cache requires a transparent source"
        );
        scene
            .validate()
            .context("Cannot prepare an invalid transparent 3D scene")?;
        ensure!(!cancel.load(Ordering::Relaxed), "Scene rendering canceled");
        let mut prepared = Self::new(scene, cancel)?;
        prepared.rgba_source = Some(scene);
        Ok(prepared)
    }

    pub(crate) fn render_at(
        &self,
        doc: &SceneDocument,
        time: SceneTime,
        width: u32,
        height: u32,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>> {
        check_raster_canvas(width, height, cancel)?;
        mesh_render_work(doc, width, height)?;
        let sampled = pose(doc, time, cancel, Some(self))?;
        if doc.referenced_mesh_rigs().next().is_none() {
            render_scene_rgb_prepared(&sampled, width, height, cancel, &self.static_bvhs)
        } else {
            render_scene_rgb_reusing_prepared(&sampled, width, height, cancel, &self.static_bvhs)
        }
    }

    /// Use the same posed mesh and reusable acceleration as the RGB path,
    /// but rasterize straight RGBA directly, with no second color frame.
    pub(crate) fn render_rgba_at(
        &self,
        doc: &SceneDocument,
        time: SceneTime,
        width: u32,
        height: u32,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>> {
        check_raster_canvas(width, height, cancel)?;
        ensure!(
            self.rgba_source
                .is_some_and(|source| std::ptr::eq(source, doc)),
            "RGBA scene cache does not belong to this authored document"
        );
        mesh_render_work(doc, width, height)?;
        let sampled = pose(doc, time, cancel, Some(self))?;
        if doc.referenced_mesh_rigs().next().is_none() {
            render_scene_rgba_prepared(&sampled, width, height, cancel, &self.static_bvhs)
        } else {
            render_scene_rgba_reusing_prepared(&sampled, width, height, cancel, &self.static_bvhs)
        }
    }
}

fn pose(
    scene: &SceneDocument,
    time: SceneTime,
    cancel: &AtomicBool,
    cache: Option<&SceneFrameCache<'_>>,
) -> Result<SceneDocument> {
    ensure!(!cancel.load(Ordering::Relaxed), "Scene rendering canceled");
    ensure!(
        !scene.transparent_background || scene.supports_transparent_background(),
        "Прозрачный фон несовместим с ресурсами или типами объектов этой 3D-сцены"
    );
    time.require_in(scene.duration_ms)?;
    ensure!(
        scene.objects.len() <= MAX_SCENE_OBJECTS
            && scene.mesh_assets.len() <= MAX_SCENE_MESHES
            && scene.mesh_materials.len() <= MAX_SCENE_MATERIALS
            && scene.mesh_rigs.len() <= MAX_SCENE_RIGS
            && scene.mesh_rig_offsets.len() <= MAX_SCENE_RIGS
            && scene.mesh_rig_rotations.len() <= MAX_SCENE_RIGS
            && scene.animation.objects.len() <= MAX_SCENE_OBJECT_TRACKS,
        "Too many scene objects, mesh assets, materials, skins or animation tracks"
    );
    let camera = sampled_camera(scene, time)?;
    let mut objects = scene.objects.clone();
    for object in &mut objects {
        object.transform = sampled_transform(scene, object, time)?;
    }
    // Keep unrigged Arcs shared. Replace each instantiated rig's geometry
    // with its real pose; uninstanced rigs are not rendered or sampled.
    // Never return raw rig coordinates in an evaluated artistic snapshot.
    let mut mesh_assets: BTreeMap<_, _> = scene
        .mesh_assets
        .iter()
        .filter(|(id, _)| !scene.mesh_rigs.contains_key(*id))
        .map(|(&id, mesh)| (id, Arc::clone(mesh)))
        .collect();
    for (id, rig) in scene.referenced_mesh_rigs() {
        ensure!(!cancel.load(Ordering::Relaxed), "Scene rendering canceled");
        let raw = scene
            .mesh_assets
            .get(&id)
            .context("Skin refers to a missing 3D mesh")?;
        let offsets = scene.mesh_rig_offsets.get(&id);
        let rotations = scene.mesh_rig_rotations.get(&id);
        let sampled = if let Some(bind) = cache.and_then(|cache| cache.binds.get(&id)) {
            ensure!(
                Arc::ptr_eq(&bind.raw, raw)
                    && Arc::ptr_eq(&bind.rig, rig)
                    && same_layer(bind.offsets.as_ref(), offsets)
                    && same_layer(bind.rotations.as_ref(), rotations),
                "3D bind mesh changed after preparation"
            );
            Arc::clone(&bind.posed)
        } else {
            let time_us = if scene.rig_pose_is_temporal(id, rig) {
                time.as_microseconds_f64()
            } else {
                0.0
            };
            Arc::new(
                rig.skin_mesh_with_layers(
                    raw,
                    time_us,
                    offsets.map(Arc::as_ref),
                    rotations.map(Arc::as_ref),
                    cancel,
                )
                .with_context(|| format!("Cannot evaluate skinned 3D mesh {:?}", id))?,
            )
        };
        mesh_assets.insert(id, sampled);
    }
    // Skinning preserves face order/UV ownership. Share only authored
    // immutable Arcs; no texture is copied or cached with posed geometry.
    let mut mesh_materials = BTreeMap::new();
    for (&id, material) in &scene.mesh_materials {
        if !mesh_assets.contains_key(&id) && scene.mesh_rigs.contains_key(&id) {
            material.validate_for(
                scene
                    .mesh_assets
                    .get(&id)
                    .context("3D material is missing its source mesh")?,
            )?;
            continue; // Dormant source rig and its material are both omitted.
        }
        // Keep foreign nonrig IDs so validation reports them, not ignores them.
        mesh_materials.insert(id, Arc::clone(material));
    }
    Ok(SceneDocument {
        id: scene.id,
        name: scene.name.clone(),
        revision: scene.revision,
        duration_ms: scene.duration_ms,
        camera,
        light: scene.light,
        background: scene.background,
        objects,
        mesh_assets,
        mesh_materials,
        mesh_rigs: BTreeMap::new(),
        mesh_rig_offsets: BTreeMap::new(),
        mesh_rig_rotations: BTreeMap::new(),
        animation: SceneAnimation::default(),
        transparent_background: scene.transparent_background,
    })
}

/// Evaluate an already validated source document. Checks the active pose,
/// not all authored anchors every frame; validate the source when accepting
/// a new/changed SceneDocument. Missing initial keys use the static pose at
/// t=0, keys at t=0 override it, and the final authored value is held.
/// This render snapshot omits uninstanced rig resources; the authored
/// document retains them for save/reopen and re-instancing.
pub fn evaluate_scene(scene: &SceneDocument, time: SceneTime) -> Result<SceneDocument> {
    let result = pose(scene, time, &AtomicBool::new(false), None)?;
    result.validate().context("Invalid evaluated scene pose")?;
    Ok(result)
}

/// Sample one checked pose using the same CPU raster as a static scene.
pub fn render_scene_rgb_at(
    doc: &SceneDocument,
    time: SceneTime,
    width: u32,
    height: u32,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    ensure!(!cancel.load(Ordering::Relaxed), "Scene rendering canceled");
    if doc.animation.is_empty() && doc.mesh_rigs.is_empty() {
        time.require_in(doc.duration_ms)?;
        return render_scene_rgb(doc, width, height, cancel);
    }
    check_raster_canvas(width, height, cancel)?;
    mesh_render_work(doc, width, height)?;
    render_scene_rgb(&pose(doc, time, cancel, None)?, width, height, cancel)
}

/// Sample one source-local pose into tight, straight RGBA8 using the same
/// geometry, shading and binary ray coverage as the static raster. The
/// exact source clock is used for camera/object interpolation; opacity
/// itself is never interpolated. A supported skinned source still needs a
/// sampled pose at zero, even when its motion amount or instance count is zero.
pub fn render_scene_rgba_at(
    doc: &SceneDocument,
    time: SceneTime,
    width: u32,
    height: u32,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    ensure!(!cancel.load(Ordering::Relaxed), "Scene rendering canceled");
    if doc.animation.is_empty() && doc.mesh_rigs.is_empty() {
        time.require_in(doc.duration_ms)?;
        return render_scene_rgba(doc, width, height, cancel);
    }
    check_raster_canvas(width, height, cancel)?;
    time.require_in(doc.duration_ms)?;
    if doc.transparent_background {
        // Check the actual authored scene, not its pose: a snapshot drops
        // tracks and any dormant rig data. In particular it must not make
        // an unsupported source or a malformed inactive key appear valid.
        doc.validate()
            .context("Cannot render an invalid animated transparent 3D scene")?;
    }
    mesh_render_work(doc, width, height)?;
    render_scene_rgba(&pose(doc, time, cancel, None)?, width, height, cancel)
}

fn camera_keys<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<SceneCameraKey>, D::Error> {
    bounded::<D, SceneCameraKey, MAX_SCENE_KEYS>(d)
}

fn transform_keys<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<SceneTransformKey>, D::Error> {
    bounded::<D, SceneTransformKey, MAX_SCENE_KEYS>(d)
}

fn object_tracks<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<SceneObjectTrack>, D::Error> {
    bounded::<D, SceneObjectTrack, MAX_SCENE_OBJECT_TRACKS>(d)
}

fn bounded<'de, D, T, const LIMIT: usize>(d: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Bounded<T, const LIMIT: usize>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const LIMIT: usize> Visitor<'de> for Bounded<T, LIMIT> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "a sequence of at most {LIMIT} scene animation entries")
        }
        fn visit_seq<S: SeqAccess<'de>>(self, mut source: S) -> Result<Self::Value, S::Error> {
            if source.size_hint().is_some_and(|n| n > LIMIT) {
                return Err(S::Error::custom(format!(
                    "At most {LIMIT} scene animation entries are allowed"
                )));
            }
            let mut result = Vec::with_capacity(source.size_hint().unwrap_or(0).min(LIMIT));
            while result.len() < LIMIT {
                match source.next_element()? {
                    Some(value) => result.push(value),
                    None => return Ok(result),
                }
            }
            if source.next_element::<IgnoredAny>()?.is_some() {
                return Err(S::Error::custom(format!(
                    "At most {LIMIT} scene animation entries are allowed"
                )));
            }
            Ok(result)
        }
    }
    d.deserialize_seq(Bounded::<T, LIMIT>(PhantomData))
}

#[cfg(test)]
mod timed_coverage_tests {
    use super::*;
    use crate::{scene3d::SceneLight, scene_mesh::MeshTriangle};

    fn animated_scene() -> SceneDocument {
        let mut scene = SceneDocument::default();
        scene.duration_ms = 300;
        scene.background = [19, 41, 63];
        scene.transparent_background = true;
        scene.camera = SceneCamera {
            position: [0.0, 0.0, 3.0],
            target: [0.0; 3],
            fov_y_degrees: 90.0,
        };
        scene.light = SceneLight {
            direction: [0.0, 0.0, 1.0],
            intensity: 0.0,
            ambient: 1.0,
        };
        let initial = SceneTransform {
            translation: [-0.25, 0.0, 0.0],
            ..Default::default()
        };
        scene.objects = vec![SceneObject {
            id: 1,
            name: "Axial box".into(),
            primitive: ScenePrimitive::Cube,
            transform: initial,
            color: scene.background, // Coverage must never key out matching color.
        }];
        scene.animation.camera = vec![
            SceneCameraKey {
                ms: 140,
                value: scene.camera,
            },
            SceneCameraKey {
                ms: 150,
                value: SceneCamera {
                    position: [2.0, 0.0, 3.0],
                    target: [2.0, 0.0, 0.0],
                    ..scene.camera
                },
            },
        ];
        scene.animation.objects = vec![SceneObjectTrack {
            object_id: 1,
            keys: vec![
                SceneTransformKey {
                    ms: 140,
                    value: initial,
                },
                SceneTransformKey {
                    ms: 150,
                    value: SceneTransform {
                        translation: [3.75, 0.0, 0.0],
                        ..initial
                    },
                },
            ],
        }];
        scene
    }

    #[test]
    fn exact_nonzero_placement_phase_moves_camera_and_object_coverage() {
        let cancel = AtomicBool::new(false);
        let mut scene = animated_scene();
        let placement = SceneClip {
            id: 2,
            scene_id: scene.id,
            start_ms: 208,
            in_ms: 99,
            out_ms: 240,
        };
        let w = 17;
        let h = 13;
        assert!(SceneTime::for_clip_frame(&placement, 4, 24).is_err());
        assert!(SceneTime::for_clip_frame(&placement, 8, 24).is_err());
        let cases = [
            (5, 99_000.0, -0.25),              // Before the first keys.
            (6, 422_000.0 / 3.0, -7.0 / 60.0), // Relative object minus camera.
            (7, 547_000.0 / 3.0, 1.75),        // Hold both final keys.
        ];
        for (frame, time_us, projected_x) in cases {
            let time = SceneTime::for_clip_frame(&placement, frame, 24).unwrap();
            assert_eq!(time.as_microseconds_f64(), time_us);
            let image = render_scene_rgba_at(&scene, time, w, h, &cancel).unwrap();
            assert_eq!(image.len(), (w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    // Independent axial pinhole oracle: z-depth lies in
                    // [2.5, 3.5] and one pixel has slope 2/13. The sampled
                    // row constrains the farthest possible depth before
                    // exiting the top/bottom of the cube. Over that depth
                    // interval the sample's X is monotone: include a side
                    // face too if its X range intersects the box width.
                    let sx = (f64::from(x) - 8.0) * (2.0 / 13.0);
                    let sy = (f64::from(y) - 6.0) * (2.0 / 13.0);
                    let far = (0.5 / sy.abs()).min(3.5);
                    let left = (sx * 2.5).min(sx * far);
                    let right = (sx * 2.5).max(sx * far);
                    let hit = far >= 2.5 && left <= projected_x + 0.5 && right >= projected_x - 0.5;
                    let expected = if hit { [19, 41, 63, 255] } else { [0; 4] };
                    let at = ((y * w + x) * 4) as usize;
                    assert_eq!(&image[at..][..4], &expected, "frame {frame}, ({x},{y})");
                }
            }
        }
        let fractional = SceneTime::for_clip_frame(&placement, 6, 24).unwrap();
        let rounded = SceneTime::at_ms(fractional.rounded_ms());
        assert_eq!(rounded, SceneTime::at_ms(141));
        let at = ((6 * w + 9) * 4) as usize;
        assert_eq!(
            &render_scene_rgba_at(&scene, fractional, w, h, &cancel).unwrap()[at..][..4],
            &[0; 4]
        );
        assert_eq!(
            &render_scene_rgba_at(&scene, rounded, w, h, &cancel).unwrap()[at..][..4],
            &[19, 41, 63, 255]
        );

        // An opaque document retains the timed RGB function's output.
        scene.transparent_background = false;
        let rgb = render_scene_rgb_at(&scene, fractional, w, h, &cancel).unwrap();
        let rgba = render_scene_rgba_at(&scene, fractional, w, h, &cancel).unwrap();
        for (color, pixel) in rgb.chunks_exact(3).zip(rgba.chunks_exact(4)) {
            assert_eq!(pixel[..3], *color);
            assert_eq!(pixel[3], 255);
        }
    }

    #[test]
    fn prepared_rgba_authorizes_only_the_borrowed_authored_scene() {
        let cancel = AtomicBool::new(false);
        let scene = animated_scene();
        let other = scene.clone(); // Even another equivalent allocation is not the job source.
        let time = SceneTime::at_us(140_667);
        let cache = SceneFrameCache::new_for_rgba(&scene, &cancel).unwrap();
        assert_eq!(
            cache.render_rgba_at(&scene, time, 17, 13, &cancel).unwrap(),
            render_scene_rgba_at(&scene, time, 17, 13, &cancel).unwrap()
        );
        let error = cache
            .render_rgba_at(&other, time, 17, 13, &cancel)
            .unwrap_err();
        assert!(error.to_string().contains("authored document"), "{error:#}");
        let legacy = SceneFrameCache::new(&scene, &cancel).unwrap();
        assert!(legacy
            .render_rgba_at(&scene, time, 17, 13, &cancel)
            .is_err());
        cancel.store(true, Ordering::Relaxed);
        let error = cache
            .render_rgba_at(&scene, time, 17, 13, &cancel)
            .unwrap_err();
        assert!(error.to_string().contains("canceled"), "{error:#}");
    }

    #[test]
    fn static_same_limits_and_authored_errors_before_sampling() {
        let cancel = AtomicBool::new(false);
        let mut scene = animated_scene();
        let time = SceneTime::at_ms(100);
        for (w, h) in [(0, 7), (7, 0), (3_841, 1), (3_000, 3_000)] {
            let error = render_scene_rgba_at(&scene, time, w, h, &cancel).unwrap_err();
            assert!(error.to_string().contains("3D scene canvas"), "{error:#}");
        }
        let error =
            render_scene_rgba_at(&scene, SceneTime::at_ms(301), 17, 13, &cancel).unwrap_err();
        assert!(error.to_string().contains("source duration"), "{error:#}");
        cancel.store(true, Ordering::Relaxed);
        let error = render_scene_rgba_at(&scene, time, 17, 13, &cancel).unwrap_err();
        assert!(error.to_string().contains("canceled"), "{error:#}");
        cancel.store(false, Ordering::Relaxed);

        let animation = std::mem::take(&mut scene.animation);
        let (_, instance) = scene
            .insert_mesh(
                SceneMesh {
                    positions: vec![[-1.0, -0.75, 0.0], [1.0, -0.75, 0.0], [0.0, 1.0, 0.0]],
                    triangles: vec![MeshTriangle {
                        indices: [0, 1, 2],
                        color: [0, 181, 39],
                        double_sided: true,
                    }],
                },
                "Dormant mesh",
            )
            .unwrap();
        scene.objects.retain(|object| object.id != instance);
        let at_end = SceneTime::at_ms(scene.duration_ms);
        assert_eq!(
            render_scene_rgba_at(&scene, at_end, 17, 13, &cancel).unwrap(),
            render_scene_rgba(&scene, 17, 13, &cancel).unwrap()
        );
        scene.animation = animation;
        let error = render_scene_rgba_at(&scene, time, 17, 13, &cancel).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("invalid animated transparent 3D scene"),
            "{error:#}"
        );
        scene.mesh_assets.clear();
        // Both keys are in the future at the requested time. The pose at
        // that time from malformed duplicate keys could still be valid.
        scene.animation.camera[1].ms = scene.animation.camera[0].ms;
        let error = render_scene_rgba_at(&scene, time, 17, 13, &cancel).unwrap_err();
        assert!(
            format!("{error:#}").contains("strictly increasing"),
            "{error:#}"
        );
    }
}
