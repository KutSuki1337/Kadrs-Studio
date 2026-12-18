//! Original two-plane pinhole transitions for SDR yuv444p. The FFmpeg xfade
//! expression and the Rust projection helpers share the same camera profiles.
//! Sampling is nearest-neighbor and the nearest valid face wins occlusion.

use crate::projection_settings::{ProjectionDirection, ProjectionEase, TransitionProjection};
use crate::timeline::TransitionKind;
use anyhow::{bail, ensure, Result};
use std::f64::consts::PI;
use std::ops::{Add, Mul, Sub};

const Z_MIN: f64 = 0.045;
const RAY_EPSILON: f64 = 0.00001;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plane {
    Outgoing,
    Incoming,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProjectedPoint {
    pub x: f64,
    pub y: f64,
    /// Depth on the camera's +Z axis, normalized to canvas width.
    pub depth: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SourceSample {
    pub plane: Plane,
    pub x: f64,
    pub y: f64,
    pub depth: f64,
}

#[derive(Clone, Copy)]
enum Profile {
    Flip,
    Swing,
    Push,
}

impl Profile {
    fn from_kind(kind: TransitionKind) -> Result<Self> {
        match kind {
            TransitionKind::PerspectiveFlip => Ok(Self::Flip),
            TransitionKind::PerspectiveSwing => Ok(Self::Swing),
            TransitionKind::PerspectivePush => Ok(Self::Push),
            _ => bail!("This is not a perspective transition"),
        }
    }
}

#[derive(Clone, Copy)]
struct Camera {
    direction: f64,
    focal: f64,
    strength: f64,
}

impl Camera {
    fn new(settings: &TransitionProjection) -> Result<Self> {
        settings.validate()?;
        let strength = f64::from(settings.strength) / 100.0;
        Ok(Self {
            direction: if settings.direction == ProjectionDirection::Left {
                1.0
            } else {
                -1.0
            },
            focal: 1.3 - 0.5 * strength,
            strength,
        })
    }
}

/// Both poses save yaw sine and cosine to keep the backface, ray, and forward
/// projections on a single rotation convention. Coordinates are physical
/// canvas-width units, not aspect-stretched screen coordinates.
#[derive(Clone)]
struct Pose<S> {
    cosine: S,
    sine: S,
    x: S,
    y: S,
    z: S,
}

trait Scalar: Clone + Add<Output = Self> + Sub<Output = Self> + Mul<Output = Self> {
    fn constant(x: f64) -> Self;
    fn sin(self) -> Self;
    fn cos(self) -> Self;
}

impl Scalar for f64 {
    fn constant(x: f64) -> Self {
        x
    }
    fn sin(self) -> Self {
        f64::sin(self)
    }
    fn cos(self) -> Self {
        f64::cos(self)
    }
}

#[derive(Clone)]
struct Expr(String);

impl Add for Expr {
    type Output = Self;
    fn add(self, b: Self) -> Self {
        Self(format!("({}+{})", self.0, b.0))
    }
}
impl Sub for Expr {
    type Output = Self;
    fn sub(self, b: Self) -> Self {
        Self(format!("({}-{})", self.0, b.0))
    }
}
impl Mul for Expr {
    type Output = Self;
    fn mul(self, b: Self) -> Self {
        Self(format!("({}*{})", self.0, b.0))
    }
}
impl Scalar for Expr {
    fn constant(x: f64) -> Self {
        Self(decimal(x))
    }
    fn sin(self) -> Self {
        Self(format!("sin({})", self.0))
    }
    fn cos(self) -> Self {
        Self(format!("cos({})", self.0))
    }
}

fn poses<S: Scalar>(profile: Profile, camera: Camera, t: S) -> [Pose<S>; 2] {
    let c = S::constant;
    let s = camera.strength;
    let d = camera.direction;
    let f = camera.focal;
    let inv = c(1.0) - t.clone();
    let arc = (c(PI) * t.clone()).sin();

    let plane = |yaw: S, x: S, y: S, z: S| Pose {
        cosine: yaw.clone().cos(),
        sine: yaw.sin(),
        x,
        y,
        z,
    };
    match profile {
        Profile::Flip => {
            // Front and back of one card. Their normals are opposite and only
            // the front-facing one is rendered. A slight dolly and lateral
            // arc avoid the orthographic resize look.
            let yaw = c(d * PI) * t;
            let x = c(-d * 0.09 * s) * arc.clone();
            let y = c(0.055 * s) * arc.clone();
            let z = c(f) + c(0.22 * s) * arc;
            [
                plane(yaw.clone(), x.clone(), y.clone(), z.clone()),
                plane(yaw - c(d * PI), x, y, z),
            ]
        }
        Profile::Swing => {
            // Complementary yaw about opposing vertical hinges, not a hinge
            // simulated by horizontally stretching the picture.
            let angle = 0.94 + 0.42 * s;
            let a = c(d * angle) * t.clone();
            let b = c(-d * angle) * inv.clone();
            let a_x = c(-d * 0.5) - c(d * (0.25 + 0.24 * s)) * t + c(d * 0.5) * a.clone().cos();
            let b_x = c(d * 0.5) + c(d * (0.25 + 0.24 * s)) * inv - c(d * 0.5) * b.clone().cos();
            let a_z = c(f) + c(d * 0.5) * a.clone().sin() + c(0.07 * s) * arc.clone();
            let b_z = c(f) - c(d * 0.5) * b.clone().sin() + c(0.07 * s) * arc.clone();
            [
                plane(a, a_x, c(-0.055 * s) * arc.clone(), a_z),
                plane(b, b_x, c(0.055 * s) * arc, b_z),
            ]
        }
        Profile::Push => {
            // A recedes as an incoming near plane passes in front of it. The
            // different Z trajectories change both scale and which pixels
            // occlude the opposite card.
            let a = c(d * (0.32 + 0.42 * s)) * t.clone();
            let b = c(-d * (0.18 + 0.47 * s)) * inv.clone();
            let a_x = c(-d * (0.36 + 0.76 * s)) * t.clone();
            let b_x = c(d * (0.86 + 0.45 * s)) * inv.clone();
            let a_z = c(f) + c(f * (0.37 + 0.83 * s)) * t;
            let b_z = c(f) - c(f * 0.34 * s) * inv;
            [
                plane(a, a_x, c(-0.09 * s) * arc.clone(), a_z),
                plane(b, b_x, c(0.045 * s) * arc, b_z),
            ]
        }
    }
}

fn ease(progress: f64, kind: ProjectionEase) -> f64 {
    match kind {
        ProjectionEase::Linear => progress,
        ProjectionEase::Smooth => progress * progress * (3.0 - 2.0 * progress),
    }
}

fn dimensions(size: [u32; 2], progress: f64, point: [f64; 2]) -> Result<[f64; 2]> {
    ensure!(
        size[0] != 0 && size[1] != 0,
        "Perspective needs a nonempty canvas"
    );
    ensure!(
        (0.0..=1.0).contains(&progress),
        "Perspective progress must be finite and between 0 and 1"
    );
    ensure!(
        point.into_iter().all(f64::is_finite),
        "Perspective point must be finite"
    );
    Ok(size.map(f64::from))
}

/// Forward-project a source pixel center under the same camera as the
/// backend. The result can lie beyond the canvas. Returns None for a
/// back-facing plane, a point behind the near plane, or the inactive endpoint.
pub fn project_source(
    kind: TransitionKind,
    settings: &TransitionProjection,
    plane: Plane,
    progress: f64,
    size: [u32; 2],
    source: [f64; 2],
) -> Result<Option<ProjectedPoint>> {
    let [w, h] = dimensions(size, progress, source)?;
    let camera = Camera::new(settings)?;
    let profile = Profile::from_kind(kind)?;
    if progress == 0.0 || progress == 1.0 {
        let active = if progress == 0.0 {
            Plane::Outgoing
        } else {
            Plane::Incoming
        };
        return Ok((plane == active).then_some(ProjectedPoint {
            x: source[0],
            y: source[1],
            depth: camera.focal,
        }));
    }
    let poses = poses(profile, camera, ease(progress, settings.ease));
    let pose = &poses[usize::from(plane == Plane::Incoming)];
    let x = (source[0] + 0.5) / w - 0.5;
    let y = (source[1] + 0.5 - h * 0.5) / w;
    let cz = pose.z - x * pose.sine;
    let front = pose.x * pose.sine + pose.z * pose.cosine;
    if cz <= Z_MIN || front <= RAY_EPSILON {
        return Ok(None);
    }
    Ok(Some(ProjectedPoint {
        x: (camera.focal * (pose.x + x * pose.cosine) / cz + 0.5) * w - 0.5,
        y: camera.focal * (pose.y + y) / cz * w + h * 0.5 - 0.5,
        depth: cz,
    }))
}

/// Trace the viewport pixel ray and return the closest in-frame source
/// sample. Use fractional source coordinates here for testing geometry; FFmpeg
/// explicitly rounds them to nearest neighbor for actual pixel fetches.
pub fn sample_at(
    kind: TransitionKind,
    settings: &TransitionProjection,
    progress: f64,
    size: [u32; 2],
    screen: [f64; 2],
) -> Result<Option<SourceSample>> {
    let [w, h] = dimensions(size, progress, screen)?;
    let camera = Camera::new(settings)?;
    let profile = Profile::from_kind(kind)?;
    if screen[0] < -0.5 || screen[0] >= w - 0.5 || screen[1] < -0.5 || screen[1] >= h - 0.5 {
        return Ok(None);
    }
    if progress == 0.0 || progress == 1.0 {
        return Ok(Some(SourceSample {
            plane: if progress == 0.0 {
                Plane::Outgoing
            } else {
                Plane::Incoming
            },
            x: screen[0],
            y: screen[1],
            depth: camera.focal,
        }));
    }
    let dx = ((screen[0] + 0.5) / w - 0.5) / camera.focal;
    let dy = (screen[1] + 0.5 - h * 0.5) / (w * camera.focal);
    let poses = poses(profile, camera, ease(progress, settings.ease));
    let project = |pose: &Pose<f64>, plane| {
        let denominator = dx * pose.sine + pose.cosine;
        let front = pose.x * pose.sine + pose.z * pose.cosine;
        if denominator.abs() <= RAY_EPSILON || front <= RAY_EPSILON {
            return None;
        }
        let depth = front / denominator;
        let x =
            ((dx * depth - pose.x) * pose.cosine - (depth - pose.z) * pose.sine + 0.5) * w - 0.5;
        let y = (dy * depth - pose.y) * w + h * 0.5 - 0.5;
        (depth > Z_MIN && x >= -0.5 && x < w - 0.5 && y >= -0.5 && y < h - 0.5)
            .then_some(SourceSample { plane, x, y, depth })
    };
    let a = project(&poses[0], Plane::Outgoing);
    let b = project(&poses[1], Plane::Incoming);
    Ok(match (a, b) {
        (Some(a), Some(b)) => Some(if a.depth <= b.depth { a } else { b }),
        (a, b) => a.or(b),
    })
}

/// Generate raw FFmpeg AVExpr text. Put it in the filtergraph as
/// xfade=transition=custom:expr='<returned text>' on normalized SDR yuv444p.
/// There are no apostrophes/backslashes; the quoted expression contains
/// internal semicolon-separated scratch operations. Set the graph to one
/// filter thread: AVExpr scratch registers are mutable across evaluations.
pub fn xfade_expression(kind: TransitionKind, settings: &TransitionProjection) -> Result<String> {
    let camera = Camera::new(settings)?;
    let profile = Profile::from_kind(kind)?;
    let focal = decimal(camera.focal);
    let z_min = decimal(Z_MIN);
    let eps = decimal(RAY_EPSILON);
    let t = match settings.ease {
        ProjectionEase::Linear => "1-P",
        ProjectionEase::Smooth => "(1-P)*(1-P)*(1+2*P)",
    };
    // 0=eased time (later B depth), 1/2=ray X/Y; 3..6=pose scratch,
    // 7/8/9=A depth/source X/Y. B source X/Y replace its pose cosine/sine.
    let [a, b] = poses(profile, camera, Expr("ld(0)".to_owned()));
    let initial =
        format!("st(0,{t});st(1,((X+0.5)/W-0.5)/{focal});st(2,(Y+0.5-H*0.5)/(W*{focal}));");
    let encode_pose = |pose: Pose<Expr>, depth: u8, u: u8, v: u8| {
        let numerator = "(ld(5)*ld(4)+ld(6)*ld(3))";
        let denominator = "(ld(1)*ld(4)+ld(3))";
        // Evaluate vertical source coordinate while eased time is still in
        // register 0 for plane B. Its Y track is computed before replacing
        // register 0 with depth, using 3..6 only after the pose is loaded.
        let emit = |y_expr: &str| {
            format!(
            "st({u},(((ld(1)*ld({depth})-ld(5))*ld(3)-(ld({depth})-ld(6))*ld(4))+0.5)*W-0.5);\
             st({v},(ld(2)*ld({depth})-({y_expr}))*W+H*0.5-0.5);\
             st({depth},if(gt(ld({depth}),{z_min})*gte(ld({u}),-0.5)*lt(ld({u}),W-0.5)*gte(ld({v}),-0.5)*lt(ld({v}),H-0.5),ld({depth}),-1));"
        )
        };
        let mut code = format!(
            "st(3,{});st(4,{});st(5,{});st(6,{});",
            pose.cosine.0, pose.sine.0, pose.x.0, pose.z.0,
        );
        let intersection = format!(
            "if(gt({numerator},{eps})*gt(abs({denominator}),{eps}),{numerator}/{denominator},-1)"
        );
        if depth != 0 {
            code.push_str(&format!("st({depth},{intersection});"));
            code.push_str(&emit(&pose.y.0));
        } else {
            // The currently unused ray-Y register can hold B's shifted
            // vertical coordinate after we still have both time and Z.
            code.push_str(&format!(
                "st(2,(ld(2)*({intersection})-({}))*W+H*0.5-0.5);st(0,{intersection});\
                 st(3,(((ld(1)*ld(0)-ld(5))*ld(3)-(ld(0)-ld(6))*ld(4))+0.5)*W-0.5);\
                 st(4,ld(2));st(0,if(gt(ld(0),{z_min})*gte(ld(3),-0.5)*lt(ld(3),W-0.5)*gte(ld(4),-0.5)*lt(ld(4),H-0.5),ld(0),-1));",
                pose.y.0,
            ));
        }
        code
    };
    let a = encode_pose(a, 7, 8, 9);
    let b = encode_pose(b, 0, 3, 4);
    let sample = |prefix: char, depth: u8, u: u8, v: u8| {
        let xy = format!("floor(ld({u})+0.5),floor(ld({v})+0.5)");
        let shade = format!(
            "(1-{}*clip((ld({depth})/{focal}-0.83),0,1.3))",
            decimal(0.17 * camera.strength)
        );
        format!(
            "if(eq(PLANE,0),16+({prefix}0({xy})-16)*{shade},\
             if(eq(PLANE,1),{prefix}1({xy}),if(eq(PLANE,2),{prefix}2({xy}),{prefix}3({xy}))))"
        )
    };
    let a_fetch = sample('a', 7, 8, 9);
    let b_fetch = sample('b', 0, 3, 4);
    let background =
        "if(eq(PLANE,0),16+9*clip(1-2*abs((X+0.5)/W-0.5),0,1),if(eq(PLANE,3),255,128))";
    let resolve = format!(
        "if(gt(ld(7),0)*if(gt(ld(0),0),lte(ld(7),ld(0)),1),{a_fetch},\
         if(gt(ld(0),0),{b_fetch},{background}))"
    );
    Ok(format!(
        "if(gte(P,1),A,if(lte(P,0),B,{initial}{a}{b}{resolve}))"
    ))
}

fn decimal(value: f64) -> String {
    if value == 0.0 {
        "0".into()
    } else {
        format!("{value:.12}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    }
}

#[derive(Clone, Copy)]
struct PreparedFace {
    column: usize,
    depth: f64,
    center_y: f64,
    shade: f64,
    incoming: bool,
}

impl PreparedFace {
    /// Horizontal projection and occlusion depth are independent of Y for
    /// these yaw planes. Evaluate them once per output column.
    fn new(dx: f64, width: f64, pose: &Pose<f64>, camera: Camera, incoming: bool) -> Option<Self> {
        let denom = dx * pose.sine + pose.cosine;
        let front = pose.x * pose.sine + pose.z * pose.cosine;
        if denom.abs() <= RAY_EPSILON || front <= RAY_EPSILON {
            return None;
        }
        let depth = front / denom;
        if depth <= Z_MIN {
            return None;
        }
        let u = ((dx * depth - pose.x) * pose.cosine - (depth - pose.z) * pose.sine + 0.5) * width
            - 0.5;
        if u < -0.5 || u >= width - 0.5 {
            return None;
        }
        Some(Self {
            column: (u + 0.5) as usize,
            depth,
            center_y: pose.y,
            shade: 1.0 - 0.17 * camera.strength * (depth / camera.focal - 0.83).clamp(0.0, 1.3),
            incoming,
        })
    }

    #[inline]
    fn sample_index(self, dy: f64, width: usize, height: f64) -> Option<usize> {
        let v = (dy * self.depth - self.center_y) * width as f64 + height * 0.5 - 0.5;
        if v < -0.5 || v >= height - 0.5 {
            return None;
        }
        Some(((v + 0.5) as usize) * width + self.column)
    }
}

struct PreparedColumn {
    near: Option<PreparedFace>,
    far: Option<PreparedFace>,
    background: u8,
}

fn prepare_column(
    x: usize,
    width: usize,
    camera: Camera,
    planes: &[Pose<f64>; 2],
) -> PreparedColumn {
    let center = (x as f64 + 0.5) / width as f64 - 0.5;
    let dx = center / camera.focal;
    let a = PreparedFace::new(dx, width as f64, &planes[0], camera, false);
    let b = PreparedFace::new(dx, width as f64, &planes[1], camera, true);
    let (near, far) = match (a, b) {
        (Some(a), Some(b)) if a.depth <= b.depth => (Some(a), Some(b)),
        (Some(a), Some(b)) => (Some(b), Some(a)),
        (a, b) => (a.or(b), None),
    };
    PreparedColumn {
        near,
        far,
        background: (16.0 + 9.0 * (1.0 - 2.0 * center.abs()).clamp(0.0, 1.0)) as u8,
    }
}

/// Render one normalized SDR YUV444p 8-bit frame with the same pinhole,
/// nearest-neighbor and depth rules as the v0.8 FFmpeg reference.
///
/// Each buffer has exactly Y, U, V planes of width * height bytes. Source A
/// is returned byte-for-byte at progress 0, and source B at progress 1.
/// Each intermediate ray shares its geometry between all 3 color samples.
/// Scratch space is O(width). If canceled, discard partially written output.
pub fn render_yuv444(
    kind: TransitionKind,
    settings: &TransitionProjection,
    progress: f64,
    width: u32,
    height: u32,
    outgoing: &[u8],
    incoming: &[u8],
    output: &mut [u8],
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    use std::sync::atomic::Ordering;

    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Perspective rendering canceled"
    );
    ensure!(
        width != 0 && height != 0,
        "Perspective needs a nonempty canvas"
    );
    ensure!(
        (0.0..=1.0).contains(&progress),
        "Perspective progress must be finite and between 0 and 1"
    );
    let width = width as usize;
    let h = height as f64;
    let area = width
        .checked_mul(height as usize)
        .and_then(|area| (area <= usize::MAX / 3).then_some(area))
        .ok_or_else(|| anyhow::anyhow!("Perspective canvas size overflows the frame buffer"))?;
    let bytes = area * 3;
    ensure!(
        [outgoing.len(), incoming.len(), output.len()]
            .into_iter()
            .all(|length| length == bytes),
        "Perspective requires exactly {bytes} planar YUV444 bytes per frame"
    );
    let camera = Camera::new(settings)?;
    let profile = Profile::from_kind(kind)?;
    if progress == 0.0 {
        output.copy_from_slice(outgoing);
        return Ok(());
    }
    if progress == 1.0 {
        output.copy_from_slice(incoming);
        return Ok(());
    }

    let planes = poses(profile, camera, ease(progress, settings.ease));
    let mut columns = Vec::new();
    columns
        .try_reserve_exact(width)
        .map_err(|error| anyhow::anyhow!("Cannot allocate perspective row geometry: {error}"))?;
    for x in 0..width {
        columns.push(prepare_column(x, width, camera, &planes));
    }
    // Separate plane slices avoid recalculating UV offsets in the inner loop.
    let (a_y, a_uv) = outgoing.split_at(area);
    let (a_u, a_v) = a_uv.split_at(area);
    let (b_y, b_uv) = incoming.split_at(area);
    let (b_u, b_v) = b_uv.split_at(area);
    let (y_plane, uv) = output.split_at_mut(area);
    let (u_plane, v_plane) = uv.split_at_mut(area);
    let ray_scale = width as f64 * camera.focal;
    for (row, ((out_y, out_u), out_v)) in y_plane
        .chunks_exact_mut(width)
        .zip(u_plane.chunks_exact_mut(width))
        .zip(v_plane.chunks_exact_mut(width))
        .enumerate()
    {
        ensure!(
            !cancel.load(Ordering::Relaxed),
            "Perspective rendering canceled"
        );
        let dy = (row as f64 + 0.5 - h * 0.5) / ray_scale;
        for (x, column) in columns.iter().enumerate() {
            let from_face = |face: PreparedFace| face.sample_index(dy, width, h).map(|p| (p, face));
            let hit = column
                .near
                .and_then(from_face)
                .or_else(|| column.far.and_then(from_face));
            if let Some((p, face)) = hit {
                let (y, u, v) = if face.incoming {
                    (b_y[p], b_u[p], b_v[p])
                } else {
                    (a_y[p], a_u[p], a_v[p])
                };
                out_y[x] = (16.0 + (f64::from(y) - 16.0) * face.shade) as u8;
                out_u[x] = u;
                out_v[x] = v;
            } else {
                out_y[x] = column.background;
                out_u[x] = 128;
                out_v[x] = 128;
            }
        }
    }
    Ok(())
}
