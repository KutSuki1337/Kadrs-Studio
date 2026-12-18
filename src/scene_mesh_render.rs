//! Mesh-local median BVH. Immutable vertex data is built once per used
//! asset per prepared scene, not per ray or per instance.

use super::{check_cancel, Hit, NEAR, V};
use crate::scene_mesh::{SceneMesh, MAX_MESH_TRIANGLES};
use anyhow::{ensure, Context, Result};
use std::sync::atomic::AtomicBool;

const LEAF: usize = 4;
const MAX_TREE_DEPTH: usize = 32;
// Hard bound on the actual BVH calls/face tests in one frame, separate
// from the cheap preflight estimate. Pathological overlapping geometry can
// consume more visits than a balanced tree's typical closest-hit search.
const MAX_VISITS_PER_FRAME: u64 = 96_000_000;

#[derive(Clone, Copy)]
pub(super) struct Bounds {
    pub(super) lo: V,
    pub(super) hi: V,
}

impl Bounds {
    fn face(vertices: [V; 3]) -> Self {
        let lo = V(std::array::from_fn(|axis| {
            vertices[0].0[axis]
                .min(vertices[1].0[axis])
                .min(vertices[2].0[axis])
        }));
        let hi = V(std::array::from_fn(|axis| {
            vertices[0].0[axis]
                .max(vertices[1].0[axis])
                .max(vertices[2].0[axis])
        }));
        Self { lo, hi }
    }

    fn extend(self, other: Self) -> Self {
        Self {
            lo: V(std::array::from_fn(|axis| {
                self.lo.0[axis].min(other.lo.0[axis])
            })),
            hi: V(std::array::from_fn(|axis| {
                self.hi.0[axis].max(other.hi.0[axis])
            })),
        }
    }

    #[inline]
    fn entry(self, ray: &Ray, max_depth: f64) -> Option<f64> {
        let mut enter = NEAR;
        let mut exit = max_depth;
        for axis in 0..3 {
            let from = ray.origin.0[axis];
            let lo = self.lo.0[axis];
            let hi = self.hi.0[axis];
            // Inclusive slabs plus a tiny round-off margin in asset units:
            // a ray landing exactly on a shared edge must reach both leaves.
            let margin = 1.0e-12 * lo.abs().max(hi.abs()).max(1.0);
            let low = lo - margin;
            let high = hi + margin;
            if ray.direction.0[axis] == 0.0 {
                if from < low || from > high {
                    return None;
                }
            } else {
                let inv = ray.inv.0[axis];
                let a = (low - from) * inv;
                let b = (high - from) * inv;
                enter = enter.max(a.min(b));
                exit = exit.min(a.max(b));
                if enter > exit {
                    return None;
                }
            }
        }
        Some(enter)
    }
}

/// Texture addressing data for the nearest face in original asset order.
/// Raw signed edge weights stay in original vertex order even on backfaces.
#[derive(Clone, Copy, Default)]
pub(super) struct UvHit {
    pub(super) face: usize,
    pub(super) edges: [f64; 3],
    pub(super) determinant: f64,
}

struct Face {
    vertices: [V; 3],
    centroid: V,
    bounds: Bounds,
    normal: V,
    source_index: usize,
    color: [u8; 3],
    double_sided: bool,
}

impl Face {
    #[inline]
    fn hit<const TEXTURED: bool>(&self, ray: &Ray, max_depth: f64, uv: &mut UvHit) -> Option<Hit> {
        let facing = self.normal.dot(ray.direction);
        if facing == 0.0 || (facing > 0.0 && !self.double_sided) {
            return None;
        }
        // Shear the local ray onto a principal axis. Shared edge tests then
        // use exactly the same projected vertex expressions (opposite sign
        // for opposite winding) rather than one triangle's local basis.
        let [a, b, c] = self.vertices.map(|p| ray.shear(p));
        let u = b.0[0] * c.0[1] - b.0[1] * c.0[0];
        let v = c.0[0] * a.0[1] - c.0[1] * a.0[0];
        let w = a.0[0] * b.0[1] - a.0[1] * b.0[0];
        if (u < 0.0 || v < 0.0 || w < 0.0) && (u > 0.0 || v > 0.0 || w > 0.0) {
            return None;
        }
        let determinant = u + v + w;
        if determinant == 0.0 {
            return None;
        }
        // For constant-depth faces the barycentric weighted average is
        // exactly that constant; use it directly to avoid different
        // last-bit depths across coplanar tessellation/duplicate faces.
        let axis_depth = if a.0[2] == b.0[2] && a.0[2] == c.0[2] {
            a.0[2]
        } else {
            (u * a.0[2] + v * b.0[2] + w * c.0[2]) / determinant
        };
        let depth = axis_depth * ray.inv.0[ray.z];
        if TEXTURED && depth.is_finite() && depth >= NEAR && depth <= max_depth {
            *uv = UvHit {
                face: self.source_index,
                edges: [u, v, w],
                determinant,
            };
        }
        (depth.is_finite() && depth >= NEAR && depth <= max_depth).then(|| Hit {
            depth,
            normal: if facing > 0.0 {
                self.normal.mul(-1.0)
            } else {
                self.normal
            },
            material: Some(self.color),
        })
    }
}

/// A world-camera depth parameter remains the same under inverse object
/// transform because the ray direction was not renormalized.
struct Ray {
    origin: V,
    direction: V,
    inv: V,
    x: usize,
    y: usize,
    z: usize,
    shear_x: f64,
    shear_y: f64,
}

impl Ray {
    #[inline]
    fn new(origin: V, direction: V) -> Self {
        let mut z = 0;
        for axis in 1..3 {
            if direction.0[axis].abs() > direction.0[z].abs() {
                z = axis;
            }
        }
        let x = (z + 1) % 3;
        let y = (z + 2) % 3;
        let inv = V(direction.0.map(f64::recip));
        Self {
            origin,
            direction,
            inv,
            x,
            y,
            z,
            shear_x: direction.0[x] * inv.0[z],
            shear_y: direction.0[y] * inv.0[z],
        }
    }

    #[inline]
    fn shear(&self, p: V) -> V {
        let p = p.sub(self.origin);
        let z = p.0[self.z];
        V([
            p.0[self.x] - self.shear_x * z,
            p.0[self.y] - self.shear_y * z,
            z,
        ])
    }
}

#[derive(Clone, Copy)]
enum Contents {
    Leaf { begin: usize, end: usize },
    Branch { left: usize, right: usize },
}

#[derive(Clone, Copy)]
struct Node {
    bounds: Bounds,
    contents: Contents,
}

pub(super) struct Budget<'a> {
    visits: u64,
    cancel: &'a AtomicBool,
}

impl<'a> Budget<'a> {
    pub(super) fn new(cancel: &'a AtomicBool) -> Self {
        Self { visits: 0, cancel }
    }

    #[inline]
    fn charge(&mut self, n: u64) -> Result<()> {
        let old = self.visits;
        self.visits += n;
        ensure!(
            self.visits <= MAX_VISITS_PER_FRAME,
            "3D mesh exceeded 96 million traversal visits in a frame; simplify or separate the visible meshes, or reduce the canvas"
        );
        if old / 2_048 != self.visits / 2_048 {
            check_cancel(self.cancel)?;
        }
        Ok(())
    }
}

pub(super) struct Bvh {
    faces: Vec<Face>,
    nodes: Vec<Node>,
}

impl Bvh {
    pub(super) fn new(mesh: &SceneMesh, cancel: &AtomicBool) -> Result<Self> {
        check_cancel(cancel)?;
        ensure!(
            (1..=MAX_MESH_TRIANGLES).contains(&mesh.triangles.len()),
            "Invalid triangle count in scene mesh"
        );
        let mut faces = Vec::new();
        faces
            .try_reserve_exact(mesh.triangles.len())
            .context("Not enough memory for 3D mesh faces")?;
        for (source_index, triangle) in mesh.triangles.iter().enumerate() {
            if source_index % 128 == 0 {
                check_cancel(cancel)?;
            }
            let point = |index: u32| -> Result<V> {
                mesh.positions
                    .get(index as usize)
                    .copied()
                    .map(V::from)
                    .context("3D triangle refers outside its vertices")
            };
            let [a, b, c] = triangle.indices;
            let vertices = [point(a)?, point(b)?, point(c)?];
            let [a, b, c] = vertices;
            let normal = b.sub(a).cross(c.sub(a));
            let norm2 = normal.dot(normal);
            ensure!(norm2.is_finite() && norm2 > 0.0, "Degenerate 3D triangle");
            faces.push(Face {
                vertices,
                bounds: Bounds::face(vertices),
                centroid: a.add(b).add(c).mul(1.0 / 3.0),
                normal: normal.unit(),
                source_index,
                color: triangle.color,
                double_sided: triangle.double_sided,
            });
        }
        let mut nodes = Vec::new();
        nodes
            .try_reserve_exact(
                faces
                    .len()
                    .checked_mul(2)
                    .context("Too many 3D BVH nodes")?,
            )
            .context("Not enough memory for 3D mesh acceleration")?;
        Self::partition(&mut faces, 0, &mut nodes, cancel, 0)?;
        Ok(Self { faces, nodes })
    }

    fn partition(
        faces: &mut [Face],
        begin: usize,
        nodes: &mut Vec<Node>,
        cancel: &AtomicBool,
        depth: usize,
    ) -> Result<usize> {
        check_cancel(cancel)?;
        ensure!(depth < MAX_TREE_DEPTH, "3D BVH depth exceeds its bound");
        let mut bounds = faces[0].bounds;
        let mut center_bounds = Bounds::face([faces[0].centroid; 3]);
        for face in &faces[1..] {
            bounds = bounds.extend(face.bounds);
            center_bounds = center_bounds.extend(Bounds::face([face.centroid; 3]));
        }
        let index = nodes.len();
        nodes.push(Node {
            bounds,
            contents: Contents::Leaf {
                begin,
                end: begin + faces.len(),
            },
        });
        if faces.len() > LEAF {
            let span = center_bounds.hi.sub(center_bounds.lo);
            let axis = (0..3)
                .max_by(|&a, &b| span.0[a].total_cmp(&span.0[b]).then_with(|| b.cmp(&a)))
                .unwrap();
            let mid = faces.len() / 2;
            // Unique source-index tie-break makes the partition independent
            // of build order even for identical or coplanar faces.
            faces.select_nth_unstable_by(mid, |a, b| {
                a.centroid.0[axis]
                    .total_cmp(&b.centroid.0[axis])
                    .then_with(|| a.source_index.cmp(&b.source_index))
            });
            let (left, right) = faces.split_at_mut(mid);
            let left = Self::partition(left, begin, nodes, cancel, depth + 1)?;
            let right = Self::partition(right, begin + mid, nodes, cancel, depth + 1)?;
            nodes[index].contents = Contents::Branch { left, right };
        }
        Ok(index)
    }

    pub(super) fn bounds(&self) -> Bounds {
        self.nodes[0].bounds
    }

    #[inline]
    pub(super) fn hit(
        &self,
        origin: V,
        direction: V,
        max_depth: f64,
        budget: &mut Budget<'_>,
    ) -> Result<Option<Hit>> {
        self.hit_impl::<false>(origin, direction, max_depth, budget, &mut UvHit::default())
    }

    #[inline]
    pub(super) fn hit_textured(
        &self,
        origin: V,
        direction: V,
        max_depth: f64,
        budget: &mut Budget<'_>,
        uv: &mut UvHit,
    ) -> Result<Option<Hit>> {
        self.hit_impl::<true>(origin, direction, max_depth, budget, uv)
    }

    #[inline]
    fn hit_impl<const TEXTURED: bool>(
        &self,
        origin: V,
        direction: V,
        max_depth: f64,
        budget: &mut Budget<'_>,
        uv: &mut UvHit,
    ) -> Result<Option<Hit>> {
        let ray = Ray::new(origin, direction);
        budget.charge(1)?;
        let Some(entry) = self.nodes[0].bounds.entry(&ray, max_depth) else {
            return Ok(None);
        };
        let mut pending = [(0usize, 0.0f64); MAX_TREE_DEPTH];
        pending[0] = (0, entry);
        let mut count = 1;
        let mut limit = max_depth;
        let mut nearest: Option<(usize, Hit)> = None;
        let mut candidate_uv = UvHit::default();
        while count != 0 {
            count -= 1;
            let (node, entry) = pending[count];
            if entry > limit {
                continue;
            }
            match self.nodes[node].contents {
                Contents::Leaf { begin, end } => {
                    budget.charge((end - begin) as u64)?;
                    for face in &self.faces[begin..end] {
                        if let Some(hit) = face.hit::<TEXTURED>(&ray, limit, &mut candidate_uv) {
                            if nearest.is_none_or(|(index, current)| {
                                hit.depth < current.depth
                                    || (hit.depth == current.depth && face.source_index < index)
                            }) {
                                limit = hit.depth;
                                nearest = Some((face.source_index, hit));
                                if TEXTURED {
                                    *uv = candidate_uv;
                                }
                            }
                        }
                    }
                }
                Contents::Branch { left, right } => {
                    budget.charge(2)?;
                    let a = self.nodes[left].bounds.entry(&ray, limit);
                    let b = self.nodes[right].bounds.entry(&ray, limit);
                    // Push the farther child first so nearest competes
                    // before any deeper/overdraw-only tests.
                    match (a, b) {
                        (Some(a), Some(b)) if a <= b => {
                            pending[count] = (right, b);
                            pending[count + 1] = (left, a);
                            count += 2;
                        }
                        (Some(a), Some(b)) => {
                            pending[count] = (left, a);
                            pending[count + 1] = (right, b);
                            count += 2;
                        }
                        (Some(a), None) => {
                            pending[count] = (left, a);
                            count += 1;
                        }
                        (None, Some(b)) => {
                            pending[count] = (right, b);
                            count += 1;
                        }
                        (None, None) => {}
                    }
                }
            }
        }
        Ok(nearest.map(|(_, hit)| hit))
    }
}
