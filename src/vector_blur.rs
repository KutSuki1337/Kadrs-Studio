//! CPU block-motion estimation and a causal virtual shutter over current
//! pixels. The adjacent prior frame supplies geometry only, not blur colors.

use crate::motion_blur::{BlurQuality, MotionBlur};
use anyhow::{ensure, Result};
use std::sync::atomic::{AtomicBool, Ordering};

/// Bound working memory and CPU in the optional vector stage (not ordinary
/// project/render limits). This covers UHD and DCI 4K.
pub const MAX_VECTOR_PIXELS: u64 = 4096 * 2160;
const ANALYSIS_WIDTH: usize = 960;
const ANALYSIS_HEIGHT: usize = 540;
const ACTIVATION: i32 = 30;
const MAX_OFFSET: i32 = 120;

#[derive(Clone, Copy)]
struct Preset {
    block: usize,
    radius: i32,
    search_step: i32,
    sample: usize,
    taps: usize,
}

impl Preset {
    fn new(quality: BlurQuality) -> Self {
        match quality {
            BlurQuality::Fast => Self {
                block: 16,
                radius: 10,
                search_step: 2,
                sample: 3,
                taps: 5,
            },
            BlurQuality::Balanced => Self {
                block: 12,
                radius: 15,
                search_step: 3,
                sample: 2,
                taps: 7,
            },
            BlurQuality::High => Self {
                block: 10,
                radius: 21,
                search_step: 3,
                sample: 2,
                taps: 11,
            },
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Motion {
    dx: i8,
    dy: i8,
    confidence: u8,
}

impl Motion {
    #[inline]
    fn compatible(self, other: Self, tolerance: i16) -> bool {
        other.confidence != 0
            && (i16::from(self.dx) - i16::from(other.dx)).abs()
                + (i16::from(self.dy) - i16::from(other.dy)).abs()
                <= tolerance
    }
}

#[derive(Clone, Copy)]
struct Frame<'a> {
    rgb: &'a [u8],
    width: usize,
    height: usize,
}

impl Frame<'_> {
    #[inline]
    fn rgb(self, x: usize, y: usize) -> [u8; 3] {
        let p = (y * self.width + x) * 3;
        [self.rgb[p], self.rgb[p + 1], self.rgb[p + 2]]
    }

    #[inline]
    fn shifted(self, x: usize, y: usize, dx: i32, dy: i32) -> Option<[u8; 3]> {
        let px = x as i32 - dx;
        let py = y as i32 - dy;
        if px < 0 || py < 0 || px >= self.width as i32 || py >= self.height as i32 {
            return None;
        }
        Some(self.rgb(px as usize, py as usize))
    }
}

#[derive(Clone, Copy)]
struct Evidence {
    x: usize,
    y: usize,
    rgb: [u8; 3],
    stationary_error: i32,
}

#[derive(Clone, Copy, Default)]
struct Match {
    dx: i32,
    dy: i32,
    score: i32,
    inliers: usize,
}

impl Match {
    fn better(self, other: Self) -> bool {
        let length = |m: Self| m.dx * m.dx + m.dy * m.dy;
        (self.score, self.inliers, -length(self)) > (other.score, other.inliers, -length(other))
    }

    fn reliable(self, samples: usize) -> bool {
        let minimum = (samples * 27).div_ceil(100).max(3);
        (self.dx != 0 || self.dy != 0)
            && self.inliers >= minimum
            && self.score >= self.inliers as i32 * 23
    }
}

/// Blur one packed, tightly laid-out RGB24 frame. The previous frame must be
/// immediately adjacent after the clip's timing/grade stages; pass current as
/// previous on a clip boundary. Shutter angle is a fraction of that one-frame
/// displacement, and Amount mixes the result back into the original. Returns
/// an error on cancellation; callers must discard a partially written output.
pub fn blur_frame(
    current: &[u8],
    previous: &[u8],
    width: u32,
    height: u32,
    settings: &MotionBlur,
    output: &mut [u8],
    cancel: &AtomicBool,
) -> Result<()> {
    settings.validate()?;
    check_cancel(cancel)?;
    let pixels = u64::from(width) * u64::from(height);
    ensure!(
        pixels != 0 && pixels <= MAX_VECTOR_PIXELS,
        "Vector Motion Blur requires a nonempty frame of at most {MAX_VECTOR_PIXELS} pixels"
    );
    let bytes = (pixels * 3) as usize;
    ensure!(
        current.len() == bytes && previous.len() == bytes && output.len() == bytes,
        "Vector Motion Blur expects {bytes} tightly packed RGB24 bytes per frame"
    );
    let width = width as usize;
    let height = height as usize;
    if !settings.is_active() || current == previous || width < 4 || height < 4 {
        output.copy_from_slice(current);
        return Ok(());
    }

    let current = Frame {
        rgb: current,
        width,
        height,
    };
    let previous = Frame {
        rgb: previous,
        width,
        height,
    };
    let preset = Preset::new(settings.quality);
    let scale = width
        .div_ceil(ANALYSIS_WIDTH)
        .max(height.div_ceil(ANALYSIS_HEIGHT))
        .max(1);
    let aw = width.div_ceil(scale);
    let ah = height.div_ceil(scale);
    let scaled_current;
    let scaled_previous;
    let (a, b) = if scale == 1 {
        (current, previous)
    } else {
        scaled_current = downsample(current, scale, aw, ah, cancel)?;
        scaled_previous = downsample(previous, scale, aw, ah, cancel)?;
        (
            Frame {
                rgb: &scaled_current,
                width: aw,
                height: ah,
            },
            Frame {
                rgb: &scaled_previous,
                width: aw,
                height: ah,
            },
        )
    };
    let columns = aw.div_ceil(preset.block);
    let rows = ah.div_ceil(preset.block);
    let mut blocks = vec![Motion::default(); columns * rows];
    let mut points = Vec::with_capacity(preset.block * preset.block);
    let mut full_points = Vec::with_capacity(preset.block * preset.block);
    let mut active_blocks = 0usize;
    let mut credible_blocks = 0usize;
    let mut total_evidence = 0usize;
    let mut matched_evidence = 0usize;
    let analysis_radius = preset.radius.min(MAX_OFFSET / scale as i32);
    if analysis_radius == 0 {
        output.copy_from_slice(current.rgb);
        return Ok(());
    }

    for by in 0..rows {
        check_cancel(cancel)?;
        for bx in 0..columns {
            let x0 = bx * preset.block;
            let y0 = by * preset.block;
            let x1 = (x0 + preset.block).min(aw);
            let y1 = (y0 + preset.block).min(ah);
            points.clear();
            gather(a, b, x0, y0, x1, y1, preset.sample, &mut points);
            if points.len() < 3 {
                // Very small edge blocks still consult adjacent support
                // during the full-resolution pass.
                continue;
            }
            active_blocks += 1;
            total_evidence += points.len();
            let found = find_match(&points, b, analysis_radius, preset.search_step);
            if !found.reliable(points.len()) {
                continue;
            }
            credible_blocks += 1;
            matched_evidence += found.inliers;
            let mut dx = found.dx * scale as i32;
            let mut dy = found.dy * scale as i32;
            if scale > 1 {
                full_points.clear();
                for point in &points {
                    let gx = (point.x * scale + scale / 2).min(width - 1);
                    let gy = (point.y * scale + scale / 2).min(height - 1);
                    let rgb = current.rgb(gx, gy);
                    let stationary_error = difference(rgb, previous.rgb(gx, gy));
                    if stationary_error >= ACTIVATION {
                        full_points.push(Evidence {
                            x: gx,
                            y: gy,
                            rgb,
                            stationary_error,
                        });
                    }
                }
                if full_points.len() >= 3 {
                    let sub = (scale as i32 - 1).min(4);
                    let refined = refine(&full_points, previous, dx, dy, sub, MAX_OFFSET);
                    if refined.reliable(full_points.len()) {
                        dx = refined.dx;
                        dy = refined.dy;
                    }
                }
            }
            if dx != 0 || dy != 0 {
                let confidence = (60 + found.inliers * 180 / points.len()).min(240) as u8;
                blocks[by * columns + bx] = Motion {
                    dx: dx as i8,
                    dy: dy as i8,
                    confidence,
                };
            }
        }
    }
    if credible_blocks == 0
        || is_scene_cut(
            a,
            b,
            active_blocks,
            credible_blocks,
            total_evidence,
            matched_evidence,
            cancel,
        )?
    {
        output.copy_from_slice(current.rgb);
        return Ok(());
    }

    let mut moving = vec![Motion::default(); pixels as usize];
    let window = settings.shutter_degrees as f32 / 360.0;
    for y in 0..height {
        check_cancel(cancel)?;
        let ay = y / scale;
        let by = ay / preset.block;
        let near_y = adjacent(by, ay % preset.block, rows, preset.block);
        for x in 0..width {
            let ax = x / scale;
            let bx = ax / preset.block;
            let near_x = adjacent(bx, ax % preset.block, columns, preset.block);
            let candidates = [
                blocks[by * columns + bx],
                blocks[by * columns + near_x],
                blocks[near_y * columns + bx],
                blocks[near_y * columns + near_x],
            ];
            if candidates[0].confidence == 0
                && candidates[1].confidence == 0
                && candidates[2].confidence == 0
                && candidates[3].confidence == 0
            {
                continue;
            }
            let rgb = current.rgb(x, y);
            let at_rest = difference(rgb, previous.rgb(x, y));
            let mut best = Motion::default();
            let mut value = i32::MIN;
            let mut seen: [Motion; 4] = [Motion::default(); 4];
            for (index, candidate) in candidates.into_iter().enumerate() {
                if candidate.confidence == 0
                    || seen[..index].iter().any(|m| m.compatible(candidate, 0))
                {
                    continue;
                }
                seen[index] = candidate;
                let travel = f32::from(candidate.dx)
                    .abs()
                    .max(f32::from(candidate.dy).abs())
                    * window;
                if travel < 0.35 {
                    continue;
                }
                let Some(before) =
                    previous.shifted(x, y, i32::from(candidate.dx), i32::from(candidate.dy))
                else {
                    continue;
                };
                let displaced = difference(rgb, before);
                let good = displaced <= 28 + (scale.min(5) as i32) * 5;
                let improved = at_rest >= displaced + 12;
                // Uniform interiors can be visible in both frames: retain
                // only when the translated match also fits closely. On a
                // static textured surface a shifted mismatch drops support.
                if !good || (!improved && (at_rest > 18 || displaced > 17)) {
                    continue;
                }
                if !patch_support(current, previous, x, y, candidate, scale, !improved) {
                    continue;
                }
                let score =
                    i32::from(candidate.confidence) + (at_rest - displaced).min(150) - displaced;
                if score > value {
                    best = candidate;
                    value = score;
                }
            }
            moving[y * width + x] = best;
        }
    }

    let mut receivers = vec![Motion::default(); pixels as usize];
    let taps = (0..preset.taps)
        .map(|tap| window * tap as f32 / (preset.taps - 1) as f32)
        .collect::<Vec<_>>();
    // Mark potential recipients from the moving support, not all pixels
    // within a moving block. This lets blur extend beyond the object edge
    // without blurring an entire stationary textured background tile.
    for y in 0..height {
        check_cancel(cancel)?;
        for x in 0..width {
            let vector = moving[y * width + x];
            if vector.confidence == 0 {
                continue;
            }
            for &t in &taps {
                let px = x as f32 - f32::from(vector.dx) * t;
                let py = y as f32 - f32::from(vector.dy) * t;
                footprint(px, py, width, height, |i, weight| {
                    if weight > 0.015 && vector.confidence > receivers[i].confidence {
                        receivers[i] = vector;
                    }
                });
            }
        }
    }

    let amount = settings.amount as f32 / 100.0;
    let tolerance = (scale as i16).clamp(1, 4);
    for y in 0..height {
        check_cancel(cancel)?;
        for x in 0..width {
            let pos = y * width + x;
            let p = pos * 3;
            let original = [current.rgb[p], current.rgb[p + 1], current.rgb[p + 2]];
            let vector = receivers[pos];
            if vector.confidence == 0 {
                output[p..p + 3].copy_from_slice(&original);
                continue;
            }
            let mut foreground = [0.0f32; 3];
            let mut visible_bg = [0.0f32; 3];
            let mut coverage = 0.0f32;
            let mut bg_support = 0.0f32;
            let on_motion = moving[pos].confidence != 0;
            for &t in &taps {
                let px = x as f32 + f32::from(vector.dx) * t;
                let py = y as f32 + f32::from(vector.dy) * t;
                footprint(px, py, width, height, |sample, weight| {
                    let sample_motion = moving[sample];
                    let j = sample * 3;
                    if vector.compatible(sample_motion, tolerance) {
                        coverage += weight;
                        for c in 0..3 {
                            foreground[c] += f32::from(current.rgb[j + c]) * weight;
                        }
                    } else if on_motion && sample_motion.confidence == 0 {
                        bg_support += weight;
                        for c in 0..3 {
                            visible_bg[c] += f32::from(current.rgb[j + c]) * weight;
                        }
                    }
                });
            }
            let total = taps.len() as f32;
            let uncovered = (1.0 - coverage / total).clamp(0.0, 1.0);
            for c in 0..3 {
                let original = f32::from(original[c]);
                // A background pixel not hidden in the current frame stays
                // itself. Under the moving object we can only estimate the
                // unseen background from current neighboring samples.
                let bg = if on_motion && bg_support > 0.05 {
                    visible_bg[c] / bg_support
                } else {
                    original
                };
                let shutter = foreground[c] / total + bg * uncovered;
                output[p + c] = (original + amount * (shutter - original))
                    .round()
                    .clamp(0.0, 255.0) as u8;
            }
        }
    }
    Ok(())
}

#[inline]
fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Vector Motion Blur canceled"
    );
    Ok(())
}

#[inline]
fn difference(a: [u8; 3], b: [u8; 3]) -> i32 {
    i32::from(a[0].abs_diff(b[0])) + i32::from(a[1].abs_diff(b[1])) + i32::from(a[2].abs_diff(b[2]))
}

/// Confirm a local patch, not just a single accidentally similar sample.
/// This rejects false vectors in newly revealed, stationary background.
#[inline]
fn patch_support(
    a: Frame<'_>,
    b: Frame<'_>,
    x: usize,
    y: usize,
    vector: Motion,
    scale: usize,
    needs_anchor: bool,
) -> bool {
    let dx = i32::from(vector.dx);
    let dy = i32::from(vector.dy);
    let threshold = 26 + (scale.min(4) as i32) * 4;
    let mut matched = 0;
    let mut checked = 0;
    let mut motion_neighbor = false;
    for (ox, oy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
        let qx = x as i32 + ox;
        let qy = y as i32 + oy;
        if qx < 0 || qy < 0 || qx >= a.width as i32 || qy >= a.height as i32 {
            continue;
        }
        let (qx, qy) = (qx as usize, qy as usize);
        if let Some(prior) = b.shifted(qx, qy, dx, dy) {
            checked += 1;
            let now = a.rgb(qx, qy);
            let translated = difference(now, prior);
            if translated <= threshold {
                matched += 1;
                if needs_anchor {
                    let fixed = difference(now, b.rgb(qx, qy));
                    motion_neighbor |= fixed >= ACTIVATION && fixed >= translated + 16;
                }
            }
        }
    }
    if matched < 2 || matched * 2 < checked {
        return false;
    }
    if !needs_anchor || motion_neighbor {
        return true;
    }
    // A flat object interior can have equal current/prior pixels despite
    // motion. Keep it only if a similarly colored portion along the flow
    // has real current-versus-static evidence. Unchanged texture in an
    // incidental neighboring block must not become moving support.
    let center = a.rgb(x, y);
    let max_step = dx.abs().max(dy.abs()).max(1);
    for step in [-2, -1, 1, 2] {
        let ox = dx * step * 12 / max_step.max(12);
        let oy = dy * step * 12 / max_step.max(12);
        let qx = x as i32 + ox;
        let qy = y as i32 + oy;
        if qx < 0 || qy < 0 || qx >= a.width as i32 || qy >= a.height as i32 {
            continue;
        }
        let (qx, qy) = (qx as usize, qy as usize);
        let now = a.rgb(qx, qy);
        if difference(center, now) > 24 {
            continue;
        }
        if let Some(prior) = b.shifted(qx, qy, dx, dy) {
            let translated = difference(now, prior);
            let fixed = difference(now, b.rgb(qx, qy));
            if translated <= 17 && fixed >= 50 && fixed >= translated + 32 {
                return true;
            }
        }
    }
    false
}

fn downsample(
    frame: Frame<'_>,
    scale: usize,
    w: usize,
    h: usize,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        check_cancel(cancel)?;
        for x in 0..w {
            // Four stratified samples avoid laundering aliasing into apparent
            // motion; finer integer displacement is recovered in full-res.
            let x0 = (x * scale + scale / 4).min(frame.width - 1);
            let y0 = (y * scale + scale / 4).min(frame.height - 1);
            let x1 = (x * scale + scale * 3 / 4).min(frame.width - 1);
            let y1 = (y * scale + scale * 3 / 4).min(frame.height - 1);
            let p = [
                frame.rgb(x0, y0),
                frame.rgb(x1, y0),
                frame.rgb(x0, y1),
                frame.rgb(x1, y1),
            ];
            for c in 0..3 {
                out.push((p.iter().map(|pixel| u16::from(pixel[c])).sum::<u16>() / 4) as u8);
            }
        }
    }
    Ok(out)
}

fn gather(
    a: Frame<'_>,
    b: Frame<'_>,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    sample: usize,
    points: &mut Vec<Evidence>,
) {
    for y in (y0..y1).step_by(sample) {
        for x in (x0..x1).step_by(sample) {
            let rgb = a.rgb(x, y);
            let stationary_error = difference(rgb, b.rgb(x, y));
            if stationary_error >= ACTIVATION {
                points.push(Evidence {
                    x,
                    y,
                    rgb,
                    stationary_error,
                });
            }
        }
    }
}

fn evaluate(points: &[Evidence], previous: Frame<'_>, dx: i32, dy: i32) -> Match {
    let mut score = 0;
    let mut inliers = 0;
    if dx == 0 && dy == 0 {
        return Match::default();
    }
    for p in points {
        let Some(rgb) = previous.shifted(p.x, p.y, dx, dy) else {
            score -= 12;
            continue;
        };
        let error = difference(p.rgb, rgb);
        let improvement = p.stationary_error - error;
        if error <= 20 + (p.stationary_error / 10).min(24) && improvement >= 12 {
            score += 24 + improvement.min(110) - error / 2;
            inliers += 1;
        } else {
            score += improvement.clamp(-32, 18) / 2;
        }
    }
    // Penalize gratuitous large shifts without over-ruling good local matches.
    score -= (dx.abs() + dy.abs()) / 2;
    Match {
        dx,
        dy,
        score,
        inliers,
    }
}

fn find_match(points: &[Evidence], previous: Frame<'_>, radius: i32, step: i32) -> Match {
    let mut best = Match::default();
    let mut alternate = Match::default();
    let extent = radius / step * step;
    for dy in (-extent..=extent).step_by(step as usize) {
        for dx in (-extent..=extent).step_by(step as usize) {
            let candidate = evaluate(points, previous, dx, dy);
            if candidate.better(best) {
                alternate = best;
                best = candidate;
            } else if candidate.better(alternate) {
                alternate = candidate;
            }
        }
    }
    // Also examine close vectors directly; a random textured object may
    // match poorly at *all* neighboring coarse integer shifts.
    let nearby = refine(points, previous, 0, 0, step + 1, radius);
    let a = refine(points, previous, best.dx, best.dy, step - 1, radius);
    let b = refine(
        points,
        previous,
        alternate.dx,
        alternate.dy,
        step - 1,
        radius,
    );
    [best, nearby, a, b]
        .into_iter()
        .fold(Match::default(), |best, next| {
            if next.better(best) {
                next
            } else {
                best
            }
        })
}

fn refine(
    points: &[Evidence],
    previous: Frame<'_>,
    x: i32,
    y: i32,
    radius: i32,
    limit: i32,
) -> Match {
    let mut best = Match::default();
    for dy in (y - radius).max(-limit)..=(y + radius).min(limit) {
        for dx in (x - radius).max(-limit)..=(x + radius).min(limit) {
            let m = evaluate(points, previous, dx, dy);
            if m.better(best) {
                best = m;
            }
        }
    }
    best
}

fn is_scene_cut(
    a: Frame<'_>,
    b: Frame<'_>,
    active_blocks: usize,
    credible_blocks: usize,
    evidence: usize,
    matched: usize,
    cancel: &AtomicBool,
) -> Result<bool> {
    if credible_blocks * 100 >= active_blocks * 61 && matched * 100 >= evidence * 46 {
        return Ok(false);
    }
    let mut active = 0usize;
    let mut samples = 0usize;
    let mut sum = 0usize;
    for y in (0..a.height).step_by(3) {
        check_cancel(cancel)?;
        for x in (0..a.width).step_by(3) {
            let delta = difference(a.rgb(x, y), b.rgb(x, y)) as usize;
            active += usize::from(delta >= 50);
            sum += delta;
            samples += 1;
        }
    }
    Ok(active * 100 >= samples * 64 && sum >= samples * 66)
}

#[inline]
fn adjacent(block: usize, local: usize, count: usize, size: usize) -> usize {
    if local < size / 2 {
        block.saturating_sub(1)
    } else {
        (block + 1).min(count - 1)
    }
}

/// Bilinear footprint bounded to the frame. Clamping inverse samples at
/// the canvas edge avoids black seams on frame-wide camera motion.
#[inline]
fn footprint(px: f32, py: f32, width: usize, height: usize, mut visit: impl FnMut(usize, f32)) {
    let x = px.clamp(0.0, (width - 1) as f32);
    let y = py.clamp(0.0, (height - 1) as f32);
    let ax = x as usize;
    let ay = y as usize;
    let bx = (ax + 1).min(width - 1);
    let by = (ay + 1).min(height - 1);
    let u = x - ax as f32;
    let v = y - ay as f32;
    visit(ay * width + ax, (1.0 - u) * (1.0 - v));
    if u > 0.0 {
        visit(ay * width + bx, u * (1.0 - v));
    }
    if v > 0.0 {
        visit(by * width + ax, (1.0 - u) * v);
        if u > 0.0 {
            visit(by * width + bx, u * v);
        }
    }
}
