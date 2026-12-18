//! UI-only logical slot geometry for Liquid Glass Refined 4.3.
//! No input, DPI, egui or editing state. The host keeps existing Commands,
//! Response hitboxes and picture/timeline mapping inside the allocated slots.

const MAX_LAYOUT_POINTS: f32 = 16_384.0;
const MIN_ACTION_WIDTH: f32 = 24.0;
const HEADER_GAP: f32 = 8.0;
const MIN_TITLE_WIDTH: f32 = 16.0;
const COLUMN_GAP: f32 = 8.0;
const MIN_MEDIA_WIDTH: f32 = 168.0;
const MIN_PROGRAM_WIDTH: f32 = 320.0;
const MIN_INSPECTOR_WIDTH: f32 = 224.0;
const MIN_EDITOR_HEIGHT: f32 = 188.0;
const MIN_TOOLBAR_HEIGHT: f32 = 40.0;
const MAX_TOOLBAR_HEIGHT: f32 = 56.0;
const MIN_TIMELINE_BODY_HEIGHT: f32 = 132.0;

/// Half-open slot relative to the supplied client/content origin, in egui points.
/// A host allocates interactive widgets only once, without scaling this span
/// for pointer animation or separately applying device-pixel ratio.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Span {
    pub start: f32,
    pub end: f32,
}

impl Span {
    pub(crate) fn width(self) -> f32 {
        self.end - self.start
    }
}

fn bounded(value: f32) -> bool {
    value.is_finite() && (0.0..=MAX_LAYOUT_POINTS).contains(&value)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct HeaderMeasure {
    /// Natural complete left group (menus, enabled *or disabled* action
    /// hitboxes, inter-item spacing, and usual brand text+icon).
    pub regular_left: f32,
    /// Same commands, spacing and stable order; only compact brand chrome.
    pub compact_left: f32,
    /// Natural complete right action: label+icon, padding and hit area.
    pub export: f32,
    /// Natural width of unellipsized project title and its padding.
    pub title_preferred: f32,
    /// Host-shaped width for a legible short title/ellipsis with padding.
    pub title_min: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct HeaderLayout {
    pub left: Span,
    pub title: Span,
    pub export: Span,
    pub compact_brand: bool,
    pub title_elided: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum HeaderError {
    InvalidMeasurement,
    /// Even the compact branding with all the existing commands cannot fit.
    /// No clipped or overlapping layout is returned. The host needs a real
    /// reflow or still-reachable existing alternate route, not a smaller hitbox.
    NeedsReflow {
        required_width: f32,
    },
}

/// Reserve both measured action groups first. Use regular branding even
/// when the decorative title must be ellipsized; compact branding is only
/// needed if there is less than the measured minimum title space. Keep the
/// title on the window center when possible, otherwise clamp it in free space.
pub(crate) fn partition_header(
    width: f32,
    measure: HeaderMeasure,
) -> Result<HeaderLayout, HeaderError> {
    let HeaderMeasure {
        regular_left,
        compact_left,
        export,
        title_preferred,
        title_min,
    } = measure;
    if ![
        width,
        regular_left,
        compact_left,
        export,
        title_preferred,
        title_min,
    ]
    .into_iter()
    .all(bounded)
        || width == 0.0
        || compact_left < MIN_ACTION_WIDTH
        || regular_left < compact_left
        || export < MIN_ACTION_WIDTH
        || title_min < MIN_TITLE_WIDTH
        || title_preferred < title_min
    {
        return Err(HeaderError::InvalidMeasurement);
    }
    // Allocate actions upwards to whole logical points; rounding a requested
    // action down would risk clipping the actual egui Response on fractional DPI.
    let reserve = export.ceil() + 2.0 * HEADER_GAP + title_min.ceil();
    let regular = regular_left.ceil();
    let compact = compact_left.ceil();
    let min_span = compact + reserve;
    if width < min_span {
        return Err(HeaderError::NeedsReflow {
            required_width: min_span,
        });
    }
    let compact_brand = width < regular + reserve;
    let left = if compact_brand { compact } else { regular };
    let export_x = width - export.ceil();
    let min = left + HEADER_GAP;
    let max = export_x - HEADER_GAP;
    let visible_title = title_preferred.min(max - min);
    let center = f64::from(width) * 0.5;
    let lo = f64::from(min);
    let hi = f64::from(max);
    let title_width = f64::from(visible_title).min(hi - lo);
    let ideal_start = center - title_width * 0.5;
    let title_start = ideal_start.max(lo).min(hi - title_width);
    Ok(HeaderLayout {
        left: Span {
            start: 0.0,
            end: left,
        },
        title: Span {
            start: title_start as f32,
            end: (title_start + title_width) as f32,
        },
        export: Span {
            start: export_x,
            end: width,
        },
        compact_brand,
        title_elided: title_width < f64::from(title_preferred),
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WorkspaceLayout {
    pub media: Span,
    pub program: Span,
    pub inspector: Span,
    pub editor_y: Span,
    pub timeline_toolbar_y: Span,
    pub timeline_body_y: Span,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum WorkspaceError {
    InvalidMeasurement,
    /// Requested client points cannot preserve the proposed component floors.
    NeedsReflow {
        min_width: f32,
        min_height: f32,
    },
}

/// Allocate the three editing columns and separate timeline toolbar/body.
/// Width/height are the available client extent before header/status, in
/// logical points. Header and status are measured existing chrome heights.
/// This does not decide the picture fit or the ruler origin/scale.
pub(crate) fn partition_workspace(
    width: f32,
    height: f32,
    header_height: f32,
    status_height: f32,
) -> Result<WorkspaceLayout, WorkspaceError> {
    if ![width, height, header_height, status_height]
        .into_iter()
        .all(bounded)
        || width == 0.0
        || height == 0.0
    {
        return Err(WorkspaceError::InvalidMeasurement);
    }
    let header = header_height.ceil();
    let status = status_height.ceil();
    let min_width = MIN_MEDIA_WIDTH + MIN_PROGRAM_WIDTH + MIN_INSPECTOR_WIDTH + 2.0 * COLUMN_GAP;
    let min_height =
        header + status + MIN_EDITOR_HEIGHT + MIN_TOOLBAR_HEIGHT + MIN_TIMELINE_BODY_HEIGHT;
    if width < min_width || height < min_height {
        return Err(WorkspaceError::NeedsReflow {
            min_width,
            min_height,
        });
    }
    // Integer-point side reservations preserve 8pt gutters and exact role
    // minima even at fractional viewport sizes. The center owns the excess.
    let column_space = f64::from(width - 2.0 * COLUMN_GAP);
    let media_end = ((column_space * 0.176).round() as f32).max(MIN_MEDIA_WIDTH);
    let inspector_width = ((column_space * 0.272).round() as f32).max(MIN_INSPECTOR_WIDTH);
    let inspector_start = width - inspector_width;
    let program_start = media_end + COLUMN_GAP;
    let program_end = inspector_start - COLUMN_GAP;
    if program_end - program_start < MIN_PROGRAM_WIDTH {
        return Err(WorkspaceError::NeedsReflow {
            min_width,
            min_height,
        });
    }

    let bottom = height - status;
    let editor_pool = bottom - header;
    let toolbar = (f64::from(bottom) * 0.058).round() as f32;
    let toolbar = toolbar
        .clamp(MIN_TOOLBAR_HEIGHT, MAX_TOOLBAR_HEIGHT)
        .min((editor_pool - MIN_EDITOR_HEIGHT - MIN_TIMELINE_BODY_HEIGHT).floor());
    let body = (f64::from(bottom) * 0.325).round() as f32;
    let body = body
        .max(MIN_TIMELINE_BODY_HEIGHT)
        .min((editor_pool - MIN_EDITOR_HEIGHT - toolbar).floor());
    let body_start = bottom - body;
    let toolbar_start = body_start - toolbar;

    Ok(WorkspaceLayout {
        media: Span {
            start: 0.0,
            end: media_end,
        },
        program: Span {
            start: program_start,
            end: program_end,
        },
        inspector: Span {
            start: inspector_start,
            end: width,
        },
        editor_y: Span {
            start: header,
            end: toolbar_start,
        },
        timeline_toolbar_y: Span {
            start: toolbar_start,
            end: body_start,
        },
        timeline_body_y: Span {
            start: body_start,
            end: bottom,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Shaped widths are mocked in this isolated math fixture, not reported
    // as measurements from a native Russian/English window.
    const RU: HeaderMeasure = HeaderMeasure {
        regular_left: 452.625,
        compact_left: 344.375,
        export: 103.875,
        title_preferred: 618.375,
        title_min: 91.25,
    };
    const EN: HeaderMeasure = HeaderMeasure {
        regular_left: 402.125,
        compact_left: 299.0,
        export: 91.375,
        title_preferred: 574.5,
        title_min: 76.0,
    };

    fn check_header(r: HeaderLayout, width: f32, m: HeaderMeasure) {
        let left_natural = if r.compact_brand {
            m.compact_left
        } else {
            m.regular_left
        };
        assert_eq!(r.left.start, 0.0);
        assert!(r.left.width() >= left_natural, "{r:?} {m:?}");
        assert!(r.export.width() >= m.export, "{r:?} {m:?}");
        assert!(r.title.start >= r.left.end + HEADER_GAP, "{r:?} {m:?}");
        assert!(r.title.end <= r.export.start - HEADER_GAP, "{r:?} {m:?}");
        assert!(r.title.width() >= m.title_min, "{r:?} {m:?}");
        assert!(r.left.width() >= MIN_ACTION_WIDTH && r.export.width() >= MIN_ACTION_WIDTH);
        assert_eq!(r.export.end, width);
        assert!(r.title.width() <= m.title_preferred + 0.002);
    }

    fn check_workspace(r: WorkspaceLayout, width: f32, height: f32, header: f32, status: f32) {
        assert_eq!(r.media.start, 0.0);
        assert_eq!(r.inspector.end, width);
        assert_eq!(r.media.end + COLUMN_GAP, r.program.start);
        assert_eq!(r.program.end + COLUMN_GAP, r.inspector.start);
        assert!(r.media.width() >= MIN_MEDIA_WIDTH);
        assert!(r.program.width() >= MIN_PROGRAM_WIDTH);
        assert!(r.inspector.width() >= MIN_INSPECTOR_WIDTH);
        assert_eq!(r.editor_y.start, header.ceil());
        assert_eq!(r.editor_y.end, r.timeline_toolbar_y.start);
        assert_eq!(r.timeline_toolbar_y.end, r.timeline_body_y.start);
        assert_eq!(r.timeline_body_y.end, height - status.ceil());
        assert!(r.editor_y.width() >= MIN_EDITOR_HEIGHT);
        assert!((MIN_TOOLBAR_HEIGHT..=MAX_TOOLBAR_HEIGHT).contains(&r.timeline_toolbar_y.width()));
        assert!(r.timeline_body_y.width() >= MIN_TIMELINE_BODY_HEIGHT);
    }

    #[test]
    fn twenty_physical_dpi_combinations_and_two_script_widths_per_case() {
        let mut frames = 0;
        for (physical_w, physical_h) in [(1920, 1080), (2560, 1440), (3440, 1440), (3840, 2160)] {
            for percent in [100, 125, 150, 175, 200] {
                let w = (physical_w * 100) as f32 / percent as f32;
                let h = (physical_h * 100) as f32 / percent as f32;
                check_workspace(
                    partition_workspace(w, h, 48.0, 20.0).unwrap(),
                    w,
                    h,
                    48.0,
                    20.0,
                );
                for m in [RU, EN] {
                    check_header(partition_header(w - 18.0, m).unwrap(), w - 18.0, m);
                    frames += 1;
                }
            }
        }
        let ultra = partition_workspace(1720.0, 720.0, 48.0, 20.0).unwrap();
        assert_eq!(ultra.media.width(), 300.0);
        assert_eq!(ultra.program.width(), 941.0);
        assert_eq!(ultra.inspector.width(), 463.0);
        eprintln!("{frames} checked synthetic title/menu width cases in the 4×5 logical matrix");
    }

    #[test]
    fn header_center_clamp_ellipsize_and_compact_have_no_duplicate_or_tiny_action() {
        let full = partition_header(1672.0, RU).unwrap();
        assert_eq!((full.title.start + full.title.end) * 0.5, 836.0);
        assert!(!full.compact_brand && !full.title_elided);

        let not_center = partition_header(960.0, RU).unwrap();
        assert_eq!(not_center.title.start, not_center.left.end + HEADER_GAP);
        assert!(!not_center.compact_brand && not_center.title_elided);
        check_header(not_center, 960.0, RU);

        let compact = partition_header(570.0, RU).unwrap();
        assert!(compact.compact_brand && compact.title_elided);
        check_header(compact, 570.0, RU);
        let at_min = 557.0;
        check_header(partition_header(at_min, RU).unwrap(), at_min, RU);
        assert_eq!(
            partition_header(at_min - 0.25, RU),
            Err(HeaderError::NeedsReflow {
                required_width: at_min
            })
        );
        assert_eq!(
            partition_header(400.0, HeaderMeasure { export: 0.5, ..RU }),
            Err(HeaderError::InvalidMeasurement)
        );
        let reversed = HeaderMeasure {
            regular_left: 86.0,
            compact_left: 62.0,
            export: 450.0,
            title_preferred: 285.0,
            title_min: 45.0,
        };
        let r = partition_header(720.0, reversed).unwrap();
        assert_eq!(r.title.end, r.export.start - HEADER_GAP);
        check_header(r, 720.0, reversed);
    }

    #[test]
    fn reduced_viewports_and_reference_proportions_hold_with_a_real_failure_boundary() {
        for (w, h) in [
            (960.0, 540.0),
            (950.5, 523.25),
            (898.0, 511.5),
            (810.75, 469.0),
            (728.0, 428.0),
        ] {
            check_workspace(
                partition_workspace(w, h, 48.0, 20.0).unwrap(),
                w,
                h,
                48.0,
                20.0,
            );
        }
        assert_eq!(
            partition_workspace(727.75, 480.0, 48.0, 20.0),
            Err(WorkspaceError::NeedsReflow {
                min_width: 728.0,
                min_height: 428.0
            })
        );
        assert_eq!(
            partition_workspace(960.0, 429.0, 48.1, 20.1),
            Err(WorkspaceError::NeedsReflow {
                min_width: 728.0,
                min_height: 430.0
            })
        );
        let r = partition_workspace(1672.0, 941.0, 48.0, 20.0).unwrap();
        assert!((r.program.start - 294.0).abs() <= 5.0);
        assert!((r.inspector.start - 1217.0).abs() <= 5.0);
        assert!((r.program.width() / (1672.0 - 16.0) - 0.552).abs() < 0.001);
        assert_eq!(r.timeline_toolbar_y.width(), 53.0);
        assert_eq!(r.timeline_body_y.width(), 299.0);
    }

    #[test]
    fn finite_fractional_geometry_preserves_floor_and_alignment_exhaustively() {
        let mut count = 0;
        for w in 340..4200 {
            for eighths in 0..8 {
                let width = w as f32 + eighths as f32 / 8.0;
                let h = 352.375 + ((w * 117 + 87) % 1470) as f32;
                let layout = partition_workspace(width, h, 45.125, 19.375);
                if width >= 728.0 && h >= 426.0 {
                    check_workspace(layout.unwrap(), width, h, 45.125, 19.375);
                } else {
                    assert_eq!(
                        layout,
                        Err(WorkspaceError::NeedsReflow {
                            min_width: 728.0,
                            min_height: 426.0
                        })
                    );
                }
                let m = HeaderMeasure {
                    regular_left: 334.625 + (w % 165) as f32,
                    compact_left: 303.375,
                    export: 68.5 + (w % 135) as f32,
                    title_preferred: 687.36,
                    title_min: 50.5,
                };
                match partition_header(width, m) {
                    Ok(r) => check_header(r, width, m),
                    Err(HeaderError::NeedsReflow { required_width }) => {
                        assert!(width < required_width)
                    }
                    Err(other) => panic!("unexpected {other:?}"),
                }
                count += 1;
            }
        }
        check_workspace(
            partition_workspace(MAX_LAYOUT_POINTS, MAX_LAYOUT_POINTS, 48.0, 20.0).unwrap(),
            MAX_LAYOUT_POINTS,
            MAX_LAYOUT_POINTS,
            48.0,
            20.0,
        );
        for val in [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            -0.5,
            MAX_LAYOUT_POINTS + 1.0,
        ] {
            assert_eq!(
                partition_header(val, RU),
                Err(HeaderError::InvalidMeasurement)
            );
            assert_eq!(
                partition_header(
                    960.0,
                    HeaderMeasure {
                        title_preferred: val,
                        ..RU
                    }
                ),
                Err(HeaderError::InvalidMeasurement)
            );
            assert_eq!(
                partition_workspace(960.0, val, 48.0, 20.0),
                Err(WorkspaceError::InvalidMeasurement)
            );
            assert_eq!(
                partition_workspace(960.0, 540.0, val, 20.0),
                Err(WorkspaceError::InvalidMeasurement)
            );
        }
        eprintln!("{count} fractional viewport geometries checked for command/floor containment");
    }
}
