//! Local deterministic XY evidence for a manually selected subject patch.
//! No pixels outside the translated ROI are used to identify the subject.
//! This fits integer translation, not a semantic mask, pose or optical
//! flow. An untrusted step invalidates the entire path.

use crate::motion_dna_decode::{
    DecodedMotionPts, MAX_MOTION_FRAMES, MAX_MOTION_MS, MOTION_FPS, MOTION_HEIGHT, MOTION_WIDTH,
};
use anyhow::{ensure, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};

pub const MIN_SUBJECT_ROI_SIDE: u32 = 24;
pub const MIN_SUBJECT_ROI_BORDER: u32 = 3;
const MIN_FITTED_SIDE: u32 = 64;
const MIN_FRAMES: usize = 4;
const MAX_GAP_MS: u128 = 125;
const SEARCH_PX_PER_SECOND: u128 = 128;
const MAX_RADIUS: usize = 17;
const MAX_SEARCH_SIDE: usize = 2 * MAX_RADIUS + 1;
const TILE_SIDE: usize = 3;
const TILE_COUNT: usize = TILE_SIDE * TILE_SIDE;
const GRID: usize = 6;
const TILE_PIXELS: usize = GRID * GRID;
const N: i64 = TILE_PIXELS as i64;
const TEXTURE_VAR: i64 = N * N * 10 * 10; // 10 luma codes of standard deviation
const MIN_TEXTURE_TILES: usize = 6;
const MIN_SCORE: f32 = 0.90;
const MIN_TILE_SCORE: f64 = 0.74;
const MIN_LOCAL_GAP: f32 = 0.008;
const MIN_REMOTE_GAP: f32 = 0.035;

/// Half-open selection in visible fitted, unpadded grayscale pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubjectRoi {
    pub x0: u32,
    pub y0: u32,
    pub x1: u32,
    pub y1: u32,
}

impl SubjectRoi {
    /// Validate the static selection. The fit additionally requires a
    /// complete bounded search margin on all sides at every accepted pair.
    pub fn validate(&self, width: u32, height: u32) -> Result<()> {
        ensure!(
            (MIN_FITTED_SIDE..=MOTION_WIDTH).contains(&width)
                && (MIN_FITTED_SIDE..=MOTION_HEIGHT).contains(&height),
            "Subject ROI requires a bounded fitted grayscale picture"
        );
        let w = self
            .x1
            .checked_sub(self.x0)
            .context("Invalid Subject ROI X range")?;
        let h = self
            .y1
            .checked_sub(self.y0)
            .context("Invalid Subject ROI Y range")?;
        ensure!(
            w >= MIN_SUBJECT_ROI_SIDE && h >= MIN_SUBJECT_ROI_SIDE,
            "Subject ROI must be at least {MIN_SUBJECT_ROI_SIDE}×{MIN_SUBJECT_ROI_SIDE} fitted pixels"
        );
        ensure!(
            self.x0 >= MIN_SUBJECT_ROI_BORDER
                && self.y0 >= MIN_SUBJECT_ROI_BORDER
                && self.x1 <= width - MIN_SUBJECT_ROI_BORDER
                && self.y1 <= height - MIN_SUBJECT_ROI_BORDER,
            "Subject ROI requires a visible margin on every picture edge"
        );
        ensure!(
            2 * u64::from(w) * u64::from(h) <= u64::from(width) * u64::from(height),
            "Subject ROI may cover at most half of the fitted picture"
        );
        Ok(())
    }
}

/// Cumulative displacement from the anchor in fitted source pixels.
/// Confidence is a bounded evidence score, not a probability.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SubjectRoiPoint {
    pub dx: i32,
    pub dy: i32,
    pub confidence: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Position {
    x: i32,
    y: i32,
}

struct Geometry {
    width: usize,
    height: usize,
    patch_w: usize,
    patch_h: usize,
    offsets: [[usize; TILE_PIXELS]; TILE_COUNT],
}

impl Geometry {
    fn new(roi: SubjectRoi, width: usize, height: usize) -> Self {
        let patch_w = (roi.x1 - roi.x0) as usize;
        let patch_h = (roi.y1 - roi.y0) as usize;
        let offsets = std::array::from_fn(|tile| {
            let tx = tile % TILE_SIDE;
            let ty = tile / TILE_SIDE;
            let x0 = tx * patch_w / TILE_SIDE;
            let y0 = ty * patch_h / TILE_SIDE;
            let tw = (tx + 1) * patch_w / TILE_SIDE - x0;
            let th = (ty + 1) * patch_h / TILE_SIDE - y0;
            std::array::from_fn(|i| {
                let x = x0 + (2 * (i % GRID) + 1) * tw / (2 * GRID);
                let y = y0 + (2 * (i / GRID) + 1) * th / (2 * GRID);
                y * width + x
            })
        });
        Self {
            width,
            height,
            patch_w,
            patch_h,
            offsets,
        }
    }

    fn has_full_search(&self, center: Position, radius: i32) -> bool {
        let margin = MIN_SUBJECT_ROI_BORDER as i32 + radius;
        center.x >= margin
            && center.y >= margin
            && center.x + self.patch_w as i32 + margin <= self.width as i32
            && center.y + self.patch_h as i32 + margin <= self.height as i32
    }

    fn base(&self, pos: Position) -> usize {
        pos.y as usize * self.width + pos.x as usize
    }

    fn read(&self, frame: &[u8], pos: Position) -> Template {
        let base = self.base(pos);
        Template {
            tiles: self.offsets.map(|offsets| {
                let pixels = offsets.map(|offset| frame[base + offset]);
                let (mut sum, mut squares) = (0, 0);
                for v in pixels {
                    let v = i64::from(v);
                    sum += v;
                    squares += v * v;
                }
                Tile {
                    pixels,
                    sum,
                    variance: N * squares - sum * sum,
                }
            }),
        }
    }
}

#[derive(Clone, Copy)]
struct Tile {
    pixels: [u8; TILE_PIXELS],
    sum: i64,
    variance: i64,
}

impl Tile {
    fn textured(self) -> bool {
        self.variance >= TEXTURE_VAR
    }
}

struct Template {
    tiles: [Tile; TILE_COUNT],
}

impl Template {
    fn can_track(&self) -> bool {
        // Texture on one stripe or a small island cannot establish this
        // whole ROI's two-dimensional identity.
        [0, 2, 6, 8].into_iter().all(|i| self.tiles[i].textured())
            && self.tiles.iter().filter(|tile| tile.textured()).count() >= MIN_TEXTURE_TILES
    }

    fn score(&self, geometry: &Geometry, frame: &[u8], base: usize) -> f32 {
        let (mut sum, mut count) = (0.0, 0);
        for (tile, offsets) in self.tiles.iter().zip(&geometry.offsets) {
            if !tile.textured() {
                continue;
            }
            let (mut total, mut squares, mut cross) = (0i64, 0i64, 0i64);
            for (&reference, &offset) in tile.pixels.iter().zip(offsets) {
                let seen = i64::from(frame[base + offset]);
                total += seen;
                squares += seen * seen;
                cross += i64::from(reference) * seen;
            }
            let variance = N * squares - total * total;
            sum += correlation(tile, total, variance, cross);
            count += 1;
        }
        (sum / f64::from(count)) as f32
    }

    fn consistent(&self, found: &Self) -> bool {
        let luma_delta: i64 = self
            .tiles
            .iter()
            .zip(&found.tiles)
            .map(|(old, new)| new.sum - old.sum)
            .sum();
        if luma_delta.abs() > 42 * N * TILE_COUNT as i64 {
            return false;
        }
        self.tiles.iter().zip(&found.tiles).all(|(old, new)| {
            // A real moderate luma shift can be shared by the whole
            // patch; a tile abruptly changing independently is suspect.
            if ((new.sum - old.sum) * TILE_COUNT as i64 - luma_delta).abs()
                > 19 * N * TILE_COUNT as i64
            {
                return false;
            }
            if !old.textured() {
                return new.variance <= 4 * TEXTURE_VAR;
            }
            let cross: i64 = old
                .pixels
                .iter()
                .zip(new.pixels)
                .map(|(&a, b)| i64::from(a) * i64::from(b))
                .sum();
            new.variance * 4 >= old.variance
                && new.variance <= 4 * old.variance
                && correlation(old, new.sum, new.variance, cross) >= MIN_TILE_SCORE
        })
    }
}

fn correlation(reference: &Tile, sum: i64, variance: i64, cross: i64) -> f64 {
    if variance <= 0 {
        return -1.0;
    }
    let covariance = N * cross - reference.sum * sum;
    (covariance as f64 / ((reference.variance * variance) as f64).sqrt()).clamp(-1.0, 1.0)
}

struct Found {
    pos: Position,
    confidence: f32,
}

fn search(
    geometry: &Geometry,
    reference: &Template,
    frame: &[u8],
    center: Position,
    radius: i32,
    cancel: &AtomicBool,
) -> Result<Found> {
    ensure!(
        geometry.has_full_search(center, radius),
        "Subject ROI ran out of a complete visible search margin"
    );
    let side = (2 * radius + 1) as usize;
    let mut surface = [-1.0f32; MAX_SEARCH_SIDE * MAX_SEARCH_SIDE];
    let mut best = -1.0f32;
    let (mut bx, mut by) = (0usize, 0usize);
    let x = center.x - radius;
    let y = center.y - radius;
    let first = geometry.base(Position { x, y });
    for iy in 0..side {
        check_cancel(cancel)?;
        let row = first + iy * geometry.width;
        for ix in 0..side {
            let score = reference.score(geometry, frame, row + ix);
            surface[iy * side + ix] = score;
            if score > best {
                (best, bx, by) = (score, ix, iy);
            }
        }
    }
    ensure!(
        best >= MIN_SCORE,
        "Subject ROI lost reliable texture correspondence"
    );
    ensure!(
        bx > 0 && by > 0 && bx + 1 < side && by + 1 < side,
        "Subject ROI motion reached the bounded search limit"
    );
    let (mut nearest, mut alternate) = (-1.0f32, -1.0f32);
    for (i, &score) in surface[..side * side].iter().enumerate() {
        let ix = i % side;
        let iy = i / side;
        if ix == bx && iy == by {
            continue;
        }
        if ix.abs_diff(bx).max(iy.abs_diff(by)) <= 1 {
            nearest = nearest.max(score);
        } else {
            alternate = alternate.max(score);
        }
    }
    let local_gap = best - nearest;
    let remote_gap = best - alternate;
    ensure!(
        local_gap >= MIN_LOCAL_GAP && remote_gap >= MIN_REMOTE_GAP,
        "Subject ROI match is ambiguous (repeated texture or uncertain displacement)"
    );
    let pos = Position {
        x: x + bx as i32,
        y: y + by as i32,
    };
    let candidate = geometry.read(frame, pos);
    ensure!(
        candidate.can_track() && reference.consistent(&candidate),
        "Subject ROI could be obscured or its appearance changed across the fitted patch"
    );
    let agreement = ((best - MIN_SCORE) / (1.0 - MIN_SCORE)).clamp(0.0, 1.0);
    let separation = ((remote_gap - MIN_REMOTE_GAP) / 0.20).clamp(0.0, 1.0);
    Ok(Found {
        pos,
        confidence: 0.70 + 0.30 * agreement.min(separation),
    })
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Subject ROI analysis canceled"
    );
    Ok(())
}

fn validate_observed(input: &DecodedMotionPts, roi: SubjectRoi) -> Result<()> {
    let d = &input.decoded;
    roi.validate(d.width, d.height)?;
    ensure!(
        d.fps == MOTION_FPS
            && (MIN_FRAMES..=MAX_MOTION_FRAMES).contains(&d.frames.len())
            && d.frames.len() == input.pts.len()
            && input.pts.first().is_some_and(|&p| p >= 0)
            && (1..=i32::MAX as u32).contains(&input.time_base_num)
            && (1..=i32::MAX as u32).contains(&input.time_base_den),
        "Subject ROI requires at least {MIN_FRAMES} validated observed pictures and their source timestamps"
    );
    let bytes = (d.width * d.height) as usize;
    ensure!(
        d.frames.iter().all(|frame| frame.len() == bytes),
        "Invalid Subject ROI grayscale frame extent"
    );
    ensure!(
        u128::from(*input.pts.last().unwrap() as u64) * u128::from(input.time_base_num) * 1000
            < u128::from(input.time_base_den) * u128::from(MAX_MOTION_MS),
        "Subject ROI timestamps lie outside the bounded analysis window"
    );
    for p in input.pts.windows(2) {
        search_radius(input, p[0], p[1])?;
    }
    Ok(())
}

fn search_radius(input: &DecodedMotionPts, previous: i64, current: i64) -> Result<i32> {
    ensure!(
        previous >= 0 && current > previous,
        "Subject ROI timestamps must be strictly ordered"
    );
    let elapsed = u128::from((current - previous) as u64) * u128::from(input.time_base_num);
    let scale = u128::from(input.time_base_den);
    ensure!(
        elapsed * 24 >= scale && elapsed * 1000 <= scale * MAX_GAP_MS && scale > 0,
        "Subject ROI source clock has an unsupported picture gap (requires 1/24 s through 125 ms)"
    );
    let radius = 1 + (elapsed * SEARCH_PX_PER_SECOND).div_ceil(scale);
    ensure!(
        radius <= MAX_RADIUS as u128,
        "Subject ROI search radius exceeds its bound"
    );
    Ok(radius as i32)
}

/// Measure every selected picture or refuse the entire track. Each
/// physical pair must agree in the local forward and backward searches
/// and independently against the original anchor, with no reacquisition.
pub fn fit_subject_roi(
    input: &DecodedMotionPts,
    roi: SubjectRoi,
    cancel: &AtomicBool,
) -> Result<Vec<SubjectRoiPoint>> {
    check_cancel(cancel)?;
    validate_observed(input, roi)?;
    let d = &input.decoded;
    let geometry = Geometry::new(roi, d.width as usize, d.height as usize);
    let origin = Position {
        x: roi.x0 as i32,
        y: roi.y0 as i32,
    };
    let anchor = geometry.read(&d.frames[0], origin);
    ensure!(
        anchor.can_track(),
        "Subject ROI anchor needs rich texture across the selected patch"
    );
    let mut previous = geometry.read(&d.frames[0], origin);
    let mut last = origin;
    let mut result = Vec::with_capacity(d.frames.len());
    result.push(SubjectRoiPoint {
        dx: 0,
        dy: 0,
        confidence: 1.0,
    });

    for (i, frames) in d.frames.windows(2).enumerate() {
        let i = i + 1;
        let radius = search_radius(input, input.pts[i - 1], input.pts[i])?;
        let step = || -> Result<(Found, Found, Found)> {
            let forward = search(&geometry, &previous, &frames[1], last, radius, cancel)?;
            let anchored = search(&geometry, &anchor, &frames[1], last, radius, cancel)?;
            ensure!(
                forward.pos == anchored.pos,
                "Subject ROI local motion disagrees with its original anchor"
            );
            let current = geometry.read(&frames[1], forward.pos);
            let backward = search(&geometry, &current, &frames[0], forward.pos, radius, cancel)?;
            ensure!(
                backward.pos == last,
                "Subject ROI did not return to the same patch when checked backwards"
            );
            Ok((forward, anchored, backward))
        };
        let (forward, anchored, backward) =
            step().with_context(|| format!("Subject ROI refused observed picture {i}"))?;
        last = forward.pos;
        previous = geometry.read(&frames[1], last);
        result.push(SubjectRoiPoint {
            dx: last.x - origin.x,
            dy: last.y - origin.y,
            confidence: forward
                .confidence
                .min(anchored.confidence)
                .min(backward.confidence),
        });
    }
    check_cancel(cancel)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::motion_dna_decode::DecodedMotion;
    use std::time::Instant;

    const W: u32 = 320;
    const H: u32 = 180;
    const ROI: SubjectRoi = SubjectRoi {
        x0: 111,
        y0: 65,
        x1: 159,
        y1: 106,
    };

    fn hashed(x: i32, y: i32, seed: u32) -> i32 {
        let mut z =
            (x as u32).wrapping_mul(0x9e37_79b9) ^ (y as u32).wrapping_mul(0x7feb_352d) ^ seed;
        z ^= z >> 16;
        z = z.wrapping_mul(0x846c_a68b);
        z ^= z >> 15;
        (z & 255) as i32
    }

    fn textured(x: i32, y: i32, seed: u32) -> i32 {
        // Independent luma fixture with comparable coarse (for local
        // interpolation) and fine (for distinct integer peaks) structure.
        let coarse = hashed(x.div_euclid(3), y.div_euclid(3), seed);
        let fine = hashed(x, y, seed ^ 0x1919_381d);
        36 + coarse * 3 / 7 + fine * 2 / 7
    }

    #[derive(Clone, Copy)]
    enum Subject {
        Textured,
        Flat,
        Repeated,
        Occluded,
        Changed,
    }

    fn picture(roi: SubjectRoi, dx: i32, dy: i32, scene: i32, subject: Subject) -> Vec<u8> {
        let mut frame = Vec::with_capacity((W * H) as usize);
        for y in 0..H as i32 {
            for x in 0..W as i32 {
                let u = x - dx;
                let v = y - dy;
                if u >= roi.x0 as i32
                    && u < roi.x1 as i32
                    && v >= roi.y0 as i32
                    && v < roi.y1 as i32
                {
                    let luma = match subject {
                        Subject::Flat => 127,
                        Subject::Repeated => {
                            if (u.div_euclid(2) + v.div_euclid(2)) % 2 == 0 {
                                68
                            } else {
                                201
                            }
                        }
                        Subject::Textured => textured(u, v, 0x3982_7281) + (scene % 7 - 3) * 2,
                        Subject::Changed => textured(u, v, 0xd22d_791a),
                        Subject::Occluded => {
                            if u < roi.x0 as i32 + (roi.x1 - roi.x0) as i32 / 3 {
                                122
                            } else {
                                textured(u, v, 0x3982_7281)
                            }
                        }
                    };
                    frame.push(luma as u8);
                } else {
                    // Two unrelated moving textured layers, neither
                    // shares the authored subject displacement.
                    let seed = if y > 92 { 0x9c2b_a8f2 } else { 0x1123_2121 };
                    let u = if y > 92 { x + scene * 4 } else { x - scene * 3 };
                    frame.push(textured(u, y + scene * 2, seed) as u8);
                }
            }
        }
        frame
    }

    fn input(
        roi: SubjectRoi,
        moves: &[(i32, i32)],
        variant: impl Fn(usize) -> Subject,
    ) -> DecodedMotionPts {
        DecodedMotionPts {
            decoded: DecodedMotion {
                width: W,
                height: H,
                fps: 12,
                frames: moves
                    .iter()
                    .enumerate()
                    .map(|(i, &(dx, dy))| picture(roi, dx, dy, i as i32, variant(i)))
                    .collect(),
            },
            time_base_num: 1,
            time_base_den: 48_000,
            pts: (0..moves.len()).map(|n| 46 + n as i64 * 4_000).collect(),
        }
    }

    fn refused(d: &DecodedMotionPts, roi: SubjectRoi) -> String {
        let e = fit_subject_roi(d, roi, &AtomicBool::new(false)).unwrap_err();
        format!("{e:#}")
    }

    #[test]
    fn actual_fit_tracks_two_axes_against_opposing_layers_with_nonuniform_observed_pts(
    ) -> Result<()> {
        let mov = [
            (0, 0),
            (4, -2),
            (7, -4),
            (9, -3),
            (5, 0),
            (2, 4),
            (-2, 6),
            (-5, 3),
            (-1, 0),
            (6, -3),
            (10, 0),
            (12, 3),
        ];
        let mut d = input(ROI, &mov, |_| Subject::Textured);
        d.pts = vec![
            37, 4027, 7800, 10550, 15107, 19044, 24153, 27900, 32500, 36542, 40010, 45211,
        ];
        let out = fit_subject_roi(&d, ROI, &AtomicBool::new(false))?;
        assert_eq!(out.len(), d.pts.len());
        assert_eq!(
            out[0],
            SubjectRoiPoint {
                dx: 0,
                dy: 0,
                confidence: 1.0
            }
        );
        let (mut max_error, mut min_confidence) = (0, 1.0f32);
        for (p, truth) in out.iter().zip(mov) {
            max_error = max_error
                .max((p.dx - truth.0).abs())
                .max((p.dy - truth.1).abs());
            min_confidence = min_confidence.min(p.confidence);
            assert!((0.70..=1.0).contains(&p.confidence));
        }
        assert_eq!(max_error, 0);
        println!("opposing textured backgrounds / nonuniform PTS: {} of {} exact integer XY, max axis error {max_error}px; min evidence {min_confidence:.3}",out.len(),d.pts.len());
        Ok(())
    }

    #[test]
    fn at_cap_positive_stationary_and_moving_foreground_never_fall_back_to_background() -> Result<()>
    {
        let mut steps = Vec::new();
        for i in 0..96i32 {
            let dx = if i < 16 {
                0
            } else {
                ((i - 16) % 24).min(24 - (i - 16) % 24) - 4
            };
            let dy = if i < 16 {
                0
            } else {
                ((i - 16) % 16).min(16 - (i - 16) % 16) - 3
            };
            steps.push((dx, dy));
        }
        let d = input(ROI, &steps, |_| Subject::Textured);
        let started = Instant::now();
        let rows = fit_subject_roi(&d, ROI, &AtomicBool::new(false))?;
        println!(
            "96 real-sized in-memory frames, fit only: {:?}; decoded luma payload {} B",
            started.elapsed(),
            96 * W * H
        );
        assert_eq!(rows.len(), 96);
        assert!(rows
            .iter()
            .zip(steps)
            .all(|(p, (x, y))| p.dx == x && p.dy == y));
        Ok(())
    }

    #[test]
    fn refuses_flat_periodic_occluded_changed_and_too_fast_without_partial_path() {
        let sequence = [
            (0, 0),
            (2, -1),
            (4, -2),
            (6, -3),
            (8, -4),
            (10, -5),
            (12, -6),
        ];
        let flat = input(ROI, &sequence, |_| Subject::Flat);
        assert!(refused(&flat, ROI).contains("anchor needs rich texture"));
        let period = input(ROI, &[(0, 0); 7], |_| Subject::Repeated);
        assert!(refused(&period, ROI).contains("ambiguous"));
        for variant in [Subject::Occluded, Subject::Changed] {
            // A good prefix and a legitimate recovery are both present;
            // neither may be emitted as a partial/acquired track.
            let bad = input(ROI, &sequence, |i| {
                if i == 4 {
                    variant
                } else {
                    Subject::Textured
                }
            });
            let msg = refused(&bad, ROI);
            assert!(msg.contains("observed picture 4"), "{msg}");
            assert!(
                msg.contains("correspondence")
                    || msg.contains("obscured")
                    || msg.contains("ambiguous"),
                "{msg}"
            );
        }
        // ΔPTS=1/12 s gives a 12-pixel integer search radius. A winning
        // point at exactly that outer guard is refused, not clamped.
        let fast = input(ROI, &[(0, 0), (12, 0), (13, 0), (14, 0)], |_| {
            Subject::Textured
        });
        assert!(refused(&fast, ROI).contains("bounded search limit"));
    }

    #[test]
    fn exact_rational_time_geometry_and_cancellation_fail_closed() {
        let cancel = AtomicBool::new(true);
        let mut d = input(ROI, &[(0, 0); 4], |_| Subject::Textured);
        assert!(fit_subject_roi(&d, ROI, &cancel).is_err());
        let geometry = Geometry::new(ROI, W as usize, H as usize);
        let origin = Position {
            x: ROI.x0 as i32,
            y: ROI.y0 as i32,
        };
        let patch = geometry.read(&d.decoded.frames[0], origin);
        assert!(search(&geometry, &patch, &d.decoded.frames[1], origin, 12, &cancel).is_err());

        d.pts = vec![0, 2_000, 8_000, 10_000]; // 1/24s, 125ms, 1/24s
        let good = fit_subject_roi(&d, ROI, &AtomicBool::new(false)).unwrap();
        assert!(good.iter().all(|p| p.dx == 0 && p.dy == 0));
        for wrong in [
            vec![],
            vec![0, 2_000, 8_001, 10_001],
            vec![0, 1_999, 7_999, 10_000],
            vec![0, 2_000, 2_000, 4_000],
            vec![0, 2_000, 4000, i64::MAX],
            vec![-1, 3999, 7999, 11999],
        ] {
            d.pts = wrong;
            assert!(fit_subject_roi(&d, ROI, &AtomicBool::new(false)).is_err());
        }
        d.pts = vec![0, 2000, 4000, 6000];
        assert!(fit_subject_roi(&d, ROI, &AtomicBool::new(false)).is_ok());
        let too_short = input(ROI, &[(0, 0); 3], |_| Subject::Textured);
        assert!(refused(&too_short, ROI).contains("at least 4"));
        d.decoded.frames[2].pop();
        assert!(refused(&d, ROI).contains("extent"));

        let edge = SubjectRoi {
            x0: 7,
            x1: 55,
            ..ROI
        };
        assert!(edge.validate(W, H).is_ok());
        let near = input(edge, &[(0, 0); 4], |_| Subject::Textured);
        assert!(refused(&near, edge).contains("visible search margin"));
        for bad in [
            SubjectRoi { x1: 0, ..ROI },
            SubjectRoi {
                x1: u32::MAX,
                ..ROI
            },
            SubjectRoi {
                x1: ROI.x0 + 23,
                ..ROI
            },
            SubjectRoi {
                x0: 3,
                y0: 3,
                x1: 317,
                y1: 177,
            },
            SubjectRoi { x0: 2, ..ROI },
        ] {
            assert!(bad.validate(W, H).is_err());
        }
    }
}
