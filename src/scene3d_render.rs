//! Deterministic CPU renderer for the scene source. Each pixel casts a
//! perspective ray into actual transformed 3D geometry. No textures, network
//! resources, external programs, GPU or screen-space sprite fallback.

use crate::scene3d::{SceneCamera, SceneDocument, ScenePrimitive, SceneTransform};
use crate::scene3d_motion::ProjectedRigAxes;
use crate::scene_material::{SceneBaseColor, SceneMaterial, MAX_SCENE_MATERIALS};
use crate::scene_mesh::{SceneMesh, SceneMeshId, MAX_MESH_TRIANGLES};
use anyhow::{ensure, Context, Result};
use std::collections::BTreeMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[path = "scene_mesh_render.rs"]
mod mesh;

pub const MAX_SCENE_RENDER_DIMENSION: u32 = 3_840;
pub const MAX_SCENE_RENDER_PIXELS: u64 = 3_840 * 2_160;
const MAX_MESH_RASTER_WORK: u128 = 96_000_000;
const NEAR: f64 = 1.0e-5;
const VERTICAL_EPSILON2: f64 = 1.0e-12;

#[derive(Clone, Copy)]
struct V([f64; 3]);

impl V {
    const X: Self = Self([1.0, 0.0, 0.0]);
    const Y: Self = Self([0.0, 1.0, 0.0]);
    const Z: Self = Self([0.0, 0.0, 1.0]);

    #[inline]
    fn add(self, b: Self) -> Self {
        Self([self.0[0] + b.0[0], self.0[1] + b.0[1], self.0[2] + b.0[2]])
    }
    #[inline]
    fn sub(self, b: Self) -> Self {
        Self([self.0[0] - b.0[0], self.0[1] - b.0[1], self.0[2] - b.0[2]])
    }
    #[inline]
    fn mul(self, s: f64) -> Self {
        Self([self.0[0] * s, self.0[1] * s, self.0[2] * s])
    }
    #[inline]
    fn hadamard(self, b: Self) -> Self {
        Self([self.0[0] * b.0[0], self.0[1] * b.0[1], self.0[2] * b.0[2]])
    }
    #[inline]
    fn dot(self, b: Self) -> f64 {
        self.0[0] * b.0[0] + self.0[1] * b.0[1] + self.0[2] * b.0[2]
    }
    #[inline]
    fn cross(self, b: Self) -> Self {
        let [x, y, z] = self.0;
        let [a, b, c] = b.0;
        Self([y * c - z * b, z * a - x * c, x * b - y * a])
    }
    #[inline]
    fn unit(self) -> Self {
        self.mul(self.dot(self).sqrt().recip())
    }
    fn axis(axis: usize, sign: f64) -> Self {
        let mut v = [0.0; 3];
        v[axis] = sign;
        Self(v)
    }
}

impl From<[f32; 3]> for V {
    fn from(values: [f32; 3]) -> Self {
        Self(values.map(f64::from))
    }
}

/// Columns of the active right-handed rotation. For local column points
/// rotate X, then Y, then Z: R = Rz × Ry × Rx.
#[derive(Clone, Copy)]
struct Rotation([V; 3]);

impl Rotation {
    fn xyz(deg: [f32; 3]) -> Self {
        let [(sx, cx), (sy, cy), (sz, cz)] = deg.map(|axis| f64::from(axis).to_radians().sin_cos());
        Self([
            V([cz * cy, sz * cy, -sy]),
            V([cz * sy * sx - sz * cx, sz * sy * sx + cz * cx, cy * sx]),
            V([cz * sy * cx + sz * sx, sz * sy * cx - cz * sx, cy * cx]),
        ])
    }
    #[inline]
    fn apply(self, v: V) -> V {
        self.0[0]
            .mul(v.0[0])
            .add(self.0[1].mul(v.0[1]))
            .add(self.0[2].mul(v.0[2]))
    }
    #[inline]
    fn transpose(self, v: V) -> V {
        V([self.0[0].dot(v), self.0[1].dot(v), self.0[2].dot(v)])
    }
}

#[derive(Clone, Copy)]
enum Primitive<'a> {
    Cube,
    Sphere,
    Plane,
    Mesh(&'a mesh::Bvh),
}

struct Camera {
    origin: V,
    forward: V,
    right: V,
    up: V,
    half_w: f64,
    half_h: f64,
}

impl Camera {
    fn from_camera(camera: SceneCamera, width: u32, height: u32) -> Self {
        let origin = V::from(camera.position);
        let forward = V::from(camera.target).sub(origin).unit();
        let sideways = forward.cross(V::Y);
        // World +Y defines the horizon, with a deterministic world +Z
        // reference for an overhead/underneath view at the Y pole.
        let right = if sideways.dot(sideways) < VERTICAL_EPSILON2 {
            forward.cross(V::Z).unit()
        } else {
            sideways.unit()
        };
        let up = right.cross(forward).unit();
        let half_h = (f64::from(camera.fov_y_degrees).to_radians() * 0.5).tan();
        let half_w = half_h * f64::from(width) / f64::from(height);
        Self {
            origin,
            forward,
            right,
            up,
            half_w,
            half_h,
        }
    }

    /// Conservative screen bound of enclosing local box. If the box
    /// crosses the near plane its projection could be unbounded, so fall
    /// back to the full viewport instead of clipping visible geometry.
    fn rect(
        &self,
        kind: Primitive<'_>,
        center: V,
        rotation: Rotation,
        scale: V,
        width: u32,
        height: u32,
    ) -> Option<Rect> {
        let (cols, rows, depths, row_count) = match kind {
            Primitive::Mesh(bvh) => {
                let mesh::Bounds { lo, hi } = bvh.bounds();
                (
                    [lo.0[0], hi.0[0]],
                    [lo.0[1], hi.0[1]],
                    [lo.0[2], hi.0[2]],
                    2,
                )
            }
            Primitive::Plane => ([-0.5, 0.5], [0.0, 0.0], [-0.5, 0.5], 1),
            _ => ([-0.5, 0.5], [-0.5, 0.5], [-0.5, 0.5], 2),
        };
        let mut x0 = f64::INFINITY;
        let mut y0 = f64::INFINITY;
        let mut x1 = f64::NEG_INFINITY;
        let mut y1 = f64::NEG_INFINITY;
        let mut behind = false;
        let mut front = false;
        for x in cols {
            for y in rows[..row_count].iter().copied() {
                for z in depths {
                    let p = center
                        .add(rotation.apply(V([x, y, z]).hadamard(scale)))
                        .sub(self.origin);
                    let depth = p.dot(self.forward);
                    if depth <= NEAR {
                        behind = true;
                        continue;
                    }
                    front = true;
                    // Output pixel sample coordinates, top-left origin.
                    let sx = (1.0 + p.dot(self.right) / (depth * self.half_w))
                        * (f64::from(width) * 0.5)
                        - 0.5;
                    let sy = (1.0 - p.dot(self.up) / (depth * self.half_h))
                        * (f64::from(height) * 0.5)
                        - 0.5;
                    x0 = x0.min(sx);
                    y0 = y0.min(sy);
                    x1 = x1.max(sx);
                    y1 = y1.max(sy);
                }
            }
        }
        if !front {
            return None;
        }
        if behind {
            return Some(Rect {
                x0: 0,
                x_end: width,
                y0: 0,
                y_end: height,
            });
        }
        let lo = |p: f64, bound: u32| (p.floor() - 1.0).clamp(0.0, f64::from(bound)) as u32;
        let hi = |p: f64, bound: u32| (p.ceil() + 2.0).clamp(0.0, f64::from(bound)) as u32;
        let rect = Rect {
            x0: lo(x0, width),
            x_end: hi(x1, width),
            y0: lo(y0, height),
            y_end: hi(y1, height),
        };
        (rect.x0 < rect.x_end && rect.y0 < rect.y_end).then_some(rect)
    }
}

struct Rect {
    x0: u32,
    x_end: u32,
    y0: u32,
    y_end: u32,
}

/// Lightweight view of an immutable authored texture. Gain is linear RGB
/// channel scaling before the existing encoded tint and diffuse palette;
/// its only transcendental work is one bounded table per asset per raster.
struct PreparedTexture<'a> {
    base: &'a SceneBaseColor,
    gain: Option<[u8; 256]>,
}

impl<'a> PreparedTexture<'a> {
    fn new(material: &'a SceneMaterial) -> Self {
        Self {
            base: material.base_color.as_ref(),
            gain: (material.gain_percent != 100).then(|| gain_lut(material.gain_percent)),
        }
    }

    #[inline]
    fn sample(&self, uv: mesh::UvHit) -> [u8; 3] {
        let face = self.base.triangle_uv[uv.face];
        let axis = |k: usize, size: u16| {
            let [a, b, c] = face.map(|point| f64::from(point[k]));
            let coord = if a == b && b == c {
                a // Preserve exact constant UVs, including texel boundaries.
            } else {
                (uv.edges[0] * a + uv.edges[1] * b + uv.edges[2] * c) / uv.determinant
            };
            let size = usize::from(size); // Positive, validated dimensions.
            ((coord.clamp(0.0, 1.0) * size as f64).floor() as usize).min(size - 1)
        };
        let x = axis(0, self.base.width);
        let y = axis(1, self.base.height);
        let start = 3 * (y * usize::from(self.base.width) + x);
        let rgb = [
            self.base.rgb[start],
            self.base.rgb[start + 1],
            self.base.rgb[start + 2],
        ];
        self.gain
            .as_ref()
            .map_or(rgb, |lut| rgb.map(|channel| lut[channel as usize]))
    }
}

fn gain_lut(percent: u16) -> [u8; 256] {
    let factor = f64::from(percent) / 100.0;
    std::array::from_fn(|value| {
        let encoded = value as f64 / 255.0;
        let linear = if encoded <= 0.04045 {
            encoded / 12.92
        } else {
            ((encoded + 0.055) / 1.055).powf(2.4)
        };
        let lifted = (linear * factor).min(1.0);
        let encoded = if lifted <= 0.0031308 {
            lifted * 12.92
        } else {
            1.055 * lifted.powf(1.0 / 2.4) - 0.055
        };
        (encoded * 255.0).round().clamp(0.0, 255.0) as u8
    })
}

struct Object<'a> {
    shape: Primitive<'a>,
    texture: Option<&'a PreparedTexture<'a>>,
    rect: Rect,
    local_origin: V,
    dir_base: V,
    dir_x: V,
    dir_y: V,
    rotation: Rotation,
    inverse_scale: V,
    color: [u8; 3],
}

impl Object<'_> {
    fn hit(
        &self,
        local_ray: V,
        incumbent: f64,
        budget: &mut mesh::Budget<'_>,
        uv: &mut mesh::UvHit,
    ) -> Result<Option<Hit>> {
        Ok(match self.shape {
            Primitive::Cube => cube(self.local_origin, local_ray),
            Primitive::Sphere => sphere(self.local_origin, local_ray),
            Primitive::Plane => plane(self.local_origin, local_ray),
            Primitive::Mesh(bvh) if self.texture.is_some() => {
                bvh.hit_textured(self.local_origin, local_ray, incumbent, budget, uv)?
            }
            Primitive::Mesh(bvh) => bvh.hit(self.local_origin, local_ray, incumbent, budget)?,
        })
    }

    fn shade(&self, hit: Hit, uv: mesh::UvHit, light: V, ambient: f64, intensity: f64) -> [u8; 3] {
        // Orthogonal rotation plus inverse axis scales is A^{-T}, for
        // A=R*diag(scale). Ordinary forward transform of the normal would
        // be wrong for stretched/flattened spheres and other geometry.
        let normal = self
            .rotation
            .apply(hit.normal.hadamard(self.inverse_scale))
            .unit();
        let multiplier = ambient + intensity * normal.dot(light).clamp(0.0, 1.0);
        let quantize = |c: f64| (c * multiplier).round().clamp(0.0, 255.0) as u8;
        // Interpolate/sample only the final visible face. An untextured
        // instance never reads barycentric scratch or applies a gain LUT.
        let material = self
            .texture
            .map(|texture| texture.sample(uv))
            .or(hit.material);
        match material {
            None => self.color.map(|c| quantize(f64::from(c))),
            Some(material) => std::array::from_fn(|i| {
                quantize(f64::from(material[i]) * f64::from(self.color[i]) / 255.0)
            }),
        }
    }
}

#[derive(Clone, Copy)]
struct Hit {
    depth: f64,
    normal: V,
    material: Option<[u8; 3]>,
}

fn cube(origin: V, ray: V) -> Option<Hit> {
    let (mut front, mut back) = (f64::NEG_INFINITY, f64::INFINITY);
    let mut front_face = V::X;
    let mut back_face = V::X;
    for axis in 0..3 {
        let start = origin.0[axis];
        let speed = ray.0[axis];
        if speed == 0.0 {
            if !(-0.5..=0.5).contains(&start) {
                return None;
            }
            continue;
        }
        let first = (-0.5 - start) / speed;
        let last = (0.5 - start) / speed;
        let (first, last, sign) = if speed > 0.0 {
            (first, last, -1.0)
        } else {
            (last, first, 1.0)
        };
        // At an exact edge/corner use the earlier XYZ face.
        if first > front {
            front = first;
            front_face = V::axis(axis, sign);
        }
        if last < back {
            back = last;
            back_face = V::axis(axis, -sign);
        }
        if front > back {
            return None;
        }
    }
    if front >= NEAR {
        Some(Hit {
            depth: front,
            normal: front_face,
            material: None,
        })
    } else if back >= NEAR {
        // The camera is inside a closed box or the entry is clipped.
        Some(Hit {
            depth: back,
            normal: back_face,
            material: None,
        })
    } else {
        None
    }
}

fn sphere(origin: V, ray: V) -> Option<Hit> {
    let a = ray.dot(ray);
    let b = origin.dot(ray);
    let c = origin.dot(origin) - 0.25;
    let disc = b * b - a * c;
    if disc < 0.0 {
        return None;
    }
    // Numerically stable quadratic roots, also when starting inside.
    let q = -b - disc.sqrt().copysign(b);
    let (first, last) = if q == 0.0 {
        let t = -b / a;
        (t, t)
    } else {
        (q / a, c / q)
    };
    let near = first.min(last);
    let far = first.max(last);
    let depth = if near >= NEAR {
        near
    } else if far >= NEAR {
        far
    } else {
        return None;
    };
    Some(Hit {
        depth,
        normal: origin.add(ray.mul(depth)),
        material: None,
    })
}

fn plane(origin: V, ray: V) -> Option<Hit> {
    let signed = ray.0[1];
    if signed == 0.0 {
        return None;
    }
    let depth = -origin.0[1] / signed;
    if depth < NEAR {
        return None;
    }
    let p = origin.add(ray.mul(depth));
    if (-0.5..=0.5).contains(&p.0[0]) && (-0.5..=0.5).contains(&p.0[2]) {
        // An unobstructed plane is two-sided. Light each displayed side
        // with its own face normal, not with an absolute dot product.
        Some(Hit {
            depth,
            normal: if signed < 0.0 { V::Y } else { V::Y.mul(-1.0) },
            material: None,
        })
    } else {
        None
    }
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Scene rendering canceled");
    Ok(())
}

/// A deliberately conservative per-raster admission *estimate*:
/// full canvas area per instance times log-depth/leaf-work allowance.
/// The true mesh ray visits are separately capped inside the rasterizer.
/// The compositor can sum this estimate over static rasters (once per
/// asset) and motion frames before opening a source or creating a stage.
pub(crate) fn mesh_render_work(doc: &SceneDocument, width: u32, height: u32) -> Result<u128> {
    let area = u128::from(width) * u128::from(height);
    let mut total = 0u128;
    for object in &doc.objects {
        let ScenePrimitive::Mesh(id) = object.primitive else {
            continue;
        };
        let asset = doc
            .mesh_assets
            .get(&id)
            .context("Scene refers to an unknown 3D mesh")?;
        let faces = asset.triangles.len();
        ensure!(
            (1..=MAX_MESH_TRIANGLES).contains(&faces),
            "Invalid triangle count in scene mesh"
        );
        let leaves = faces.div_ceil(4);
        let levels = usize::BITS - (leaves - 1).leading_zeros();
        let weight = 1u128 + 2 * u128::from(levels) + faces.min(4) as u128;
        total = total
            .checked_add(area * weight)
            .context("3D mesh work overflows")?;
        ensure!(
            total <= MAX_MESH_RASTER_WORK,
            "3D mesh work exceeds 96 million weighted visits per raster; simplify the scene or lower the canvas"
        );
    }
    Ok(total)
}

/// Immutable reusable acceleration keyed by the actual reference counted
/// asset, not a document ID/revision that can be reused after undo/branch.
#[derive(Default)]
pub(crate) struct PreparedSceneMeshes {
    assets: BTreeMap<SceneMeshId, (Arc<SceneMesh>, Arc<mesh::Bvh>)>,
}

impl PreparedSceneMeshes {
    pub(crate) fn new(doc: &SceneDocument, cancel: &AtomicBool) -> Result<Self> {
        check_cancel(cancel)?;
        require_evaluated(doc)?;
        doc.validate()
            .context("Cannot prepare an invalid 3D scene")?;
        Self::from_validated(doc, cancel, None, false)
    }

    /// Build only source meshes that need no skin, never raw rig inputs.
    pub(crate) fn new_unrigged_source(doc: &SceneDocument, cancel: &AtomicBool) -> Result<Self> {
        check_cancel(cancel)?;
        // The immutable job snapshot has already passed Timeline validation.
        // Verify the used plain meshes again without solving any stored rig
        // as a side effect of validating an entire source document here.
        ensure!(
            doc.objects.len() <= crate::scene3d::MAX_SCENE_OBJECTS,
            "Too many 3D scene objects"
        );
        Self::from_validated(doc, cancel, None, true)
    }

    pub(crate) fn add_bind_mesh(
        &mut self,
        id: SceneMeshId,
        asset: &Arc<SceneMesh>,
        cancel: &AtomicBool,
    ) -> Result<()> {
        ensure!(
            !self.assets.contains_key(&id),
            "Duplicate prepared bind mesh"
        );
        let bvh = Arc::new(mesh::Bvh::new(asset, cancel)?);
        self.assets.insert(id, (Arc::clone(asset), bvh));
        Ok(())
    }

    fn from_validated(
        doc: &SceneDocument,
        cancel: &AtomicBool,
        reusable: Option<&Self>,
        skip_raw_rigs: bool,
    ) -> Result<Self> {
        let mut prepared = Self::default();
        for object in &doc.objects {
            let ScenePrimitive::Mesh(id) = object.primitive else {
                continue;
            };
            if doc.mesh_rigs.contains_key(&id) {
                ensure!(
                    skip_raw_rigs,
                    "Cannot build a raster for an unevaluated 3D rig"
                );
                continue;
            }
            if let std::collections::btree_map::Entry::Vacant(slot) = prepared.assets.entry(id) {
                let asset = doc
                    .mesh_assets
                    .get(&id)
                    .context("Missing 3D mesh in prepared scene")?;
                if skip_raw_rigs {
                    asset
                        .validate()
                        .context("Cannot prepare an invalid unrigged mesh")?;
                }
                let bvh = if let Some((_, bvh)) = reusable
                    .and_then(|cache| cache.assets.get(&id))
                    .filter(|(cached_asset, _)| Arc::ptr_eq(cached_asset, asset))
                {
                    Arc::clone(bvh)
                } else {
                    Arc::new(mesh::Bvh::new(asset, cancel)?)
                };
                slot.insert((Arc::clone(asset), bvh));
            }
        }
        Ok(prepared)
    }

    fn mesh_for(&self, doc: &SceneDocument, id: SceneMeshId) -> Result<&mesh::Bvh> {
        let (reference, bvh) = self.assets.get(&id).context("Missing prepared 3D mesh")?;
        ensure!(
            doc.mesh_assets
                .get(&id)
                .is_some_and(|asset| Arc::ptr_eq(reference, asset)),
            "3D mesh contents changed after preparation"
        );
        Ok(bvh.as_ref())
    }
}

/// Render one immutable SceneDocument to a tightly packed row-major RGB24
/// frame. Positive camera depth is tested in a common world space, even with
/// nonuniform scaling. Equal depths keep the first object in document order.
///
/// Geometry is centered in local coordinates: a side-1 cube, radius-0.5
/// sphere and finite 1×1 XZ plane with local +Y normal. Imported triangles
/// retain local coordinates, winding, per-face color and sidedness. Transforms apply
/// scale, active XYZ rotation and then world translation. Light.direction
/// points toward the light. The simple palette is Lambert plus ambient in
/// encoded RGB values, not a linear-light/material/shadow pipeline. Mesh
/// face RGB or its embedded nearest UV texel is multiplied by the object
/// tint (white = unchanged). Texture gain alone operates in linear RGB.
/// A rigged source document must first be sampled by
/// [crate::scene3d_motion::render_scene_rgb_at]; raw positions are never shown.
pub fn render_scene_rgb(
    doc: &SceneDocument,
    width: u32,
    height: u32,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    render_scene::<false>(doc, width, height, cancel)
}

/// Render one immutable SceneDocument into tightly packed straight RGBA8.
/// Alpha is object coverage: a nearest hit keeps its normal shaded RGB and
/// is opaque, even when its color matches the authored background. A miss
/// is [0, 0, 0, 0] only for an opted-in scene. No RGB frame is made first.
pub fn render_scene_rgba(
    doc: &SceneDocument,
    width: u32,
    height: u32,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    render_scene::<true>(doc, width, height, cancel)
}

fn render_scene<const RGBA: bool>(
    doc: &SceneDocument,
    width: u32,
    height: u32,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    // Opted-in scenes must pass validation as authored, with no pruning of
    // even dormant rigs that would otherwise hide an unsupported combination.
    if !doc.transparent_background && !doc.mesh_rigs.is_empty() {
        check_raster_canvas(width, height, cancel)?;
        require_evaluated(doc)?;
        // No referenced rigs remain, but this public entry can receive a
        // document with dormant resources. A small render-only snapshot
        // drops them without changing the retained authored document.
        let mut raster_doc = doc.clone();
        // Keep required validation even if a dormant source asset is
        // omitted from this render-only snapshot.
        ensure!(
            doc.mesh_materials.len() <= MAX_SCENE_MATERIALS,
            "Too many 3D materials"
        );
        for (id, material) in &doc.mesh_materials {
            if doc.mesh_rigs.contains_key(id) {
                material.validate_for(
                    doc.mesh_assets
                        .get(id)
                        .context("3D material is missing its source mesh")?,
                )?;
            }
        }
        raster_doc
            .mesh_materials
            .retain(|id, _| !doc.mesh_rigs.contains_key(id));
        raster_doc
            .mesh_assets
            .retain(|id, _| !doc.mesh_rigs.contains_key(id));
        raster_doc.mesh_rigs.clear();
        raster_doc.mesh_rig_offsets.clear();
        raster_doc.mesh_rig_rotations.clear();
        return render_scene::<RGBA>(&raster_doc, width, height, cancel);
    }
    check_frame(doc, width, height, cancel)?;
    let prepared = PreparedSceneMeshes::from_validated(doc, cancel, None, false)?;
    render_core::<RGBA>(doc, width, height, cancel, &prepared)
}

/// The playing S1 lane can reuse the same immutable BVH through every
/// evaluated pose. The standalone preview uses the same raster function.
pub(crate) fn render_scene_rgb_prepared(
    doc: &SceneDocument,
    width: u32,
    height: u32,
    cancel: &AtomicBool,
    prepared: &PreparedSceneMeshes,
) -> Result<Vec<u8>> {
    check_frame(doc, width, height, cancel)?;
    render_core::<false>(doc, width, height, cancel, prepared)
}

/// Build only the missing BVHs for this already sampled frame. Stable
/// unrigged and constant-bind assets reuse their exact Arc and BVH.
pub(crate) fn render_scene_rgb_reusing_prepared(
    doc: &SceneDocument,
    width: u32,
    height: u32,
    cancel: &AtomicBool,
    reusable: &PreparedSceneMeshes,
) -> Result<Vec<u8>> {
    check_frame(doc, width, height, cancel)?;
    let prepared = PreparedSceneMeshes::from_validated(doc, cancel, Some(reusable), false)?;
    render_core::<false>(doc, width, height, cancel, &prepared)
}

/// The same checked immutable acceleration path as prepared RGB, with
/// direct coverage output for an evaluated transparent pose.
pub(crate) fn render_scene_rgba_prepared(
    doc: &SceneDocument,
    width: u32,
    height: u32,
    cancel: &AtomicBool,
    prepared: &PreparedSceneMeshes,
) -> Result<Vec<u8>> {
    check_frame(doc, width, height, cancel)?;
    render_core::<true>(doc, width, height, cancel, prepared)
}

/// Reuse unchanged mesh Arcs; build only acceleration for changed posed
/// meshes. As for prepared RGB, material gain remains outside the BVH.
pub(crate) fn render_scene_rgba_reusing_prepared(
    doc: &SceneDocument,
    width: u32,
    height: u32,
    cancel: &AtomicBool,
    reusable: &PreparedSceneMeshes,
) -> Result<Vec<u8>> {
    check_frame(doc, width, height, cancel)?;
    let prepared = PreparedSceneMeshes::from_validated(doc, cancel, Some(reusable), false)?;
    render_core::<true>(doc, width, height, cancel, &prepared)
}

fn require_evaluated(doc: &SceneDocument) -> Result<()> {
    ensure!(
        doc.referenced_mesh_rigs().next().is_none(),
        "An instantiated rigged 3D scene must be evaluated before rasterizing; use the timed scene renderer"
    );
    Ok(())
}

pub(crate) fn check_raster_canvas(width: u32, height: u32, cancel: &AtomicBool) -> Result<()> {
    check_cancel(cancel)?;
    let pixels = u64::from(width) * u64::from(height);
    ensure!(
        width > 0 && height > 0 && width <= MAX_SCENE_RENDER_DIMENSION && height <= MAX_SCENE_RENDER_DIMENSION
            && pixels <= MAX_SCENE_RENDER_PIXELS,
        "3D scene canvas must fit {MAX_SCENE_RENDER_DIMENSION} pixels per axis and {MAX_SCENE_RENDER_PIXELS} total pixels"
    );
    Ok(())
}

fn check_frame(doc: &SceneDocument, width: u32, height: u32, cancel: &AtomicBool) -> Result<()> {
    check_raster_canvas(width, height, cancel)?;
    require_evaluated(doc)?;
    doc.validate()
        .context("Cannot render an invalid 3D scene")?;
    mesh_render_work(doc, width, height)?;
    Ok(())
}

/// Shares the real raster's camera basis and active XYZ instance
/// transform. Eye space is (right, up, forward depth).
struct EditorProjection {
    camera: Camera,
    center: V,
    rotation: Rotation,
    scale: V,
}

impl EditorProjection {
    fn new(
        camera: SceneCamera,
        transform: SceneTransform,
        width: u32,
        height: u32,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        check_raster_canvas(width, height, cancel)?;
        camera.validate()?;
        transform.validate()?;
        Ok(Self {
            camera: Camera::from_camera(camera, width, height),
            center: V::from(transform.translation),
            rotation: Rotation::xyz(transform.rotation_deg),
            scale: V::from(transform.scale),
        })
    }

    fn eye(&self, local: [f32; 3]) -> Result<V> {
        ensure!(
            local.iter().all(|n| n.is_finite()),
            "Non-finite 3D joint position"
        );
        let delta = self
            .center
            .add(self.rotation.apply(V::from(local).hadamard(self.scale)))
            .sub(self.camera.origin);
        Ok(V([
            delta.dot(self.camera.right),
            delta.dot(self.camera.up),
            delta.dot(self.camera.forward),
        ]))
    }

    fn uv(&self, V([x, y, depth]): V) -> [f64; 2] {
        [
            (1.0 + x / (depth * self.camera.half_w)) * 0.5,
            (1.0 - y / (depth * self.camera.half_h)) * 0.5,
        ]
    }

    fn visible(&self, eye: V) -> Option<[f32; 2]> {
        if eye.0[2] <= NEAR {
            return None;
        }
        let uv = self.uv(eye);
        uv.iter()
            .all(|&axis| (0.0..=1.0).contains(&axis))
            .then(|| uv.map(|axis| axis as f32))
    }

    fn planes(&self, V([x, y, depth]): V) -> [f64; 5] {
        let w = depth * self.camera.half_w;
        let h = depth * self.camera.half_h;
        [depth - NEAR, w + x, w - x, h + y, h - y]
    }

    // Frustum planes are linear in eye space; clipping the projected
    // endpoints instead would reverse an axis that crosses behind the eye.
    fn clipped_endpoint(&self, start: V, end: V) -> [f32; 2] {
        let mut t = 1.0_f64;
        for (start_distance, end_distance) in self.planes(start).into_iter().zip(self.planes(end)) {
            if end_distance < 0.0 {
                // start was already checked visible; clamp roundoff on boundary.
                let start_distance = start_distance.max(0.0);
                t = t.min(start_distance / (start_distance - end_distance));
            }
        }
        let mut clipped = start.add(end.sub(start).mul(t));
        clipped.0[2] = clipped.0[2].max(NEAR);
        self.uv(clipped).map(|axis| axis.clamp(0.0, 1.0) as f32)
    }
}

/// Editor-only point projection with the actual raster geometry.
pub(crate) fn project_object_point(
    camera: SceneCamera,
    transform: SceneTransform,
    local: [f32; 3],
    width: u32,
    height: u32,
    cancel: &AtomicBool,
) -> Result<Option<[f32; 2]>> {
    let projection = EditorProjection::new(camera, transform, width, height, cancel)?;
    Ok(projection.visible(projection.eye(local)?))
}

pub(crate) fn project_object_axes(
    camera: SceneCamera,
    transform: SceneTransform,
    (origin, endpoints): ([f32; 3], [[f32; 3]; 3]),
    width: u32,
    height: u32,
    cancel: &AtomicBool,
) -> Result<Option<ProjectedRigAxes>> {
    let projection = EditorProjection::new(camera, transform, width, height, cancel)?;
    let start = projection.eye(origin)?;
    let Some(center) = projection.visible(start) else {
        return Ok(None);
    };
    let mut visible = [None; 3];
    for (endpoint, result) in endpoints.into_iter().zip(&mut visible) {
        let uv = projection.clipped_endpoint(start, projection.eye(endpoint)?);
        if center != uv {
            *result = Some(uv);
        }
    }
    Ok(Some((center, visible)))
}

fn render_core<const RGBA: bool>(
    doc: &SceneDocument,
    width: u32,
    height: u32,
    cancel: &AtomicBool,
    prepared: &PreparedSceneMeshes,
) -> Result<Vec<u8>> {
    let pixels = u64::from(width) * u64::from(height);
    let camera = Camera::from_camera(doc.camera, width, height);
    let light = V::from(doc.light.direction).unit();
    let ambient = f64::from(doc.light.ambient);
    let intensity = f64::from(doc.light.intensity);
    // Geometry BVHs may be reused across frames. Never put material or a
    // gain LUT in them: the current immutable scene owns this frame's art.
    let mut textures = BTreeMap::new();
    if !doc.mesh_materials.is_empty() {
        for object in &doc.objects {
            if let ScenePrimitive::Mesh(id) = object.primitive {
                if let Some(material) = doc.mesh_materials.get(&id) {
                    textures
                        .entry(id)
                        .or_insert_with(|| PreparedTexture::new(material));
                }
            }
        }
    }
    let mut objects = Vec::with_capacity(doc.objects.len());
    for object in &doc.objects {
        check_cancel(cancel)?;
        let center = V::from(object.transform.translation);
        let scale = V::from(object.transform.scale);
        let inverse_scale = V(scale.0.map(f64::recip));
        let rotation = Rotation::xyz(object.transform.rotation_deg);
        let (shape, texture) = match object.primitive {
            ScenePrimitive::Cube => (Primitive::Cube, None),
            ScenePrimitive::Sphere => (Primitive::Sphere, None),
            ScenePrimitive::Plane => (Primitive::Plane, None),
            ScenePrimitive::Mesh(id) => (
                Primitive::Mesh(prepared.mesh_for(doc, id)?),
                textures.get(&id),
            ),
        };
        let Some(rect) = camera.rect(shape, center, rotation, scale, width, height) else {
            continue;
        };
        let inverse = |v| rotation.transpose(v).hadamard(inverse_scale);
        objects.push(Object {
            shape,
            texture,
            rect,
            local_origin: inverse(camera.origin.sub(center)),
            dir_base: inverse(camera.forward),
            dir_x: inverse(camera.right.mul(camera.half_w)),
            dir_y: inverse(camera.up.mul(camera.half_h)),
            rotation,
            inverse_scale,
            color: object.color,
        });
    }
    check_cancel(cancel)?;
    let channels = if RGBA { 4 } else { 3 };
    let bytes = usize::try_from(pixels)?
        .checked_mul(channels)
        .context("3D scene frame size overflows")?;
    let mut frame = Vec::new();
    frame
        .try_reserve_exact(bytes)
        .context("Not enough memory for the 3D scene frame")?;
    let [r, g, b] = doc.background;
    let miss = if RGBA && doc.transparent_background {
        [0, 0, 0, 0]
    } else {
        [r, g, b, 255]
    };
    let mut row = Vec::with_capacity(objects.len());
    let mut mesh_budget = mesh::Budget::new(cancel);
    let step_x = 2.0 / f64::from(width);
    let step_y = 2.0 / f64::from(height);
    for y in 0..height {
        check_cancel(cancel)?;
        row.clear();
        let v = 1.0 - (f64::from(y) + 0.5) * step_y;
        for object in &objects {
            if (object.rect.y0..object.rect.y_end).contains(&y) {
                row.push((object, object.dir_base.add(object.dir_y.mul(v))));
            }
        }
        for x in 0..width {
            // One row is already bounded, but a very wide/complex one
            // should also give a responsive cooperative cancellation.
            if x % 128 == 0 {
                check_cancel(cancel)?;
            }
            let u = (f64::from(x) + 0.5) * step_x - 1.0;
            let mut nearest: Option<(&Object<'_>, Hit)> = None;
            let mut nearest_uv = mesh::UvHit::default();
            let mut candidate_uv = mesh::UvHit::default();
            for &(object, local_row) in &row {
                if !(object.rect.x0..object.rect.x_end).contains(&x) {
                    continue;
                }
                let local_ray = local_row.add(object.dir_x.mul(u));
                let incumbent = nearest.map_or(f64::INFINITY, |(_, best)| best.depth);
                if let Some(hit) =
                    object.hit(local_ray, incumbent, &mut mesh_budget, &mut candidate_uv)?
                {
                    if hit.depth.is_finite()
                        && nearest.is_none_or(|(_, best)| {
                            hit.depth
                                < best.depth
                                    - 1.0e-9 * hit.depth.abs().max(best.depth.abs()).max(1.0)
                        })
                    {
                        nearest = Some((object, hit));
                        if object.texture.is_some() {
                            nearest_uv = candidate_uv;
                        }
                    }
                }
            }
            let pixel = if let Some((object, hit)) = nearest {
                let [r, g, b] = object.shade(hit, nearest_uv, light, ambient, intensity);
                [r, g, b, 255]
            } else {
                miss
            };
            frame.extend_from_slice(&pixel[..channels]);
        }
    }
    check_cancel(cancel)?;
    Ok(frame)
}

#[cfg(test)]
mod prepared_tests {
    use super::*;
    use crate::{
        scene3d::{SceneId, SceneObject, SceneTransform},
        scene_mesh::MeshTriangle,
    };

    #[test]
    fn pose_clones_reuse_bvh_but_replaced_geometry_under_same_id_is_stale() {
        let cancel = AtomicBool::new(false);
        let mut scene = SceneDocument::new(SceneId(1), "Captured mesh".into());
        let id = SceneMeshId(1);
        scene.objects = vec![SceneObject {
            id: 1,
            name: "Shared mesh".into(),
            primitive: ScenePrimitive::Mesh(id),
            transform: SceneTransform::default(),
            color: [255; 3],
        }];
        scene.mesh_assets.insert(
            id,
            Arc::new(SceneMesh {
                positions: vec![[-1.0, -0.5, 0.0], [1.0, -0.5, 0.0], [0.0, 1.0, 0.0]],
                triangles: vec![MeshTriangle {
                    indices: [0, 1, 2],
                    color: [234, 57, 51],
                    double_sided: true,
                }],
            }),
        );
        let prepared = PreparedSceneMeshes::new(&scene, &cancel).unwrap();
        let mut pose = scene.clone();
        pose.objects[0].transform.translation[0] += 0.25;
        assert_eq!(
            render_scene_rgb_prepared(&pose, 76, 44, &cancel, &prepared).unwrap(),
            render_scene_rgb(&pose, 76, 44, &cancel).unwrap()
        );
        // Reusing the geometry must NOT reuse an earlier material or gain.
        // Keep the exact same mesh Arc and cached BVH while swapping only
        // the immutable presentation for the current snapshot.
        let texture = Arc::new(SceneBaseColor {
            width: 1,
            height: 1,
            rgb: vec![64, 128, 192],
            triangle_uv: vec![[[0.0, 0.0]; 3]],
        });
        let mut last_frame = render_scene_rgb_prepared(&pose, 76, 44, &cancel, &prepared).unwrap();
        for gain_percent in [100, 200, 50] {
            pose.mesh_materials.insert(
                id,
                Arc::new(SceneMaterial {
                    base_color: Arc::clone(&texture),
                    gain_percent,
                }),
            );
            let frame = render_scene_rgb_prepared(&pose, 76, 44, &cancel, &prepared).unwrap();
            assert_ne!(frame, last_frame);
            assert_eq!(frame, render_scene_rgb(&pose, 76, 44, &cancel).unwrap());
            last_frame = frame;
        }
        let legacy = render_scene_rgb_prepared(&scene, 76, 44, &cancel, &prepared).unwrap();
        assert_eq!(legacy, render_scene_rgb(&scene, 76, 44, &cancel).unwrap());
        assert_ne!(legacy, last_frame);
        Arc::make_mut(pose.mesh_assets.get_mut(&id).unwrap()).triangles[0].color = [11, 33, 78];
        assert!(render_scene_rgb_prepared(&pose, 76, 44, &cancel, &prepared)
            .unwrap_err()
            .to_string()
            .contains("changed after preparation"));
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::{
        scene3d::{SceneLight, SceneObject},
        scene_mesh::MeshTriangle,
    };

    fn axial_scene() -> SceneDocument {
        let mut scene = SceneDocument::default();
        scene.camera = SceneCamera {
            position: [0.0, 0.0, 3.0],
            target: [0.0; 3],
            fov_y_degrees: 90.0,
        };
        scene.light = SceneLight {
            direction: [0.0, 0.0, 1.0],
            intensity: 0.0,
            ambient: 0.5,
        };
        scene.background = [57, 88, 111];
        scene.objects.clear();
        scene
    }

    #[test]
    fn coverage_is_nearest_geometry_not_a_background_color_key() {
        let cancel = AtomicBool::new(false);
        let mut scene = axial_scene();
        scene.objects = vec![
            SceneObject {
                id: 1,
                name: "Rear cube".into(),
                primitive: ScenePrimitive::Cube,
                transform: SceneTransform {
                    scale: [2.0, 2.0, 1.0],
                    ..Default::default()
                },
                color: [0; 3],
            },
            SceneObject {
                id: 2,
                name: "Front cube".into(),
                primitive: ScenePrimitive::Cube,
                transform: SceneTransform {
                    translation: [0.0, 0.0, 0.5],
                    ..Default::default()
                },
                color: [114, 176, 222], // Exact equality only AFTER diffuse shading.
            },
        ];
        let (w, h) = (17, 13);
        let rgb = render_scene_rgb(&scene, w, h, &cancel).unwrap();
        let opaque = render_scene_rgba(&scene, w, h, &cancel).unwrap();
        scene.transparent_background = true;
        let covered = render_scene_rgba(&scene, w, h, &cancel).unwrap();
        assert_eq!(covered.len(), (w * h * 4) as usize);
        assert_eq!(opaque.len(), covered.len());
        assert_eq!(rgb.len(), (w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                // In this axial camera, screen rays meet the front faces
                // at world depth 2 (side-1 near) and 2.5 (side-2 far).
                // At 90deg vertical FoV, one pixel projects to 2*depth/h
                // world units; a centered pixel hits iff its center is
                // within the corresponding half-side on BOTH axes.
                let dx = x.abs_diff(w / 2);
                let dy = y.abs_diff(h / 2);
                let (r, g, b, a) = if dx <= 1 && dy <= 1 {
                    (57, 88, 111, 255)
                } else if dx <= 2 && dy <= 2 {
                    (0, 0, 0, 255)
                } else {
                    (0, 0, 0, 0)
                };
                let expected_rgb = if a == 255 {
                    [r, g, b]
                } else {
                    scene.background
                };
                let i = (y * w + x) as usize;
                assert_eq!(&covered[i * 4..][..4], &[r, g, b, a], "ray {x},{y}");
                assert_eq!(&rgb[i * 3..][..3], &expected_rgb, "ray {x},{y}");
                assert_eq!(&opaque[i * 4..][..3], &expected_rgb, "ray {x},{y}");
                assert_eq!(opaque[i * 4 + 3], 255, "ray {x},{y}");
            }
        }
        // RGB callers still use the authored RGB background, not alpha.
        assert_eq!(render_scene_rgb(&scene, w, h, &cancel).unwrap(), rgb);
    }

    #[test]
    fn empty_scene_and_checked_dimensions_and_cancel() {
        let cancel = AtomicBool::new(false);
        let mut scene = axial_scene();
        assert_eq!(
            render_scene_rgba(&scene, 1, 1, &cancel).unwrap(),
            [57, 88, 111, 255]
        );
        scene.transparent_background = true;
        assert_eq!(render_scene_rgba(&scene, 1, 2, &cancel).unwrap(), [0; 8]);
        for (w, h) in [
            (0, 1),
            (1, 0),
            (3_841, 1),
            (3_000, 3_000),
            (u32::MAX, u32::MAX),
        ] {
            let error = render_scene_rgba(&scene, w, h, &cancel).unwrap_err();
            assert!(error.to_string().contains("3D scene canvas"), "{error:#}");
        }
        cancel.store(true, Ordering::Relaxed);
        let error = render_scene_rgba(&scene, 17, 13, &cancel).unwrap_err();
        assert!(error.to_string().contains("canceled"), "{error:#}");
        cancel.store(false, Ordering::Relaxed);
        scene.camera.target[0] = f32::NAN;
        let error = render_scene_rgba(&scene, 17, 13, &cancel).unwrap_err();
        assert!(error.to_string().contains("invalid 3D scene"), "{error:#}");
    }

    #[test]
    fn textured_unrigged_hit_keeps_opaque_nearest_face_color() {
        let cancel = AtomicBool::new(false);
        let mut scene = axial_scene();
        let (id, _) = scene
            .insert_mesh(
                SceneMesh {
                    positions: vec![[-1.0, -0.75, 0.0], [1.0, -0.75, 0.0], [0.0, 1.0, 0.0]],
                    triangles: vec![MeshTriangle {
                        indices: [0, 1, 2],
                        color: [255; 3],
                        double_sided: true,
                    }],
                },
                "Tagged triangle",
            )
            .unwrap();
        scene.mesh_materials.insert(
            id,
            Arc::new(SceneMaterial {
                base_color: Arc::new(SceneBaseColor {
                    width: 2,
                    height: 1,
                    rgb: vec![255, 0, 0, 14, 28, 196],
                    triangle_uv: vec![[[0.75, 0.0]; 3]],
                }),
                gain_percent: 100,
            }),
        );
        let rgb = render_scene_rgb(&scene, 17, 13, &cancel).unwrap();
        scene.transparent_background = true;
        let rgba = render_scene_rgba(&scene, 17, 13, &cancel).unwrap();
        let center = 6 * 17 + 8;
        assert_eq!(&rgba[center * 4..][..4], &[7, 14, 98, 255]);
        assert_eq!(&rgba[..4], &[0; 4]);
        for (opaque, with_alpha) in rgb.chunks_exact(3).zip(rgba.chunks_exact(4)) {
            if with_alpha[3] == 255 {
                assert_eq!(opaque, &with_alpha[..3]);
            } else {
                assert_eq!(with_alpha, &[0; 4]);
                assert_eq!(opaque, &scene.background);
            }
        }
    }
}
