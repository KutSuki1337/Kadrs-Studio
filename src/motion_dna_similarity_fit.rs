//! Sparse, bounded CPU similarity measurement on square-pixel luminance.
//! Normalized patch matches are forward/back checked; a deterministic robust
//! fit needs spatially separated consensus, then refines that one similarity
//! directly against nearby luma. This is not a dense flow or subject tracker.

use crate::{
    motion_dna::{
        MotionProfile, MotionQuality, MotionSample, MotionSimilarity, MotionSourceClock,
        SimilaritySample, MAX_MOTION_AXIS, MAX_MOTION_MS, MAX_MOTION_SAMPLES,
    },
    motion_dna_decode::{DecodedMotion, DecodedMotionPts},
};
use anyhow::{ensure, Result};
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_WIDTH: usize = 320;
const MAX_HEIGHT: usize = 180;
const MAX_FPS: u32 = 12;
const MAX_OBSERVED_GAP_MS: u32 = 125;
const GRID_X: usize = 8;
const GRID_Y: usize = 6;
const COARSE_R: usize = 3; // at half resolution
const FINE_R: usize = 3;
const MIN_SUPPORT: usize = 9;
const MAX_LOG2: f64 = 1.0;
const MAX_ROLL: f64 = 60.0;
const INLIER_RADIUS: f64 = 1.8;

const PERIMETER_FRACTION: f64 = 0.24;

#[derive(Clone, Copy, PartialEq, Eq)]
enum FitRegion {
    Full,
    Perimeter,
}

impl FitRegion {
    fn patch(self, bounds: Bounds, x: f64, y: f64, guard: f64) -> bool {
        self == Self::Full || bounds.perimeter_patch(x, y, guard)
    }
}

fn check(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Motion analysis canceled");
    Ok(())
}

#[derive(Debug, Clone, Copy, Default)]
struct Point {
    x: f64,
    y: f64,
}

impl Point {
    fn distance2(self, other: Self) -> f64 {
        (self.x - other.x).powi(2) + (self.y - other.y).powi(2)
    }
}

#[derive(Debug, Clone, Copy)]
struct Similarity {
    a: f64,
    b: f64,
    tx: f64,
    ty: f64,
}

impl Similarity {
    const ID: Self = Self {
        a: 1.0,
        b: 0.0,
        tx: 0.0,
        ty: 0.0,
    };

    fn at(self, p: Point) -> Point {
        Point {
            x: self.a * p.x - self.b * p.y + self.tx,
            y: self.b * p.x + self.a * p.y + self.ty,
        }
    }

    fn then(self, after: Self) -> Self {
        let t = after.at(Point {
            x: self.tx,
            y: self.ty,
        });
        Self {
            a: after.a * self.a - after.b * self.b,
            b: after.b * self.a + after.a * self.b,
            tx: t.x,
            ty: t.y,
        }
    }

    fn log_zoom(self) -> f64 {
        self.a.hypot(self.b).log2()
    }

    fn roll(self) -> f64 {
        // In Y-down coordinates a positive rotation is clockwise.
        self.b.atan2(self.a).to_degrees()
    }

    fn pair_bound(self) -> bool {
        // Adjacent-frame evidence beyond these limits is unobservable with
        // the narrow patch search, not permission to clamp the motion.
        self.log_zoom().abs() <= 0.35
            && self.roll().abs() <= 15.0
            && self.tx.abs() <= 44.0
            && self.ty.abs() <= 32.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Bounds {
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
}

impl Bounds {
    fn w(self) -> usize {
        self.x1 - self.x0
    }
    fn h(self) -> usize {
        self.y1 - self.y0
    }

    fn perimeter_patch(self, x: f64, y: f64, guard: f64) -> bool {
        let (x0, x1, y0, y1) = (
            self.x0 as f64,
            self.x1 as f64,
            self.y0 as f64,
            self.y1 as f64,
        );
        let strip_x = self.w() as f64 * PERIMETER_FRACTION;
        let strip_y = self.h() as f64 * PERIMETER_FRACTION;
        // The entire patch/stencil has to lie inside one strip. Checking
        // just the center would leak the excluded subject into coarse,
        // reverse and subpixel evidence near the inner boundary.
        x - guard >= x0
            && x + guard <= x1 - 1.0
            && y - guard >= y0
            && y + guard <= y1 - 1.0
            && (x + guard <= x0 + strip_x
                || x - guard >= x1 - strip_x
                || y + guard <= y0 + strip_y
                || y - guard >= y1 - strip_y)
    }

    fn exclusive_side(self, p: Point, center: Point) -> Option<usize> {
        let x = (p.x + center.x - self.x0 as f64) / self.w() as f64;
        let y = (p.y + center.y - self.y0 as f64) / self.h() as f64;
        let low = PERIMETER_FRACTION;
        let high = 1.0 - low;
        // A corner cannot vote as two independent sides. It still adds
        // spatial leverage to the fit and may support a quadrant.
        // Demand the middle 40% along the witnessed side. A texture
        // terminating just inside a neighboring strip cannot vote as
        // evidence for that neighboring side through its boundary.
        if (0.30..=0.70).contains(&y) {
            if x <= low {
                Some(0)
            } else if x >= high {
                Some(1)
            } else {
                None
            }
        } else if (0.30..=0.70).contains(&x) {
            if y <= low {
                Some(2)
            } else if y >= high {
                Some(3)
            } else {
                None
            }
        } else {
            None
        }
    }

    fn at_half(self) -> Self {
        Self {
            x0: self.x0.div_ceil(2),
            x1: self.x1 / 2,
            y0: self.y0.div_ceil(2),
            y1: self.y1 / 2,
        }
    }

    fn detect(f: Image<'_>, cancel: &AtomicBool) -> Result<Self> {
        let full = Self {
            x0: 0,
            x1: f.w,
            y0: 0,
            y1: f.h,
        };
        let mut cols = [0_u16; MAX_WIDTH];
        let mut rows = [0_u16; MAX_HEIGHT];
        for (y, row) in f.data.chunks_exact(f.w).enumerate() {
            if y % 24 == 0 {
                check(cancel)?;
            }
            for (x, &p) in row.iter().enumerate() {
                if p > 22 {
                    cols[x] += 1;
                    rows[y] += 1;
                }
            }
        }
        let ends = |xs: &[u16], n: usize| -> Option<(usize, usize)> {
            let min = (n / 20).max(2) as u16;
            Some((
                xs.iter().position(|&v| v >= min)?,
                xs.iter().rposition(|&v| v >= min)? + 1,
            ))
        };
        let (Some((l, r)), Some((t, b))) = (ends(&cols[..f.w], f.h), ends(&rows[..f.h], f.w))
        else {
            return Ok(full);
        };
        let paired = |pre: usize, post: usize| {
            pre >= 4 && post >= 4 && pre.abs_diff(post) <= 5_usize.max((pre + post) / 10)
        };
        // Do not shrink on both axes. A central textured subject on a
        // nearly black frame is not a new analysis rectangle. The native
        // V2 decoder supplies an already fitted unpadded rectangle, but
        // direct luma callers or authored bars can still contain padding.
        if paired(l, f.w - r) && t <= f.h / 16 && f.h - b <= f.h / 16 {
            Ok(Self {
                x0: l,
                x1: r,
                ..full
            })
        } else if paired(t, f.h - b) && l <= f.w / 16 && f.w - r <= f.w / 16 {
            Ok(Self {
                y0: t,
                y1: b,
                ..full
            })
        } else {
            Ok(full)
        }
    }
}

#[derive(Clone, Copy)]
struct Image<'a> {
    w: usize,
    h: usize,
    data: &'a [u8],
}

impl Image<'_> {
    #[inline]
    fn load(self, x: usize, y: usize) -> i32 {
        i32::from(self.data[y * self.w + x])
    }

    fn reduced(self, cancel: &AtomicBool) -> Result<Vec<u8>> {
        let (w, h) = (self.w / 2, self.h / 2);
        let mut out = Vec::with_capacity(w * h);
        for y in 0..h {
            if y % 16 == 0 {
                check(cancel)?;
            }
            for x in 0..w {
                let (x, y) = (x * 2, y * 2);
                let sum = self.load(x, y)
                    + self.load(x + 1, y)
                    + self.load(x, y + 1)
                    + self.load(x + 1, y + 1);
                out.push(((sum + 2) / 4) as u8);
            }
        }
        Ok(out)
    }

    #[inline]
    fn bilinear_gradient(self, point: Point) -> (f64, f64, f64) {
        let x = point.x as usize;
        let y = point.y as usize;
        let fx = point.x - x as f64;
        let fy = point.y - y as f64;
        let p00 = f64::from(self.load(x, y));
        let p10 = f64::from(self.load(x + 1, y));
        let p01 = f64::from(self.load(x, y + 1));
        let p11 = f64::from(self.load(x + 1, y + 1));
        let dx = (p10 - p00) * (1.0 - fy) + (p11 - p01) * fy;
        let dy = (p01 - p00) * (1.0 - fx) + (p11 - p10) * fx;
        (p00 * (1.0 - fy) + p01 * fy + dx * fx, dx, dy)
    }
}

fn feature_energy(f: Image<'_>, x: usize, y: usize) -> f64 {
    let (mut xx, mut xy, mut yy) = (0_i32, 0_i32, 0_i32);
    for j in y - 3..=y + 3 {
        for i in x - 3..=x + 3 {
            let dx = f.load(i + 1, j) - f.load(i - 1, j);
            let dy = f.load(i, j + 1) - f.load(i, j - 1);
            xx += dx * dx;
            xy += dx * dy;
            yy += dy * dy;
        }
    }
    let trace = f64::from(xx + yy);
    if trace == 0.0 {
        return 0.0;
    }
    // det/trace is a cheap lower bound on the smaller eigenvalue.
    // A long edge or striped aperture supplies no reliable 2D match.
    (f64::from(xx) * f64::from(yy) - f64::from(xy).powi(2)) / (trace * 49.0)
}

fn features(
    f: Image<'_>,
    bounds: Bounds,
    region: FitRegion,
    cancel: &AtomicBool,
) -> Result<Vec<(usize, usize)>> {
    let mut out = Vec::with_capacity(GRID_X * GRID_Y);
    let margin = 7;
    if bounds.w() < 2 * margin + GRID_X || bounds.h() < 2 * margin + GRID_Y {
        return Ok(out);
    }
    let x0 = bounds.x0 + margin;
    let y0 = bounds.y0 + margin;
    let w = bounds.w() - 2 * margin;
    let h = bounds.h() - 2 * margin;
    for j in 0..GRID_Y {
        check(cancel)?;
        for i in 0..GRID_X {
            let mut best = None;
            let mut strength = 52.0;
            for y in ((y0 + j * h / GRID_Y)..(y0 + (j + 1) * h / GRID_Y)).step_by(3) {
                for x in ((x0 + i * w / GRID_X)..(x0 + (i + 1) * w / GRID_X)).step_by(3) {
                    // A half-resolution radius-three patch reads a
                    // 14×14 full-resolution footprint. Its true center
                    // differs by half a pixel from the integer feature.
                    if !region.patch(
                        bounds,
                        (2 * (x / 2)) as f64 + 0.5,
                        (2 * (y / 2)) as f64 + 0.5,
                        6.5,
                    ) {
                        continue;
                    }
                    let value = feature_energy(f, x, y);
                    if value > strength {
                        best = Some((x, y));
                        strength = value;
                    }
                }
            }
            if let Some(point) = best {
                out.push(point);
            }
        }
    }
    Ok(out)
}

struct Patch<const N: usize> {
    reference: [i32; N],
    sum: i32,
    energy: i32,
}

impl<const N: usize> Patch<N> {
    fn extract<const R: usize>(f: Image<'_>, x: usize, y: usize) -> Option<Self> {
        let mut reference = [0; N];
        let mut at = 0;
        let (mut sum, mut sq) = (0, 0);
        for j in y - R..=y + R {
            for i in x - R..=x + R {
                let p = f.load(i, j);
                reference[at] = p;
                at += 1;
                sum += p;
                sq += p * p;
            }
        }
        let n = N as i32;
        let energy = n * sq - sum * sum;
        (energy >= (7 * n).pow(2)).then_some(Self {
            reference,
            sum,
            energy,
        })
    }

    #[inline]
    fn score<const R: usize>(&self, f: Image<'_>, x: usize, y: usize) -> f32 {
        let mut at = 0;
        let (mut sum, mut sq, mut dot) = (0_i32, 0_i32, 0_i32);
        for j in y - R..=y + R {
            let start = j * f.w + x - R;
            for &raw in &f.data[start..start + (2 * R + 1)] {
                let p = i32::from(raw);
                sum += p;
                sq += p * p;
                dot += p * self.reference[at];
                at += 1;
            }
        }
        let n = N as i32;
        let energy = n * sq - sum * sum;
        if energy < (6 * n).pow(2) {
            return -1.0;
        }
        (n * dot - self.sum * sum) as f32 / ((self.energy as f32 * energy as f32).sqrt())
    }
}

#[derive(Clone, Copy)]
struct Peak {
    x: usize,
    y: usize,
    score: f32,
}

fn fine_peak(
    patch: &Patch<49>,
    image: Image<'_>,
    b: Bounds,
    x: i32,
    y: i32,
    radius: i32,
    perimeter: Option<Bounds>,
) -> Option<Peak> {
    let mut best = None;
    for j in (y - radius).max((b.y0 + FINE_R + 1) as i32)
        ..=(y + radius).min((b.y1 as i32) - FINE_R as i32 - 2)
    {
        for i in (x - radius).max((b.x0 + FINE_R + 1) as i32)
            ..=(x + radius).min((b.x1 as i32) - FINE_R as i32 - 2)
        {
            let (x, y) = (i as usize, j as usize);
            if perimeter.is_some_and(|bounds| {
                !bounds.perimeter_patch(x as f64, y as f64, (FINE_R + 1) as f64)
            }) {
                continue;
            }
            let score = patch.score::<FINE_R>(image, x, y);
            if best.is_none_or(|p: Peak| score > p.score) {
                best = Some(Peak { x, y, score });
            }
        }
    }
    best
}

fn refine_peak(patch: &Patch<49>, f: Image<'_>, p: Peak) -> Point {
    let c = f64::from(p.score);
    let score = |x, y| f64::from(patch.score::<FINE_R>(f, x, y));
    let (l, r) = (score(p.x - 1, p.y), score(p.x + 1, p.y));
    let (u, d) = (score(p.x, p.y - 1), score(p.x, p.y + 1));
    let hxx = l + r - 2.0 * c;
    let hyy = u + d - 2.0 * c;
    let hxy = (score(p.x + 1, p.y + 1) + score(p.x - 1, p.y - 1)
        - score(p.x + 1, p.y - 1)
        - score(p.x - 1, p.y + 1))
        * 0.25;
    let determinant = hxx * hyy - hxy * hxy;
    let (mut sx, mut sy) = (0.0, 0.0);
    if hxx < -0.001 && hyy < -0.001 && determinant > 0.0001 {
        let (gx, gy) = ((r - l) * 0.5, (d - u) * 0.5);
        sx = ((hxy * gy - hyy * gx) / determinant).clamp(-0.65, 0.65);
        sy = ((hxy * gx - hxx * gy) / determinant).clamp(-0.65, 0.65);
    }
    Point {
        x: p.x as f64 + sx,
        y: p.y as f64 + sy,
    }
}

struct Matcher<'a> {
    a: Image<'a>,
    b: Image<'a>,
    half_a: Image<'a>,
    half_b: Image<'a>,
    source: Bounds,
    target: Bounds,
    region: FitRegion,
    center: Point,
}

#[derive(Clone, Copy, Debug)]
struct Pair {
    p: Point,
    q: Point,
    score: f64,
}

impl Matcher<'_> {
    fn correspondence(
        &self,
        x: usize,
        y: usize,
        grid: &mut Vec<Peak>,
        cancel: &AtomicBool,
    ) -> Result<Option<Pair>> {
        let (hx, hy) = (x / 2, y / 2);
        let Some(coarse) = Patch::<49>::extract::<COARSE_R>(self.half_a, hx, hy) else {
            return Ok(None);
        };
        let Some(fine) = Patch::<49>::extract::<FINE_R>(self.a, x, y) else {
            return Ok(None);
        };
        let b = self.target.at_half();
        let rx = (self.target.w() / 6).clamp(5, 22);
        let ry = (self.target.h() / 6).clamp(5, 16);
        grid.clear();
        for j in hy.saturating_sub(ry).max(b.y0 + COARSE_R)
            ..=(hy + ry).min(b.y1.saturating_sub(COARSE_R + 1))
        {
            if j % 8 == 0 {
                check(cancel)?;
            }
            for i in hx.saturating_sub(rx).max(b.x0 + COARSE_R)
                ..=(hx + rx).min(b.x1.saturating_sub(COARSE_R + 1))
            {
                // Match only donors whose upsampled coarse patch
                // footprint is in the target perimeter too.
                if !self
                    .region
                    .patch(self.target, 2.0 * i as f64 + 0.5, 2.0 * j as f64 + 0.5, 6.5)
                {
                    continue;
                }
                let score = coarse.score::<COARSE_R>(self.half_b, i, j);
                if score >= 0.62 {
                    grid.push(Peak { x: i, y: j, score });
                }
            }
        }
        let mut proposals: [Option<Peak>; 3] = [None; 3];
        let mut previous = [None; 3];
        for k in 0..proposals.len() {
            let Some(p) = grid
                .iter()
                .copied()
                .filter(|p| {
                    previous
                        .iter()
                        .flatten()
                        .all(|q: &Peak| p.x.abs_diff(q.x).max(p.y.abs_diff(q.y)) > 2)
                })
                .max_by(|a, b| a.score.total_cmp(&b.score))
            else {
                break;
            };
            previous[k] = Some(p);
            let fine_x = (2 * p.x + (x & 1)) as i32;
            let fine_y = (2 * p.y + (y & 1)) as i32;
            proposals[k] = fine_peak(
                &fine,
                self.b,
                self.target,
                fine_x,
                fine_y,
                2,
                (self.region == FitRegion::Perimeter).then_some(self.target),
            );
        }
        let Some(p) = proposals
            .iter()
            .flatten()
            .copied()
            .max_by(|a, b| a.score.total_cmp(&b.score))
        else {
            return Ok(None);
        };
        if p.score < 0.80
            || proposals
                .iter()
                .flatten()
                .any(|q| p.x.abs_diff(q.x).max(p.y.abs_diff(q.y)) > 2 && q.score > p.score - 0.065)
        {
            return Ok(None);
        }
        let Some(backward) = Patch::<49>::extract::<FINE_R>(self.b, p.x, p.y) else {
            return Ok(None);
        };
        let source = Bounds {
            x0: 0,
            x1: self.a.w,
            y0: 0,
            y1: self.a.h,
        };
        let Some(back) = fine_peak(
            &backward,
            self.a,
            source,
            x as i32,
            y as i32,
            2,
            (self.region == FitRegion::Perimeter).then_some(self.source),
        ) else {
            return Ok(None);
        };
        let back_sub = refine_peak(&backward, self.a, back);
        if back.score < 0.79
            || back_sub.distance2(Point {
                x: x as f64,
                y: y as f64,
            }) > 1.3_f64.powi(2)
        {
            return Ok(None);
        }
        let q = refine_peak(&fine, self.b, p);
        Ok(Some(Pair {
            p: Point {
                x: x as f64 - self.center.x,
                y: y as f64 - self.center.y,
            },
            q: Point {
                x: q.x - self.center.x,
                y: q.y - self.center.y,
            },
            score: f64::from(p.score.min(back.score)),
        }))
    }
}

fn two_pairs(a: Pair, b: Pair, baseline2: f64) -> Option<Similarity> {
    let x = b.p.x - a.p.x;
    let y = b.p.y - a.p.y;
    let u = b.q.x - a.q.x;
    let v = b.q.y - a.q.y;
    let n = x * x + y * y;
    if n < baseline2 {
        return None;
    }
    let a0 = (u * x + v * y) / n;
    let b0 = (v * x - u * y) / n;
    let m = Similarity {
        a: a0,
        b: b0,
        tx: a.q.x - a0 * a.p.x + b0 * a.p.y,
        ty: a.q.y - b0 * a.p.x - a0 * a.p.y,
    };
    m.pair_bound().then_some(m)
}

fn refit(pairs: &[Pair], m: Similarity, radius: f64) -> Option<Similarity> {
    let weight = |p: &Pair| {
        let d2 = m.at(p.p).distance2(p.q);
        if d2 > radius * radius {
            0.0
        } else {
            p.score / (1.0 + 0.25 * d2)
        }
    };
    let (mut sum, mut p, mut q) = (0.0, Point::default(), Point::default());
    for pair in pairs {
        let w = weight(pair);
        sum += w;
        p.x += w * pair.p.x;
        p.y += w * pair.p.y;
        q.x += w * pair.q.x;
        q.y += w * pair.q.y;
    }
    if sum <= 0.0 {
        return None;
    }
    p.x /= sum;
    p.y /= sum;
    q.x /= sum;
    q.y /= sum;
    let (mut dot, mut cross, mut length) = (0.0, 0.0, 0.0);
    for pair in pairs {
        let (x, y, u, v) = (
            pair.p.x - p.x,
            pair.p.y - p.y,
            pair.q.x - q.x,
            pair.q.y - q.y,
        );
        let w = weight(pair);
        dot += w * (x * u + y * v);
        cross += w * (x * v - y * u);
        length += w * (x * x + y * y);
    }
    if length <= 1.0 {
        return None;
    }
    let (a, b) = (dot / length, cross / length);
    let estimate = Similarity {
        a,
        b,
        tx: q.x - a * p.x + b * p.y,
        ty: q.y - b * p.x - a * p.y,
    };
    estimate.pair_bound().then_some(estimate)
}

fn support(
    pairs: &[Pair],
    estimate: Similarity,
    bounds: Bounds,
    center: Point,
) -> Option<(Vec<Pair>, f64)> {
    let mut good = Vec::with_capacity(pairs.len());
    let mut quadrants = [0_usize; 4];
    let mut sides = [0_usize; 4];
    let (mut ncc, mut error) = (0.0, 0.0);
    for &pair in pairs {
        let e = estimate.at(pair.p).distance2(pair.q);
        if e > INLIER_RADIUS * INLIER_RADIUS {
            continue;
        }
        let x = (pair.p.x + center.x - bounds.x0 as f64) / bounds.w() as f64;
        let y = (pair.p.y + center.y - bounds.y0 as f64) / bounds.h() as f64;
        quadrants[usize::from(x >= 0.5) + 2 * usize::from(y >= 0.5)] += 1;
        sides[0] += usize::from(x <= 0.23);
        sides[1] += usize::from(x >= 0.77);
        sides[2] += usize::from(y <= 0.24);
        sides[3] += usize::from(y >= 0.76);
        good.push(pair);
        ncc += pair.score;
        error += e;
    }
    let n = good.len();
    if n < MIN_SUPPORT
        || n * 100 < pairs.len() * 55
        || quadrants.iter().filter(|&&n| n >= 2).count() < 3
        || sides.contains(&0)
    {
        return None;
    }
    let confidence = (0.23 * (n as f64 / pairs.len() as f64)
        + 0.36 * (n as f64 / 30.0).min(1.0)
        + 0.38 * ncc / n as f64
        - 0.12 * (error / n as f64).sqrt())
    .clamp(0.05, 1.0);
    Some((good, confidence))
}

fn sides(pairs: &[Pair], bounds: Bounds, center: Point, donor: bool) -> [usize; 4] {
    let mut result = [0; 4];
    for pair in pairs {
        if let Some(side) = bounds.exclusive_side(if donor { pair.q } else { pair.p }, center) {
            result[side] += 1;
        }
    }
    result
}

fn perimeter_support(inliers: &[Pair], source: Bounds, target: Bounds, center: Point) -> bool {
    !sides(inliers, source, center, false).contains(&0)
        && !sides(inliers, target, center, true).contains(&0)
}

fn competing_perimeter_motion(
    pairs: &[Pair],
    inliers: &[Pair],
    accepted: Similarity,
    source: Bounds,
    center: Point,
    cancel: &AtomicBool,
) -> Result<bool> {
    // Look only at distinctly dissenting correspondences, never count a
    // near-duplicate hypothesis as another motion. Each Q was already
    // forward/back checked against its own source perimeter.
    let rejected: Vec<_> = pairs
        .iter()
        .copied()
        .filter(|pair| accepted.at(pair.p).distance2(pair.q) > 2.25_f64.powi(2))
        .collect();
    if rejected.len() < 3 {
        return Ok(false);
    }
    let winning_sides = sides(inliers, source, center, false);
    let extent = source.w().min(source.h()) as f64;
    let baseline2 = (extent * 0.13).max(8.0).powi(2);
    for (i, &p) in rejected.iter().enumerate() {
        check(cancel)?;
        for &q in &rejected[i + 1..] {
            let Some(alternate) = two_pairs(p, q, baseline2) else {
                continue;
            };
            let mut count = 0;
            let mut votes = [0; 4];
            for pair in &rejected {
                if alternate.at(pair.p).distance2(pair.q) <= 1.5_f64.powi(2) {
                    count += 1;
                    if let Some(side) = source.exclusive_side(pair.p, center) {
                        votes[side] += 1;
                    }
                }
            }
            // Either broad comparable dissent, or a spatially separated
            // contrary majority on an actual side (not an isolated
            // corner or a handful of uncorrelated outlier samples).
            if (count >= 5
                && count * 100 >= inliers.len() * 60
                && votes.iter().filter(|&&n| n >= 1).count() >= 2)
                || (0..4).any(|side| votes[side] >= 3 && votes[side] > winning_sides[side])
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn solve(mut m: [[f64; 5]; 4]) -> Option<[f64; 4]> {
    for c in 0..4 {
        let pivot = (c..4).max_by(|&a, &b| m[a][c].abs().total_cmp(&m[b][c].abs()))?;
        if m[pivot][c].abs() < 1.0e-5 {
            return None;
        }
        m.swap(c, pivot);
        let diagonal = m[c][c];
        for k in c..5 {
            m[c][k] /= diagonal;
        }
        for i in 0..4 {
            if i == c {
                continue;
            }
            let factor = m[i][c];
            for k in c..5 {
                m[i][k] -= factor * m[c][k];
            }
        }
    }
    Some([m[0][4], m[1][4], m[2][4], m[3][4]])
}

// Photometric refinement is limited to neighborhoods of already agreed
// matches. Subtract each patch's mean residual (exposure invariance), then
// Huber downweight remaining re-sampling noise and small moving objects.
fn photometric(
    a: Image<'_>,
    b: Image<'_>,
    target: Bounds,
    region: FitRegion,
    center: Point,
    patches: &[Pair],
    m: Similarity,
    norm: f64,
) -> Option<(f64, [[f64; 5]; 4])> {
    let mut system = [[0.0; 5]; 4];
    let mut cost = 0.0;
    for pair in patches {
        let mut rows = [[0.0; 5]; 25];
        let mut mean = [0.0; 5];
        let mut i = 0;
        for dy in -2..=2 {
            for dx in -2..=2 {
                let p = Point {
                    x: pair.p.x + f64::from(dx),
                    y: pair.p.y + f64::from(dy),
                };
                let q = m.at(p);
                let absolute = Point {
                    x: q.x + center.x,
                    y: q.y + center.y,
                };
                if absolute.x < target.x0 as f64
                    || absolute.y < target.y0 as f64
                    || absolute.x >= (target.x1 - 1) as f64
                    || absolute.y >= (target.y1 - 1) as f64
                    || !region.patch(target, absolute.x, absolute.y, 1.0)
                {
                    return None;
                }
                let (raw, gx, gy) = b.bilinear_gradient(absolute);
                rows[i] = [
                    gx,
                    gy,
                    (gx * p.x + gy * p.y) / norm,
                    (gy * p.x - gx * p.y) / norm,
                    raw - f64::from(a.load((p.x + center.x) as usize, (p.y + center.y) as usize)),
                ];
                for (avg, value) in mean.iter_mut().zip(rows[i]) {
                    *avg += value / 25.0;
                }
                i += 1;
            }
        }
        for mut row in rows {
            for (v, avg) in row.iter_mut().zip(mean) {
                *v -= avg;
            }
            let residue = row[4].abs();
            let w = 1.0_f64.min(10.0 / residue.max(0.0001));
            cost += if residue <= 10.0 {
                0.5 * residue * residue
            } else {
                10.0 * (residue - 5.0)
            };
            for i in 0..4 {
                for j in 0..4 {
                    system[i][j] += row[i] * row[j] * w;
                }
                system[i][4] -= row[i] * row[4] * w;
            }
        }
    }
    Some((cost, system))
}

fn refine_model(
    a: Image<'_>,
    b: Image<'_>,
    target: Bounds,
    region: FitRegion,
    center: Point,
    matches: &[Pair],
    start: Similarity,
    cancel: &AtomicBool,
) -> Result<Similarity> {
    let norm = center.x.max(center.y).max(1.0);
    let mut m = start;
    // Bound total optimization to seven local steps; every line search
    // reuses the same support so it cannot "improve" by dropping a region.
    for _ in 0..7 {
        check(cancel)?;
        let Some((cost, matrix)) = photometric(a, b, target, region, center, matches, m, norm)
        else {
            break;
        };
        let Some(step) = solve(matrix) else {
            break;
        };
        let size = step[0].hypot(step[1]) + step[2].hypot(step[3]);
        if size < 0.002 {
            break;
        }
        let cap = 1.0_f64.min(0.85 / size);
        let mut accepted = false;
        for factor in [cap, cap * 0.5, cap * 0.25] {
            let proposal = Similarity {
                a: m.a + factor * step[2] / norm,
                b: m.b + factor * step[3] / norm,
                tx: m.tx + factor * step[0],
                ty: m.ty + factor * step[1],
            };
            if proposal.pair_bound()
                && photometric(a, b, target, region, center, matches, proposal, norm)
                    .is_some_and(|(new_cost, _)| new_cost + 1.0e-7 < cost)
            {
                m = proposal;
                accepted = true;
                break;
            }
        }
        if !accepted {
            break;
        }
    }
    Ok(m)
}

fn same_perimeter(a: Image<'_>, b: Image<'_>, bounds: Bounds, cancel: &AtomicBool) -> Result<bool> {
    for y in bounds.y0..bounds.y1 {
        if y % 24 == 0 {
            check(cancel)?;
        }
        for x in bounds.x0..bounds.x1 {
            if bounds.perimeter_patch(x as f64, y as f64, 0.0) && a.load(x, y) != b.load(x, y) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn estimate(
    a: Image<'_>,
    b: Image<'_>,
    region: FitRegion,
    cancel: &AtomicBool,
) -> Result<Option<(Similarity, f32)>> {
    let (source, target) = (Bounds::detect(a, cancel)?, Bounds::detect(b, cancel)?);
    if source.w() < 24 || source.h() < 24 || target.w() < 24 || target.h() < 24 {
        return Ok(None);
    }
    let points = features(a, source, region, cancel)?;
    if points.len() < MIN_SUPPORT {
        return Ok(None);
    }
    let ah = a.reduced(cancel)?;
    let bh = b.reduced(cancel)?;
    let center = Point {
        x: (a.w - 1) as f64 * 0.5,
        y: (a.h - 1) as f64 * 0.5,
    };
    let mk = Matcher {
        a,
        b,
        center,
        source,
        target,
        region,
        half_a: Image {
            w: a.w / 2,
            h: a.h / 2,
            data: &ah,
        },
        half_b: Image {
            w: b.w / 2,
            h: b.h / 2,
            data: &bh,
        },
    };
    let mut proposals = Vec::with_capacity(45 * 33);
    let mut pairs = Vec::with_capacity(points.len());
    for (x, y) in points {
        check(cancel)?;
        if let Some(pair) = mk.correspondence(x, y, &mut proposals, cancel)? {
            pairs.push(pair);
        }
    }
    if pairs.len() < MIN_SUPPORT {
        return Ok(None);
    }
    let baseline = (source.w().min(source.h()) as f64 * 0.22).max(8.0);
    let mut best = None;
    let mut best_score = (0_usize, f64::INFINITY);
    // At most 48*47/2 hypotheses; deterministic, no seed or global state.
    for (i, &p) in pairs.iter().enumerate() {
        check(cancel)?;
        for &q in &pairs[i + 1..] {
            let Some(guess) = two_pairs(p, q, baseline * baseline) else {
                continue;
            };
            let mut score = (0, 0.0);
            for pair in &pairs {
                let error = guess.at(pair.p).distance2(pair.q);
                if error <= INLIER_RADIUS * INLIER_RADIUS {
                    score.0 += 1;
                    score.1 += error;
                }
            }
            if score.0 > best_score.0 || (score.0 == best_score.0 && score.1 < best_score.1) {
                best_score = score;
                best = Some(guess);
            }
        }
    }
    let Some(first) = best
        .and_then(|m| refit(&pairs, m, INLIER_RADIUS))
        .and_then(|m| refit(&pairs, m, 1.5))
    else {
        return Ok(None);
    };
    let Some((inliers, steady)) = support(&pairs, first, source, center) else {
        return Ok(None);
    };
    if region == FitRegion::Perimeter && !perimeter_support(&inliers, source, target, center) {
        return Ok(None);
    }
    let corrected = refine_model(a, b, target, region, center, &inliers, first, cancel)?;
    let (fit, confidence, final_inliers) =
        if let Some((new_support, confidence)) = support(&pairs, corrected, source, center) {
            if new_support.len() + 2 >= inliers.len()
                && (region == FitRegion::Full
                    || perimeter_support(&new_support, source, target, center))
            {
                (corrected, confidence, new_support)
            } else {
                (first, steady, inliers)
            }
        } else {
            (first, steady, inliers)
        };
    if region == FitRegion::Perimeter
        && competing_perimeter_motion(&pairs, &final_inliers, fit, source, center, cancel)?
    {
        return Ok(None);
    }
    let fit = if region == FitRegion::Perimeter
        && source == target
        && same_perimeter(a, b, source, cancel)?
    {
        // A textured, bit-identical perimeter is exact measured zero;
        // excluded center pixels do not decide whether to snap to zero.
        Similarity::ID
    } else {
        fit
    };
    Ok(Some((fit, confidence as f32)))
}

fn widespread_change(a: Image<'_>, b: Image<'_>) -> bool {
    // Exposure-corrected sparse sample. This is a cut hint only when no
    // reliable correspondence model exists; an extreme move may qualify.
    let mut residual = [0_i32; 16 * 10];
    let mut total = 0;
    for j in 0..10 {
        for i in 0..16 {
            let x = (i * 2 + 1) * a.w / 32;
            let y = (j * 2 + 1) * a.h / 20;
            let v = b.load(x, y) - a.load(x, y);
            residual[j * 16 + i] = v;
            total += v;
        }
    }
    let mean = total / 160;
    let mut all = 0_u32;
    let mut regions = [0_u8; 4];
    for (i, &v) in residual.iter().enumerate() {
        let absolute = (v - mean).unsigned_abs();
        all += absolute;
        if absolute >= 32 {
            regions[usize::from(i % 16 >= 8) + 2 * usize::from(i / 16 >= 5)] += 1;
        }
    }
    all >= 160 * 27 && regions.iter().filter(|&&n| n >= 14).count() >= 3
}

/// Stabilization-specific anchored measurement: no legacy cadence, path
/// accumulation, or hold on failure. The underlying four-edge matcher is
/// exactly the same one used by the existing Background analysis.
pub(crate) fn fit_stabilize_perimeter_pair(
    width: u32,
    height: u32,
    anchor: &[u8],
    current: &[u8],
    cancel: &AtomicBool,
) -> Result<([f64; 2], f32)> {
    check(cancel)?;
    let (w, h) = (width as usize, height as usize);
    ensure!(
        (64..=MAX_WIDTH).contains(&w)
            && (64..=MAX_HEIGHT).contains(&h)
            && w % 2 == 0
            && h % 2 == 0
            && anchor.len() == w * h
            && current.len() == w * h,
        "Неверный квадратнопиксельный растр анализа стабилизации"
    );
    let model = estimate(
        Image { w, h, data: anchor },
        Image {
            w,
            h,
            data: current,
        },
        FitRegion::Perimeter,
        cancel,
    )?;
    check(cancel)?;
    let Some((pose, confidence)) = model else {
        anyhow::bail!("Не совпали независимые участки четырёх краёв с первым кадром; возможна смена сцены или неоднозначное движение");
    };
    ensure!(
        confidence >= 0.55,
        "Слабое согласие краёв с первым кадром: {confidence:.3} < 0.550"
    );
    let (log_zoom, roll) = (pose.log_zoom(), pose.roll());
    ensure!(
        pose.tx.is_finite() && pose.ty.is_finite() && log_zoom.abs() <= 0.035 && roll.abs() <= 1.5,
        "Движение не сводится к XY: log₂ масштаба {log_zoom:.4}, поворот {roll:.2}°"
    );
    Ok(([pose.tx, pose.ty], confidence))
}

/// Fit adjacent decoded frames and compose accepted steps in forward order.
/// Translation is normalized to the full analyzed axes, only after composing
/// in square pixels. A refused pair contributes no transform; the next pair
/// still compares its own adjacent frames (never across a cut).
pub fn fit(decoded: &DecodedMotion, cancel: &AtomicBool) -> Result<MotionProfile> {
    fit_with_clock(decoded, None, FitRegion::Full, cancel)
}

/// Analyze the actual ordered selected pictures. A long observation gap is
/// unknown motion, not an implied step or a neighboring shot classification.
/// It holds the accumulated pose and the next pair starts at the new frame.
pub fn fit_pts(decoded: &DecodedMotionPts, cancel: &AtomicBool) -> Result<MotionProfile> {
    fit_observed(decoded, FitRegion::Full, cancel)
}

/// Fit one geometric background hypothesis using only independent outer
/// strips of the same PTS-selected pictures. A center or a single edge
/// never supplies motion. Insufficient/contradictory support is held as
/// Unreliable rather than diagnosing a cut from the excluded subject.
pub fn fit_background_pts(
    decoded: &DecodedMotionPts,
    cancel: &AtomicBool,
) -> Result<MotionProfile> {
    fit_observed(decoded, FitRegion::Perimeter, cancel)
}

fn fit_observed(
    decoded: &DecodedMotionPts,
    region: FitRegion,
    cancel: &AtomicBool,
) -> Result<MotionProfile> {
    check(cancel)?;
    ensure!(
        decoded.pts.len() == decoded.decoded.frames.len(),
        "Motion PTS count does not match the decoded frame count"
    );
    let clock = MotionSourceClock::from_observed_pts(
        decoded.time_base_num,
        decoded.time_base_den,
        &decoded.pts,
    )?;
    fit_with_clock(&decoded.decoded, Some(clock), region, cancel)
}

fn fit_with_clock(
    decoded: &DecodedMotion,
    source_clock: Option<MotionSourceClock>,
    region: FitRegion,
    cancel: &AtomicBool,
) -> Result<MotionProfile> {
    check(cancel)?;
    let (w, h) = (decoded.width as usize, decoded.height as usize);
    ensure!(
        (1..=MAX_WIDTH).contains(&w) && (1..=MAX_HEIGHT).contains(&h),
        "Motion similarity frames must fit within {MAX_WIDTH}×{MAX_HEIGHT}"
    );
    ensure!(
        (1..=MAX_FPS).contains(&decoded.fps),
        "Motion sampling rate must be in 1–{MAX_FPS} FPS"
    );
    let n = decoded.frames.len();
    ensure!(
        (2..=MAX_MOTION_SAMPLES).contains(&n),
        "Motion analysis needs 2–{MAX_MOTION_SAMPLES} sampled frames"
    );
    let sample_ms = |i: usize| {
        source_clock.as_ref().map_or_else(
            || (i as u32 * 1000 + decoded.fps / 2) / decoded.fps,
            |clock| clock.display_ms(i),
        )
    };
    ensure!(
        sample_ms(n - 1) <= MAX_MOTION_MS,
        "Motion samples must fit the first {MAX_MOTION_MS} ms"
    );
    if source_clock.is_some() {
        ensure!(
            (1..n).all(|i| sample_ms(i - 1) < sample_ms(i)),
            "Observed motion PTS do not have distinct rounded display milliseconds"
        );
    }
    ensure!(
        decoded.frames.iter().all(|f| f.len() == w * h),
        "Motion similarity requires exact luma frame lengths"
    );
    let mut path = Similarity::ID;
    let mut samples = Vec::with_capacity(n);
    let mut similarity = Vec::with_capacity(n);
    samples.push(MotionSample {
        at_ms: 0,
        x: 0.0,
        y: 0.0,
        confidence: 1.0,
        quality: MotionQuality::Anchor,
    });
    similarity.push(SimilaritySample {
        log2_zoom: 0.0,
        roll_deg: 0.0,
    });
    let image = |data| Image { w, h, data };
    for (i, pair) in decoded.frames.windows(2).enumerate() {
        check(cancel)?;
        let a = image(pair[0].as_slice());
        let b = image(pair[1].as_slice());
        let mut quality = MotionQuality::Unreliable;
        let mut confidence = 0.0;
        if source_clock
            .as_ref()
            .is_none_or(|clock| clock.gap_at_most_ms(i, i + 1, MAX_OBSERVED_GAP_MS))
        {
            if let Some((step, evidence)) = estimate(a, b, region, cancel)? {
                let next = path.then(if region == FitRegion::Full && a.data == b.data {
                    Similarity::ID
                } else {
                    step
                });
                if (next.tx / w as f64).abs() <= f64::from(MAX_MOTION_AXIS)
                    && (next.ty / h as f64).abs() <= f64::from(MAX_MOTION_AXIS)
                    && next.log_zoom().abs() <= MAX_LOG2
                    && next.roll().abs() <= MAX_ROLL
                {
                    path = next;
                    quality = MotionQuality::Measured;
                    confidence = evidence;
                }
            } else if region == FitRegion::Full && w >= 24 && h >= 24 && widespread_change(a, b) {
                quality = MotionQuality::Cut;
            }
        }
        samples.push(MotionSample {
            at_ms: sample_ms(i + 1),
            x: (path.tx / w as f64) as f32,
            y: (path.ty / h as f64) as f32,
            confidence,
            quality,
        });
        similarity.push(SimilaritySample {
            log2_zoom: path.log_zoom() as f32,
            roll_deg: path.roll() as f32,
        });
    }
    check(cancel)?;
    Ok(MotionProfile {
        samples,
        similarity: Some(MotionSimilarity {
            samples: similarity,
            translation_enabled: true,
            zoom_enabled: true,
            roll_enabled: true,
            source_clock,
        }),
    })
}

#[cfg(test)]
mod background_tests {
    use super::*;

    const W: usize = 288;
    const H: usize = 168;
    const PTS: [i64; 11] = [19, 102, 201, 270, 368, 452, 528, 626, 699, 782, 871];

    fn cell(x: i32, y: i32, seed: u32) -> f64 {
        let mut v =
            seed ^ (x as u32).wrapping_mul(3_194_613_671) ^ (y as u32).wrapping_mul(2_060_506_853);
        v = (v ^ (v >> 15)).wrapping_mul(2_654_435_761);
        v = (v ^ (v >> 13)).wrapping_mul(1_597_334_677);
        f64::from((v ^ (v >> 17)) & 255)
    }

    fn raster_texture(x: f64, y: f64, seed: u32) -> f64 {
        let layer = |x: f64, y: f64, frequency: f64, seed| {
            let (x, y) = (x / frequency, y / frequency);
            let (i, j) = (x.floor() as i32, y.floor() as i32);
            let (u, v) = (x - f64::from(i), y - f64::from(j));
            let row = |j| (1.0 - u) * cell(i, j, seed) + u * cell(i + 1, j, seed);
            (1.0 - v) * row(j) + v * row(j + 1)
        };
        18.0 + 0.62 * layer(x, y, 3.8, seed)
            + 0.29 * layer(x + 0.21 * y, y - 0.18 * x, 8.7, seed ^ 0x791b_003d)
    }

    fn physical(
        index: usize,
        moving_background: bool,
        inset: usize,
        seed: u32,
        edge_mask: u8,
    ) -> Vec<u8> {
        let time = index as f64;
        let (cx, cy) = ((W - 1) as f64 / 2.0, (H - 1) as f64 / 2.0);
        let (dx, dy, log2_zoom, angle) = if moving_background {
            (1.32 * time, -0.73 * time, 0.0025 * time, 0.29 * time)
        } else {
            (0.0, 0.0, 0.0, 0.0)
        };
        let (s, c) = angle.to_radians().sin_cos();
        let k = log2_zoom.exp2();
        let mut out = Vec::with_capacity(W * H);
        for y in 0..H {
            for x in 0..W {
                if y < inset || y >= H - inset {
                    out.push(5);
                    continue;
                }
                let (px, py) = (x as f64 - cx - dx, y as f64 - cy - dy);
                let (u, v) = ((px * c + py * s) / k, (-px * s + py * c) / k);
                let is_textured = (edge_mask & 1 != 0 && x < 72)
                    || (edge_mask & 2 != 0 && x >= W - 72)
                    || (edge_mask & 4 != 0 && y < 48)
                    || (edge_mask & 8 != 0 && y >= H - 48)
                    || edge_mask == 15;
                let mut luma = if is_textured {
                    raster_texture(u, v, seed)
                } else {
                    107.0
                };
                // A contrasting independent plane sliding against the true
                // camera, wholly within the excluded region of both frames.
                let ox = x as f64 - cx + 3.9 * time - 22.0;
                let oy = y as f64 - cy + (0.6 * time).sin() * 3.0;
                if ox.abs() < 44.0 && oy.abs() < 33.0 {
                    luma = 33.0 + 0.94 * raster_texture(ox, oy, seed ^ 0x1457_081d);
                }
                let bias = (2.0 * time).sin() * 7.0;
                out.push((luma + bias).round().clamp(0.0, 255.0) as u8);
            }
        }
        out
    }

    fn decoded(frames: Vec<Vec<u8>>, at: &[i64]) -> DecodedMotionPts {
        DecodedMotionPts {
            decoded: DecodedMotion {
                width: W as u32,
                height: H as u32,
                fps: 12,
                frames,
            },
            time_base_num: 1,
            time_base_den: 1000,
            pts: at.to_vec(),
        }
    }

    #[test]
    fn background_perimeter_tracks_known_pose_under_opposing_center_exposure_and_bars() {
        let cancel = AtomicBool::new(false);
        for inset in [0, 7] {
            let frames = (0..PTS.len())
                .map(|i| physical(i, true, inset, 0x8291_0ac7, 15))
                .collect();
            let input = decoded(frames, &PTS);
            let result = fit_background_pts(&input, &cancel).unwrap();
            let exact = result.similarity.as_ref().unwrap();
            let measured = result
                .samples
                .iter()
                .filter(|s| s.quality == MotionQuality::Measured)
                .count();
            let mut sq = 0.0;
            let mut max_angle = 0.0_f64;
            let mut max_zoom = 0.0_f64;
            let mut terminal = 0.0;
            for (i, (xy, shape)) in result.samples.iter().zip(&exact.samples).enumerate() {
                let t = i as f64;
                let e = (f64::from(xy.x) * W as f64 - 1.32 * t)
                    .hypot(f64::from(xy.y) * H as f64 + 0.73 * t);
                sq += e * e;
                if i == PTS.len() - 1 {
                    terminal = e;
                }
                max_angle = max_angle.max((f64::from(shape.roll_deg) - 0.29 * t).abs());
                max_zoom = max_zoom.max((f64::from(shape.log2_zoom) - 0.0025 * t).abs());
                assert_eq!(xy.at_ms, (PTS[i] - PTS[0]) as u32);
            }
            let rms = (sq / PTS.len() as f64).sqrt();
            println!("perimeter inset={inset}: measured={measured}/10, RMS={rms:.4}px, final={terminal:.4}px, angle={max_angle:.4}deg, log2={max_zoom:.5}");
            assert!(
                measured >= 9 && rms < 1.3 && terminal < 2.2 && max_angle < 0.6 && max_zoom < 0.016
            );
            let clock = exact.source_clock.as_ref().unwrap();
            assert_eq!(clock.first_pts, PTS[0]);
            assert_eq!(clock.ticks, PTS.map(|t| (t - PTS[0]) as u64));
        }
    }

    #[test]
    fn background_distinguishes_static_texture_from_center_only_or_one_edge() {
        let cancel = AtomicBool::new(false);
        for edges in [0, 1, 3, 15] {
            let result = fit_background_pts(
                &decoded(
                    (0..6)
                        .map(|i| physical(i, false, 0, 0xa53c_d230, edges))
                        .collect(),
                    &PTS[..6],
                ),
                &cancel,
            )
            .unwrap();
            for s in &result.samples[1..] {
                assert!(
                    (f64::from(s.x) * W as f64).hypot(f64::from(s.y) * H as f64) < 0.23,
                    "static background picked the moving subject: {s:?}",
                );
                if edges == 15 {
                    assert_eq!(s.quality, MotionQuality::Measured);
                    assert!(s.confidence > 0.0);
                } else {
                    assert_eq!(s.quality, MotionQuality::Unreliable, "edge mask {edges:#b}");
                    assert_eq!(s.confidence, 0.0);
                }
            }
        }
    }

    #[test]
    fn background_unchanged_perimeter_is_exact_zero_even_with_changed_center() {
        let first = physical(0, false, 0, 0xc892_30ab, 15);
        let mut frames = vec![first.clone()];
        for f in 1..5 {
            let mut image = first.clone();
            for y in 55..113 {
                for x in 94..194 {
                    image[y * W + x] =
                        raster_texture(x as f64 - 9.0 * f as f64, y as f64, 91).round() as u8;
                }
            }
            assert_ne!(image, first);
            frames.push(image);
        }
        let profile =
            fit_background_pts(&decoded(frames, &PTS[..5]), &AtomicBool::new(false)).unwrap();
        for (sample, m) in profile.samples[1..]
            .iter()
            .zip(&profile.similarity.unwrap().samples[1..])
        {
            assert_eq!(sample.quality, MotionQuality::Measured);
            assert_eq!(
                (sample.x, sample.y, m.log2_zoom, m.roll_deg),
                (0.0, 0.0, 0.0, 0.0)
            );
            assert!(sample.confidence > 0.0);
        }
    }

    #[test]
    fn background_holds_exact_pts_gap_and_cut_and_checks_cancel_and_shape() {
        let cancel = AtomicBool::new(false);
        let frames = (0..6)
            .map(|i| physical(i, true, 0, if i < 4 { 89 } else { 981 }, 15))
            .collect();
        let mut input = decoded(frames, &[7, 90, 173, 299, 382, 465]);
        let result = fit_background_pts(&input, &cancel).unwrap();
        for i in [3, 4] {
            let (old, new) = (result.samples[i - 1], result.samples[i]);
            assert_eq!(new.quality, MotionQuality::Unreliable);
            assert_eq!(new.confidence, 0.0);
            assert_eq!((new.x, new.y), (old.x, old.y));
            let s = &result.similarity.as_ref().unwrap().samples;
            assert_eq!(
                (s[i].log2_zoom, s[i].roll_deg),
                (s[i - 1].log2_zoom, s[i - 1].roll_deg)
            );
        }
        assert_eq!(result.samples[1].quality, MotionQuality::Measured);
        assert_eq!(result.samples[5].quality, MotionQuality::Measured);
        assert!(fit_background_pts(&input, &AtomicBool::new(true)).is_err());
        input.decoded.frames[0].pop();
        assert!(fit_background_pts(&input, &cancel).is_err());
        input.pts.pop();
        assert!(fit_background_pts(&input, &cancel).is_err());
    }

    #[test]
    fn background_corners_cannot_double_vote_and_a_stable_side_can_contradict() {
        let bounds = Bounds {
            x0: 0,
            x1: 200,
            y0: 0,
            y1: 140,
        };
        let center = Point { x: 99.5, y: 69.5 };
        let pair = |x, y, dx, dy| Pair {
            p: Point {
                x: x - center.x,
                y: y - center.y,
            },
            q: Point {
                x: x - center.x + dx,
                y: y - center.y + dy,
            },
            score: 0.94,
        };
        let corner_only: Vec<_> = (0..8)
            .flat_map(|i| {
                [
                    pair(11.0 + f64::from(i), 11.0, 0.0, 0.0),
                    pair(186.0 - f64::from(i), 126.0, 0.0, 0.0),
                ]
            })
            .collect();
        assert!(!perimeter_support(&corner_only, bounds, bounds, center));
        let inliers: Vec<_> = [
            (14., 62.),
            (182., 54.),
            (180., 71.),
            (185., 89.),
            (64., 11.),
            (85., 11.),
            (109., 10.),
            (132., 12.),
            (66., 126.),
            (86., 124.),
            (110., 127.),
            (128., 124.),
        ]
        .into_iter()
        .map(|(x, y)| pair(x, y, 0.0, 0.0))
        .collect();
        assert!(perimeter_support(&inliers, bounds, bounds, center));
        let mut all = inliers.clone();
        let cancel = AtomicBool::new(false);
        all.extend([pair(14.0, 42.0, 5.0, 1.0), pair(14.0, 58.0, 5.0, 1.0)]);
        assert!(!competing_perimeter_motion(
            &all,
            &inliers,
            Similarity::ID,
            bounds,
            center,
            &cancel
        )
        .unwrap());
        all.push(pair(15.0, 84.0, 5.0, 1.0));
        assert!(competing_perimeter_motion(
            &all,
            &inliers,
            Similarity::ID,
            bounds,
            center,
            &cancel
        )
        .unwrap());
    }
}
