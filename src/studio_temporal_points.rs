//! Explicit point operations on a detached Temporal Brush draft. This does
//! not decide when a gesture commits, invalidate reviews, or write history.

use kadrs::temporal_brush::{BrushPoint, MAX_TEMPORAL_POINTS};

fn valid_path(points: &[BrushPoint]) -> bool {
    (1..=MAX_TEMPORAL_POINTS).contains(&points.len())
        && points.iter().all(|point| point.validate().is_ok())
}

/// Move only this vertex to an already normalized point. Equal axes are not
/// rewritten, including a change from one encoding of zero to the other.
/// The caller may clamp its canvas coordinates; this helper does not repair
/// a malformed draft or silently reinterpret an invalid index.
pub(super) fn move_point(points: &mut [BrushPoint], idx: usize, to: BrushPoint) -> bool {
    if idx >= points.len() || to.validate().is_err() || !valid_path(points) {
        return false;
    }
    let from = &mut points[idx];
    let moved_x = from.x != to.x;
    let moved_y = from.y != to.y;
    if moved_x {
        from.x = to.x;
    }
    if moved_y {
        from.y = to.y;
    }
    moved_x || moved_y
}

/// Subdivide the edge from `idx` to its next vertex, selecting the new
/// vertex. The last vertex has no following edge. Reject a midpoint already
/// present anywhere in the path, including if rounding lands on an endpoint.
/// Existing authored overlaps remain valid and are not rewritten.
pub(super) fn insert_midpoint(points: &mut Vec<BrushPoint>, idx: usize) -> Option<usize> {
    if points.len() >= MAX_TEMPORAL_POINTS || !valid_path(points) {
        return None;
    }
    let next = idx.checked_add(1)?;
    let (a, b) = (*points.get(idx)?, *points.get(next)?);
    // Calculate in f64 and store once in the existing f32 point format.
    let halfway = |a, b| ((f64::from(a) + f64::from(b)) * 0.5) as f32;
    let midpoint = BrushPoint {
        x: halfway(a.x, b.x),
        y: halfway(a.y, b.y),
    };
    if points.contains(&midpoint) {
        return None;
    }
    points.try_reserve(1).ok()?;
    points.insert(next, midpoint);
    Some(next)
}

/// Remove only this vertex; a brush path must retain at least one. Select
/// the successor in the old slot if it exists, otherwise the predecessor.
pub(super) fn remove_point(points: &mut Vec<BrushPoint>, idx: usize) -> Option<usize> {
    if points.len() <= 1 || idx >= points.len() || !valid_path(points) {
        return None;
    }
    points.remove(idx);
    Some(idx.min(points.len() - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: BrushPoint = BrushPoint { x: -0.0, y: 0.125 };
    const B: BrushPoint = BrushPoint { x: 0.25, y: 0.25 };
    const C: BrushPoint = BrushPoint { x: 0.75, y: 0.75 };
    const D: BrushPoint = BrushPoint { x: 1.0, y: -0.0 };

    fn bit(point: BrushPoint) -> [u32; 2] {
        [point.x.to_bits(), point.y.to_bits()]
    }

    fn bits(points: &[BrushPoint]) -> Vec<[u32; 2]> {
        points.iter().copied().map(bit).collect()
    }

    #[test]
    fn move_changes_only_the_chosen_axis_and_never_rewrites_signed_zero() {
        let mut path = vec![B, A, D];
        let original = bits(&path);
        assert!(!move_point(&mut path, 1, BrushPoint { x: 0.0, y: A.y }));
        assert_eq!(bits(&path), original);
        assert!(move_point(&mut path, 1, BrushPoint { x: 0.0, y: 1.0 }));
        assert_eq!(
            bits(&path),
            [bit(B), bit(BrushPoint { x: -0.0, y: 1.0 }), bit(D)]
        );
        assert!(move_point(&mut path, 1, BrushPoint { x: 1.0, y: 0.0 }));
        assert_eq!(
            bits(&path),
            [bit(B), bit(BrushPoint { x: 1.0, y: 0.0 }), bit(D)]
        );
        assert!(!move_point(&mut path, 1, BrushPoint { x: 1.0, y: -0.0 }));
        assert_eq!(path[1].y.to_bits(), 0.0_f32.to_bits());
    }

    #[test]
    fn insert_subdivides_only_the_following_edge_and_selects_its_new_index() {
        let mut path = vec![A, B, C, D];
        let original = bits(&path);
        assert_eq!(insert_midpoint(&mut path, 3), None);
        assert_eq!(bits(&path), original);
        assert_eq!(insert_midpoint(&mut path, 1), Some(2));
        assert_eq!(
            bits(&path),
            [
                bit(A),
                bit(B),
                bit(BrushPoint { x: 0.5, y: 0.5 }),
                bit(C),
                bit(D)
            ]
        );
        assert_eq!(insert_midpoint(&mut path, 0), Some(1));
        assert_eq!(
            bits(&path),
            [
                bit(A),
                bit(BrushPoint {
                    x: 0.125,
                    y: 0.1875
                }),
                bit(B),
                bit(BrushPoint { x: 0.5, y: 0.5 }),
                bit(C),
                bit(D)
            ]
        );
    }

    #[test]
    fn insert_refuses_local_duplicate_or_unrepresentable_midpoints_bit_exactly() {
        let adjacent = f32::from_bits(0.5_f32.to_bits() + 1);
        let tiniest = f32::from_bits(1);
        for mut path in [
            vec![A, BrushPoint { x: 0.0, y: A.y }],
            vec![
                BrushPoint { x: 0.5, y: 1.0 },
                BrushPoint {
                    x: adjacent,
                    y: 1.0,
                },
            ],
            vec![
                BrushPoint { x: -0.0, y: 1.0 },
                BrushPoint { x: tiniest, y: 1.0 },
            ],
        ] {
            let original = bits(&path);
            assert_eq!(insert_midpoint(&mut path, 0), None);
            assert_eq!(bits(&path), original);
        }
    }

    #[test]
    fn midpoint_at_an_existing_crossing_is_refused_without_rewriting_the_path() {
        let crossing = BrushPoint { x: 0.5, y: 0.5 };
        let mut path = vec![crossing, D, B, C];
        let prior = bits(&path);
        assert_eq!(insert_midpoint(&mut path, 2), None);
        assert_eq!(bits(&path), prior);
        // The insertion guard is not a new path invariant: moving a
        // different vertex onto an existing one is still an explicit edit.
        assert!(move_point(&mut path, 3, crossing));
        assert_eq!(bits(&path), [bit(crossing), bit(D), bit(B), bit(crossing)]);
    }

    #[test]
    fn delete_selects_successor_or_predecessor_and_keeps_a_real_last_vertex() {
        let mut path = vec![A, B, C, D];
        assert_eq!(remove_point(&mut path, 1), Some(1));
        assert_eq!(bits(&path), [bit(A), bit(C), bit(D)]);
        assert_eq!(remove_point(&mut path, 2), Some(1));
        assert_eq!(bits(&path), [bit(A), bit(C)]);
        assert_eq!(remove_point(&mut path, 0), Some(0));
        assert_eq!(bits(&path), [bit(C)]);
        assert_eq!(remove_point(&mut path, 0), None);
        assert_eq!(insert_midpoint(&mut path, 0), None);
        assert_eq!(bits(&path), [bit(C)]);
        assert!(move_point(&mut path, 0, A));
        assert_eq!(bits(&path), [bit(A)]);
    }

    #[test]
    fn preserves_63_to_64_without_resampling_or_implicitly_repairing_corrupt_paths() {
        let mut path: Vec<_> = (0..MAX_TEMPORAL_POINTS - 1)
            .map(|n| BrushPoint {
                x: n as f32 / 64.0,
                y: -0.0,
            })
            .collect();
        let original = bits(&path);
        assert_eq!(insert_midpoint(&mut path, 0), Some(1));
        assert_eq!(path.len(), MAX_TEMPORAL_POINTS);
        assert_eq!(path[1].x.to_bits(), 0.0078125_f32.to_bits());
        assert_eq!(bits(&path[..1]).as_slice(), &original[..1]);
        assert_eq!(bits(&path[2..]).as_slice(), &original[1..]);
        let full = bits(&path);
        assert_eq!(insert_midpoint(&mut path, 2), None);
        assert_eq!(bits(&path), full);
        assert_eq!(remove_point(&mut path, 1), Some(1));
        assert_eq!(bits(&path), original);

        for mut bad in [
            vec![],
            vec![A; MAX_TEMPORAL_POINTS + 1],
            vec![
                B,
                BrushPoint {
                    x: f32::NAN,
                    y: 0.5,
                },
                D,
            ],
            vec![A, BrushPoint { x: 0.5, y: 1.01 }],
        ] {
            let prior = bits(&bad);
            assert!(!move_point(&mut bad, 0, D));
            assert_eq!(insert_midpoint(&mut bad, 0), None);
            assert_eq!(remove_point(&mut bad, 0), None);
            assert_eq!(bits(&bad), prior);
        }
    }

    #[test]
    fn invalid_indices_or_coordinates_touch_nothing() {
        let mut path = vec![A, B, C, D];
        let original = bits(&path);
        for missing in [path.len(), usize::MAX] {
            assert!(!move_point(&mut path, missing, A));
            assert_eq!(insert_midpoint(&mut path, missing), None);
            assert_eq!(remove_point(&mut path, missing), None);
        }
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.001, 1.001] {
            assert!(!move_point(&mut path, 1, BrushPoint { x: bad, y: 0.5 }));
            assert!(!move_point(&mut path, 1, BrushPoint { x: 0.5, y: bad }));
        }
        assert_eq!(bits(&path), original);
    }
}
