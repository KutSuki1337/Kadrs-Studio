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

/// A reflow never hides or gives less width to existing interactive widgets.
/// The host can handle a smaller viewport explicitly using its existing
/// controls, rather than drawing a clipped but interactive substitute.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ResponsiveLayoutError {
    InvalidMeasurement,
    NeedsReflow { required_width: f32 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MediaFooterRowMeasure {
    /// Complete outer width, including any measured text/paint protection.
    pub(crate) width: f32,
    /// Complete row advance exclusive of the gap to the following row.
    pub(crate) height: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MediaFooterLayout {
    pub(crate) scroll_height: f32,
    pub(crate) footer_reserve: f32,
}

/// Fit already measured selected-media rows beneath the existing scroll area.
/// No selected asset, wide mode, or a footer that cannot fit is not a compact
/// plan. The caller must enforce the same scroll floor and row advances.
pub(crate) fn partition_media_compact_footer(
    width: f32,
    available_height: f32,
    rows: &[MediaFooterRowMeasure],
    row_gap: f32,
    viewport_floor: f32,
) -> Option<MediaFooterLayout> {
    if !(78.0..160.0).contains(&width)
        || !bounded(available_height)
        || !bounded(row_gap)
        || !matches!(viewport_floor, 40.0 | 56.0)
        || !(2..=4).contains(&rows.len())
    {
        return None;
    }

    // One gap begins below the list and each subsequent row takes one,
    // including the optional last action outside the main footer child.
    let mut footer = f64::from(row_gap) * rows.len() as f64;
    for row in rows {
        if !(row.width > 0.0 && row.width <= width) || !bounded(row.height) || row.height == 0.0 {
            return None;
        }
        footer += f64::from(row.height);
    }

    // Protect the physical bottom edge against fractional row placement
    // without borrowing from the true usable viewport.
    let footer_reserve = (footer + 3.0).ceil();
    let scroll_height = f64::from(available_height) - footer_reserve;
    if scroll_height < f64::from(viewport_floor) {
        return None;
    }
    Some(MediaFooterLayout {
        scroll_height: scroll_height as f32,
        footer_reserve: footer_reserve as f32,
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MediaSearchLayout {
    pub inline: bool,
    pub import: Span,
    pub search: Span,
}

/// Arrange the existing Import and Search widgets inline only when the full
/// required Search role can be shown. Otherwise use the same widgets in two
/// rows, with Search taking the useful width of the second row. Measurements
/// are **outer** widths, including TextEdit padding and input minimum.
pub(crate) fn partition_media_search(
    width: f32,
    import_width: f32,
    search_min_width: f32,
    gap: f32,
) -> Result<MediaSearchLayout, ResponsiveLayoutError> {
    if ![width, import_width, search_min_width, gap]
        .into_iter()
        .all(bounded)
        || width == 0.0
        || import_width < MIN_ACTION_WIDTH
        || search_min_width < MIN_ACTION_WIDTH
    {
        return Err(ResponsiveLayoutError::InvalidMeasurement);
    }
    let import = import_width.ceil();
    let search = search_min_width.ceil();
    let gap = gap.ceil();
    let min = import.max(search);
    if width < min {
        return Err(ResponsiveLayoutError::NeedsReflow {
            required_width: min,
        });
    }
    let inline = width >= import + gap + search;
    Ok(MediaSearchLayout {
        inline,
        import: Span {
            start: 0.0,
            end: import,
        },
        search: Span {
            start: if inline { import + gap } else { 0.0 },
            end: width,
        },
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ProgramFooterMeasure {
    /// Full shaped current / total text, including any padding/separator.
    pub both_clocks: f32,
    /// Larger of the two independently shaped complete fields, including
    /// any existing role labels and padding when shown on separate lines.
    pub max_single_clock: f32,
    /// Width of the existing transport group including all of its gaps.
    pub transport: f32,
    /// Width of the existing tail actions including Quality and Fullscreen.
    pub trailing: f32,
    /// Logical separation between neighboring groups.
    pub gap: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClockPlacement {
    Inline,
    OwnRow,
    SeparateRows,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ProgramFooterLayout {
    pub clocks: Span,
    pub transport: Span,
    pub trailing: Span,
    pub clock_placement: ClockPlacement,
}

/// Reserve complete clock text and both measured control groups. When
/// possible they share one row, with the playback group centered subject
/// to those reservations. Otherwise the clock fields go above the two
/// control groups. Even a very long clock is either shown whole or reports
/// explicit insufficient width, never "fit" by eliding frame numbers.
pub(crate) fn partition_program_footer(
    width: f32,
    measure: ProgramFooterMeasure,
) -> Result<ProgramFooterLayout, ResponsiveLayoutError> {
    let ProgramFooterMeasure {
        both_clocks,
        max_single_clock,
        transport,
        trailing,
        gap,
    } = measure;
    if ![
        width,
        both_clocks,
        max_single_clock,
        transport,
        trailing,
        gap,
    ]
    .into_iter()
    .all(bounded)
        || width == 0.0
        || max_single_clock == 0.0
        || both_clocks < max_single_clock
        || transport < MIN_ACTION_WIDTH
        || trailing < MIN_ACTION_WIDTH
    {
        return Err(ResponsiveLayoutError::InvalidMeasurement);
    }

    // Round reservations up in local logical points. No selected action
    // uses a smaller slot than that admitted by the original widgets.
    let both = both_clocks.ceil();
    let single = max_single_clock.ceil();
    let transport = transport.ceil();
    let trailing = trailing.ceil();
    let gap = gap.ceil();
    let min = (transport + gap + trailing).max(single);
    if width < min {
        return Err(ResponsiveLayoutError::NeedsReflow {
            required_width: min,
        });
    }
    let clock_placement = if width >= both + gap + transport + gap + trailing {
        ClockPlacement::Inline
    } else if width >= both {
        ClockPlacement::OwnRow
    } else {
        ClockPlacement::SeparateRows
    };
    let trailing_start = width - trailing;
    let transport_min = if clock_placement == ClockPlacement::Inline {
        both + gap
    } else {
        0.0
    };
    let transport_max = trailing_start - gap - transport;
    // Snap only the *layout* anchor to a logical point when centered.
    // The integer reservation can then be added without shaving a
    // fractional ULP from an originally integral action width.
    let ideal = ((width - transport) * 0.5).round();
    let start = ideal.max(transport_min).min(transport_max);
    Ok(ProgramFooterLayout {
        clocks: Span {
            start: 0.0,
            end: if clock_placement == ClockPlacement::Inline {
                both
            } else {
                width
            },
        },
        transport: Span {
            start,
            end: start + transport,
        },
        trailing: Span {
            start: trailing_start,
            end: width,
        },
        clock_placement,
    })
}

/// Paint-only horizontal geometry in the existing Program control row.
/// Translate at the row's origin and intersect both intervals with that
/// same row. The clock rows, responsive layout and all widgets stay put.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ProgramCapsule {
    pub face_x: Span,
    pub clip_x: Span,
}

/// Center the visual Float plate on the unchanged transport reservation.
/// Protect same-row clocks and trailing controls by the given logical
/// distance (the host uses two physical pixels). An optional one-pixel
/// antialias allowance is clipped to the same guarded interval. No
/// horizontal overhang is required; unaudited layouts yield no capsule.
pub(crate) fn program_transport_capsule(
    layout: ProgramFooterLayout,
    protect: f32,
) -> Option<ProgramCapsule> {
    let ProgramFooterLayout {
        clocks,
        transport,
        trailing,
        clock_placement,
    } = layout;
    let valid = |span: Span| bounded(span.start) && bounded(span.end) && span.end > span.start;
    if !bounded(protect)
        || protect == 0.0
        || ![clocks, transport, trailing].into_iter().all(valid)
        || clocks.start != 0.0
        || transport.width() < MIN_ACTION_WIDTH
        || trailing.width() < MIN_ACTION_WIDTH
        || transport.end > trailing.start
        || clocks.end > trailing.end
    {
        return None;
    }

    // Round toward the protected interval on a 1/1024pt grid. Inside our
    // extent limit the grid points are f32-exact. At extreme fractional
    // inputs this cannot round the clip back into protected text.
    const GRID: f64 = 1024.0;
    let protect = f64::from(protect);
    let lo = if clock_placement == ClockPlacement::Inline {
        let clock_end = f64::from(clocks.end);
        ((clock_end + protect) * GRID)
            .ceil()
            .max((clock_end * GRID).floor() + 1.0)
            / GRID
    } else {
        if clocks.end != trailing.end {
            return None;
        }
        // The separate clock rows are above the host's control-row clip.
        0.0
    };
    let trailing_start = f64::from(trailing.start);
    let hi = ((trailing_start - protect) * GRID)
        .floor()
        .min((trailing_start * GRID).ceil() - 1.0)
        / GRID;
    let start = f64::from(transport.start);
    let end = f64::from(transport.end);
    if start < lo || end > hi {
        return None;
    }

    const MAX_WING: f64 = 36.0;
    let aa = protect * 0.5;
    let free = (start - lo).min(hi - end);
    let wing = (free - aa).clamp(0.0, MAX_WING);
    let face_start = start - wing;
    let face_end = end + wing;
    Some(ProgramCapsule {
        face_x: Span {
            start: face_start as f32,
            end: face_end as f32,
        },
        clip_x: Span {
            start: (face_start - aa).max(lo) as f32,
            end: (face_end + aa).min(hi) as f32,
        },
    })
}

/// Place only the timeline readout paint, in an existing, already
/// intersected toolbar row. The same guard protects stock controls and
/// the row's upper/lower edges. The host chooses logical points from its
/// device scale. Invalid or clipped blocker measurements suppress paint.
pub(crate) fn timeline_readout_box(
    row_x: Span,
    row_y: Span,
    blocked_left_end: f32,
    blocked_right_start: f32,
    width: f32,
    height: f32,
    guard: f32,
) -> Option<(Span, Span)> {
    let checked = |span: Span| bounded(span.start) && bounded(span.end) && span.start < span.end;
    if !checked(row_x)
        || !checked(row_y)
        || ![blocked_left_end, blocked_right_start, width, height, guard]
            .into_iter()
            .all(bounded)
        || width == 0.0
        || height == 0.0
        || guard == 0.0
        || !(row_x.start <= blocked_left_end
            && blocked_left_end <= blocked_right_start
            && blocked_right_start <= row_x.end)
    {
        return None;
    }

    // Work in f64, then express the paint extent on a fine dyadic grid.
    // These grid points are f32-exact within the bounded viewport. Round
    // left inward, but round the actual painted extent outward so no part
    // of a measured galley is lost. For Y, the ideal center is the row's
    // exact midpoint, with at most a sub-grid outward correction per edge.
    const GRID: f64 = 1024.0;
    let down = |value: f64| (value * GRID).floor() / GRID;
    let up = |value: f64| (value * GRID).ceil() / GRID;
    let left = f64::from(blocked_left_end);
    let right = f64::from(blocked_right_start);
    let top = f64::from(row_y.start);
    let bottom = f64::from(row_y.end);
    let guard = f64::from(guard);
    let height = f64::from(height);
    let center = (top + bottom) * 0.5;
    let x0 = up(left + guard);
    let x1 = up(x0 + f64::from(width));
    let y0 = down(center - height * 0.5);
    let y1 = up(center + height * 0.5);
    if x0 <= left
        || x1 >= right
        || x1 <= x0
        || x1 > right - guard
        || y0 <= top
        || y1 >= bottom
        || y1 <= y0
        || y0 < top + guard
        || y1 > bottom - guard
    {
        return None;
    }
    Some((
        Span {
            start: x0 as f32,
            end: x1 as f32,
        },
        Span {
            start: y0 as f32,
            end: y1 as f32,
        },
    ))
}

/// Keep the existing timeline's preferred label width, expanding it only
/// as much as needed for the largest measured *role* label. Arbitrary user
/// names may still be shortened by the host. The existing text starts
/// 51pt from the left; lock and mute reserve up to 49pt at right, plus 2pt
/// of breathing room. The caller budgets its unchanged ruler, separator and
/// relevant scrollbars in `ruler_reserve`.
pub(crate) fn timeline_label_width(
    width: f32,
    role_width: f32,
    ruler_reserve: f32,
) -> Result<f32, ResponsiveLayoutError> {
    if ![width, role_width, ruler_reserve].into_iter().all(bounded)
        || width == 0.0
        || role_width == 0.0
        || ruler_reserve < MIN_ACTION_WIDTH
    {
        return Err(ResponsiveLayoutError::InvalidMeasurement);
    }
    const TEXT_AND_TRAILING: f32 = 51.0 + 49.0 + 2.0;
    let min = (role_width.ceil() + TEXT_AND_TRAILING).max(115.0);
    let ruler = ruler_reserve.ceil();
    if width < min + ruler {
        return Err(ResponsiveLayoutError::NeedsReflow {
            required_width: min + ruler,
        });
    }
    let ideal = (width * 0.125).clamp(115.0, 198.0);
    Ok(ideal.max(min).min(width - ruler))
}

/// Natural widths of one existing stock inspector slider, in logical
/// points. Caption and numeric editor include any host-side padding;
/// preferred_rail is the exact current egui spacing.slider_width.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct InspectorSliderMeasure {
    pub label_width: f32,
    pub value_width: f32,
    pub preferred_rail: f32,
    pub gap: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum InspectorSliderLayout {
    Inline { rail_width: f32 },
    LabelAbove { rail_width: f32 },
}

/// Reflow the visual caption without shortening the existing slider or
/// its numeric field. Stock egui derives the keyboard increment, numeric
/// DragValue gradient and pointer mapping from this rail, so squeezing it
/// to make room for text would change actual editing behavior.
/// Both successful paths return the input rail width exactly.
pub(crate) fn partition_inspector_slider(
    width: f32,
    measure: InspectorSliderMeasure,
) -> Result<InspectorSliderLayout, ResponsiveLayoutError> {
    let (caption, controls, gap) = inspector_slider_widths(width, measure)?;
    let required = controls.max(caption);
    if width < required {
        return Err(ResponsiveLayoutError::NeedsReflow {
            required_width: required,
        });
    }
    let rail_width = measure.preferred_rail;
    if width >= controls + gap + caption {
        Ok(InspectorSliderLayout::Inline { rail_width })
    } else {
        Ok(InspectorSliderLayout::LabelAbove { rail_width })
    }
}

/// Width for a wrapping caption shaped beforehand and supplied to the
/// *same* stock Slider. Reserve the existing rail, numeric field and both
/// inter-widget gaps, plus a two-point paint inset at the right edge.
/// min_role_width is the measured widest whole word: never wrap by
/// shortening a word, or accidentally reduce the numerical control.
pub(crate) fn inspector_slider_role_budget(
    width: f32,
    stock_rail: f32,
    value_width: f32,
    gap: f32,
    min_role_width: f32,
) -> Result<f32, ResponsiveLayoutError> {
    let measure = InspectorSliderMeasure {
        label_width: min_role_width,
        value_width,
        preferred_rail: stock_rail,
        gap,
    };
    let (min_role, controls, gap) = inspector_slider_widths(width, measure)?;
    let fixed = controls + gap + 2.0;
    let required = fixed + min_role;
    if width < required {
        return Err(ResponsiveLayoutError::NeedsReflow {
            required_width: required,
        });
    }
    Ok((width - fixed).floor())
}

fn inspector_slider_widths(
    width: f32,
    measure: InspectorSliderMeasure,
) -> Result<(f32, f32, f32), ResponsiveLayoutError> {
    let InspectorSliderMeasure {
        label_width,
        value_width,
        preferred_rail,
        gap,
    } = measure;
    // At 24pt standard interaction height a stock round handle takes
    // 19.2pt of the rail. Never endorse an accidentally tiny slider.
    const MIN_RAIL: f32 = 72.0;
    if ![width, label_width, value_width, preferred_rail, gap]
        .into_iter()
        .all(bounded)
        || width == 0.0
        || label_width == 0.0
        || value_width < MIN_ACTION_WIDTH
        || preferred_rail < MIN_RAIL
    {
        return Err(ResponsiveLayoutError::InvalidMeasurement);
    }
    // Reserve outward to whole points but never actually resize the rail.
    let caption = label_width.ceil();
    let value = value_width.ceil();
    let gap = gap.ceil();
    let controls = preferred_rail.ceil() + gap + value;
    Ok((caption, controls, gap))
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

#[cfg(test)]
mod responsive_tests {
    use super::*;

    const FOOTER: ProgramFooterMeasure = ProgramFooterMeasure {
        both_clocks: 174.5,
        max_single_clock: 83.25,
        transport: 98.75,
        trailing: 136.5,
        gap: 7.5,
    };

    fn check_search(l: MediaSearchLayout, w: f32, import: f32, search: f32, gap: f32) {
        assert_eq!(l.import.start, 0.0);
        assert!(l.import.width() >= import);
        assert_eq!(l.search.end, w);
        assert!(l.search.width() >= search);
        if l.inline {
            assert!(l.search.start - l.import.end >= gap);
        } else {
            assert_eq!(l.search.start, 0.0);
        }
    }

    fn check_footer(l: ProgramFooterLayout, w: f32, m: ProgramFooterMeasure) {
        assert_eq!(l.clocks.start, 0.0);
        assert_eq!(l.trailing.end, w);
        assert!(l.transport.start >= 0.0);
        assert!(l.transport.end <= l.trailing.start - m.gap);
        assert!(l.transport.width() >= m.transport, "{l:?}, {m:?}");
        assert!(l.trailing.width() >= m.trailing, "{l:?}, {m:?}");
        let reserv =
            m.both_clocks.ceil() + m.transport.ceil() + m.trailing.ceil() + 2.0 * m.gap.ceil();
        assert_eq!(
            l.clock_placement,
            if w >= reserv {
                ClockPlacement::Inline
            } else if w >= m.both_clocks.ceil() {
                ClockPlacement::OwnRow
            } else {
                ClockPlacement::SeparateRows
            }
        );
        if l.clock_placement == ClockPlacement::Inline {
            assert!(l.clocks.end <= l.transport.start - m.gap);
        } else {
            assert_eq!(l.clocks.end, w);
        }
        let required = if l.clock_placement == ClockPlacement::SeparateRows {
            m.max_single_clock
        } else {
            m.both_clocks
        };
        assert!(l.clocks.width() >= required);
    }

    #[test]
    fn search_keeps_complete_outer_width_and_falls_back_to_two_rows() {
        let import = 65.625;
        let search = 83.125;
        let gap = 7.125;
        let w = 158.0;
        let inline = partition_media_search(w, import, search, gap).unwrap();
        assert!(inline.inline);
        check_search(inline, w, import, search, gap);
        let narrower = partition_media_search(w - 0.25, import, search, gap).unwrap();
        assert!(!narrower.inline);
        check_search(narrower, w - 0.25, import, search, gap);
        let stacked = partition_media_search(103.5, import, search, gap).unwrap();
        assert!(!stacked.inline);
        check_search(stacked, 103.5, import, search, gap);
        assert_eq!(
            partition_media_search(83.75, import, search, gap),
            Err(ResponsiveLayoutError::NeedsReflow {
                required_width: 84.0
            })
        );
        assert_eq!(
            partition_media_search(110.0, 0.5, search, gap),
            Err(ResponsiveLayoutError::InvalidMeasurement)
        );
    }

    #[test]
    fn footer_reserves_both_clocks_or_explicitly_moves_full_fields() {
        let m = FOOTER;
        let inline = partition_program_footer(427.0, m).unwrap();
        check_footer(inline, 427.0, m);
        assert_eq!(inline.clock_placement, ClockPlacement::Inline);
        assert_eq!(inline.transport.start, 183.0);
        let stacked = partition_program_footer(426.875, m).unwrap();
        check_footer(stacked, 426.875, m);
        assert_eq!(stacked.clock_placement, ClockPlacement::OwnRow);
        let max_labels = ProgramFooterMeasure {
            both_clocks: 490.25,
            max_single_clock: 267.625,
            ..m
        };
        let two = partition_program_footer(476.125, max_labels).unwrap();
        check_footer(two, 476.125, max_labels);
        assert_eq!(two.clock_placement, ClockPlacement::SeparateRows);
        assert_eq!(
            partition_program_footer(267.75, max_labels),
            Err(ResponsiveLayoutError::NeedsReflow {
                required_width: 268.0
            })
        );

        let wide = partition_program_footer(720.0, m).unwrap();
        check_footer(wide, 720.0, m);
        assert!(((wide.transport.start + wide.transport.end) * 0.5 - 360.0).abs() <= 0.5);
        assert_eq!(wide.trailing.width(), 137.0);
    }

    #[test]
    fn timeline_role_preserves_ruler_and_keeps_wide_legacy_preference() {
        let role = 59.625;
        let ruler = 202.125;
        assert_eq!(timeline_label_width(900.0, role, ruler).unwrap(), 162.0);
        assert_eq!(timeline_label_width(1536.0, role, ruler).unwrap(), 192.0);
        assert_eq!(timeline_label_width(2100.0, role, ruler).unwrap(), 198.0);
        assert_eq!(timeline_label_width(365.0, role, ruler).unwrap(), 162.0);
        assert_eq!(
            timeline_label_width(364.875, role, ruler),
            Err(ResponsiveLayoutError::NeedsReflow {
                required_width: 365.0
            })
        );
        // Long, real role labels can exceed the old *preference* cap; do
        // not game this by shrinking the glyph measurement after the fact.
        assert_eq!(timeline_label_width(960.0, 112.625, ruler).unwrap(), 215.0);
    }

    #[test]
    fn compact_viewports_and_scaled_width_budgets_are_geometry_only() {
        let mut cases = 0;
        for (client_w, client_h) in [
            (900.0, 500.0),
            (960.0, 540.0),
            (1280.0, 720.0),
            (1536.0, 864.0),
        ] {
            let outer = partition_workspace(client_w, client_h, 48.0, 20.0).unwrap();
            let media = outer.media.width() - 18.0;
            let search_w = media - if media < 255.0 { 44.0 } else { 78.0 };
            let footer_w = outer.program.width() - 10.0;
            for text_scale in [1.0, 1.25, 1.5] {
                // A fixed synthetic width workload, not live OS-DPI or
                // font measurements. Text padding and icon response widths
                // are kept separate from the model's enlarged text.
                let import = 44.0 * text_scale + 16.0;
                let query = 51.0 * text_scale + 8.0;
                check_search(
                    partition_media_search(search_w, import, query, 8.0).unwrap(),
                    search_w,
                    import,
                    query,
                    8.0,
                );
                let m = ProgramFooterMeasure {
                    both_clocks: 164.5 * text_scale + 10.0,
                    max_single_clock: 78.25 * text_scale + 5.0,
                    transport: if footer_w >= 530.0 { 178.0 } else { 96.0 },
                    trailing: 94.5 * text_scale + 34.0,
                    gap: 8.0,
                };
                check_footer(partition_program_footer(footer_w, m).unwrap(), footer_w, m);
                let role = 54.0 * text_scale;
                let width = timeline_label_width(client_w - 18.0, role, 203.0).unwrap();
                assert!(width >= role.ceil() + 102.0 && client_w - 18.0 - width >= 203.0);
                cases += 1;
            }
        }
        eprintln!(
            "{cases} compact size/width-scale workloads with complete clocks and input roles"
        );
    }

    #[test]
    fn small_fractional_widths_and_malformed_inputs_never_fake_a_fit() {
        let mut cases = 0;
        for integer in 220..1000 {
            for substep in 0..8 {
                let w = integer as f32 + substep as f32 / 8.0;
                let m = ProgramFooterMeasure {
                    both_clocks: 500.0 - (integer % 80) as f32 * 0.231,
                    max_single_clock: 260.0 - (integer % 33) as f32 * 0.321,
                    transport: 137.0,
                    trailing: 98.0,
                    gap: 8.0,
                };
                let expected_min = m.max_single_clock.ceil().max(243.0);
                match partition_program_footer(w, m) {
                    Ok(x) => check_footer(x, w, m),
                    Err(ResponsiveLayoutError::NeedsReflow { required_width }) => {
                        assert_eq!(required_width, expected_min);
                        assert!(w < expected_min);
                    }
                    x => panic!("{x:?}"),
                }
                cases += 1;
            }
        }
        assert!(partition_program_footer(MAX_LAYOUT_POINTS, FOOTER).is_ok());
        for v in [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            -0.5,
            MAX_LAYOUT_POINTS + 0.25,
        ] {
            assert_eq!(
                partition_media_search(320.0, 84.0, v, 8.0),
                Err(ResponsiveLayoutError::InvalidMeasurement)
            );
            assert_eq!(
                partition_program_footer(v, FOOTER),
                Err(ResponsiveLayoutError::InvalidMeasurement)
            );
            assert_eq!(
                partition_program_footer(
                    480.0,
                    ProgramFooterMeasure {
                        trailing: v,
                        ..FOOTER
                    }
                ),
                Err(ResponsiveLayoutError::InvalidMeasurement)
            );
            assert_eq!(
                timeline_label_width(900.0, v, 200.0),
                Err(ResponsiveLayoutError::InvalidMeasurement)
            );
        }
        assert_eq!(
            partition_program_footer(
                480.0,
                ProgramFooterMeasure {
                    both_clocks: 81.0,
                    max_single_clock: 82.0,
                    ..FOOTER
                }
            ),
            Err(ResponsiveLayoutError::InvalidMeasurement)
        );
        eprintln!("{cases} exact fractional case budgets, including positive fit/refusal boundary");
    }
}

#[cfg(test)]
mod inspector_slider_tests {
    use super::*;

    const TITLE: InspectorSliderMeasure = InspectorSliderMeasure {
        label_width: 65.75,
        value_width: 51.5,
        preferred_rail: 100.0,
        gap: 4.0,
    };

    #[test]
    fn stock_role_budget_reserves_real_slider_value_and_two_gaps() {
        assert_eq!(
            inspector_slider_role_budget(216.0, 100.0, 56.0, 4.0, 42.0),
            Ok(50.0)
        );
        assert_eq!(
            inspector_slider_role_budget(216.875, 100.0, 56.0, 4.0, 42.0),
            Ok(50.0)
        );
        assert_eq!(
            inspector_slider_role_budget(208.0, 100.0, 56.0, 4.0, 42.0),
            Ok(42.0)
        );
        assert_eq!(
            inspector_slider_role_budget(207.875, 100.0, 56.0, 4.0, 42.0),
            Err(ResponsiveLayoutError::NeedsReflow {
                required_width: 208.0
            })
        );
        assert_eq!(
            inspector_slider_role_budget(216.0, 100.0, 56.0, 4.0, 50.125),
            Err(ResponsiveLayoutError::NeedsReflow {
                required_width: 217.0
            })
        );
        // Fractional measured widths are rounded outward individually.
        assert_eq!(
            inspector_slider_role_budget(221.25, 100.125, 56.25, 4.125, 42.0),
            Ok(51.0)
        );
        assert_eq!(
            inspector_slider_role_budget(216.0, 100.0, 56.0, 4.0, f32::NAN),
            Err(ResponsiveLayoutError::InvalidMeasurement)
        );
    }

    #[test]
    fn exact_inline_boundary_reflows_caption_and_never_resizes_numeric_rail() {
        let inline = InspectorSliderLayout::Inline { rail_width: 100.0 };
        let reflow = InspectorSliderLayout::LabelAbove { rail_width: 100.0 };
        // ceil(title)66 + ceil(value)52 + rail100 +2*gap4 = 226.
        assert_eq!(partition_inspector_slider(226.0, TITLE), Ok(inline));
        assert_eq!(partition_inspector_slider(225.875, TITLE), Ok(reflow));
        assert_eq!(partition_inspector_slider(156.0, TITLE), Ok(reflow));
        assert_eq!(
            partition_inspector_slider(155.875, TITLE),
            Err(ResponsiveLayoutError::NeedsReflow {
                required_width: 156.0
            })
        );
        let long = InspectorSliderMeasure {
            label_width: 192.125,
            ..TITLE
        };
        assert_eq!(partition_inspector_slider(193.0, long), Ok(reflow));
        assert_eq!(
            partition_inspector_slider(192.875, long),
            Err(ResponsiveLayoutError::NeedsReflow {
                required_width: 193.0
            })
        );
    }

    #[test]
    fn actual_client_size_cases_are_width_budgets_not_clock_or_slider_values() {
        let mut cases = 0;
        for (client_w, client_h) in [
            (900.0, 500.0),
            (960.0, 540.0),
            (1280.0, 720.0),
            (1536.0, 864.0),
        ] {
            let outer = partition_workspace(client_w, client_h, 48.0, 20.0).unwrap();
            let available = outer.inspector.width() - 18.0;
            for (scale, base_caption, base_value) in
                [(1.0, 65.75, 35.5), (1.25, 68.5, 37.125), (1.5, 70.0, 38.25)]
            {
                // Synthetic shaped body widths and explicit outer number
                // padding: this is not a galley, DPI, or screenshot test.
                let label = base_caption * scale;
                let numeric = base_value * scale + 16.0;
                let m = InspectorSliderMeasure {
                    label_width: label,
                    value_width: numeric,
                    ..TITLE
                };
                let expected = if available >= 100.0 + label.ceil() + numeric.ceil() + 8.0 {
                    InspectorSliderLayout::Inline { rail_width: 100.0 }
                } else {
                    InspectorSliderLayout::LabelAbove { rail_width: 100.0 }
                };
                assert_eq!(partition_inspector_slider(available, m).unwrap(), expected);
                cases += 1;
            }
        }
        eprintln!("{cases} compact/ordinary client point budgets with unchanged rail");
    }

    #[test]
    fn fractional_stock_rail_is_bit_exact_and_bad_measurements_fail_closed() {
        let rail = 100.375_f32;
        let m = InspectorSliderMeasure {
            preferred_rail: rail,
            gap: 4.125,
            ..TITLE
        };
        let mut tested = 0;
        for whole in 109..260 {
            for step in 0..8 {
                let w = whole as f32 + step as f32 / 8.0;
                let result = partition_inspector_slider(w, m);
                match (w >= 158.0, w >= 229.0, result) {
                    (false, false, Err(ResponsiveLayoutError::NeedsReflow { required_width })) => {
                        assert_eq!(required_width, 158.0);
                    }
                    (true, false, Ok(InspectorSliderLayout::LabelAbove { rail_width }))
                    | (true, true, Ok(InspectorSliderLayout::Inline { rail_width })) => {
                        assert_eq!(rail_width.to_bits(), rail.to_bits());
                    }
                    state => panic!("{w}: {state:?}"),
                }
                tested += 1;
            }
        }
        assert_eq!(
            partition_inspector_slider(
                230.0,
                InspectorSliderMeasure {
                    preferred_rail: 71.875,
                    ..TITLE
                }
            ),
            Err(ResponsiveLayoutError::InvalidMeasurement)
        );
        assert_eq!(
            partition_inspector_slider(
                230.0,
                InspectorSliderMeasure {
                    value_width: 23.875,
                    ..TITLE
                }
            ),
            Err(ResponsiveLayoutError::InvalidMeasurement)
        );
        for val in [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            -0.5,
            MAX_LAYOUT_POINTS + 0.25,
        ] {
            for r in [
                partition_inspector_slider(val, TITLE),
                partition_inspector_slider(
                    230.0,
                    InspectorSliderMeasure {
                        label_width: val,
                        ..TITLE
                    },
                ),
                partition_inspector_slider(
                    230.0,
                    InspectorSliderMeasure {
                        value_width: val,
                        ..TITLE
                    },
                ),
                partition_inspector_slider(
                    230.0,
                    InspectorSliderMeasure {
                        preferred_rail: val,
                        ..TITLE
                    },
                ),
                partition_inspector_slider(230.0, InspectorSliderMeasure { gap: val, ..TITLE }),
            ] {
                assert_eq!(r, Err(ResponsiveLayoutError::InvalidMeasurement));
            }
        }
        eprintln!("{tested} fractional compact thresholds and bit-identical stock rail checks");
    }
}

#[cfg(test)]
mod transport_capsule_tests {
    use super::*;

    const D_COMPACT: ProgramFooterMeasure = ProgramFooterMeasure {
        both_clocks: 192.0,
        max_single_clock: 96.0,
        transport: 107.0,
        trailing: 103.0,
        gap: 5.0,
    };
    const D_WIDE: ProgramFooterMeasure = ProgramFooterMeasure {
        transport: 182.0,
        trailing: 132.0,
        ..D_COMPACT
    };

    fn valid(layout: ProgramFooterLayout, protect: f32, plate: ProgramCapsule) {
        let x = plate.face_x;
        let clip = plate.clip_x;
        let center = layout.transport;
        assert!(x.start <= center.start && x.end >= center.end);
        assert!(x.start >= clip.start && x.end <= clip.end);
        assert!(clip.start >= 0.0);
        // Keep inequality checks on the exact represented f32 inputs in f64;
        // testing with f32 differences could hide a rounded-in clip.
        assert!(f64::from(clip.end) <= f64::from(layout.trailing.start) - f64::from(protect));
        if layout.clock_placement == ClockPlacement::Inline {
            assert!(f64::from(clip.start) >= f64::from(layout.clocks.end) + f64::from(protect));
        }
        let left = f64::from(center.start) - f64::from(x.start);
        let right = f64::from(x.end) - f64::from(center.end);
        assert!((left - right).abs() <= 0.002, "left={left} right={right}");
        assert!((0.0..=36.001).contains(&left) && (0.0..=36.001).contains(&right));
    }

    #[test]
    fn roomy_plate_widens_symmetrically_without_changing_original_control_size() {
        let layout = partition_program_footer(829.0, D_WIDE).unwrap();
        let plate = program_transport_capsule(layout, 2.0).unwrap();
        valid(layout, 2.0, plate);
        assert_eq!(
            layout.transport,
            Span {
                start: 324.0,
                end: 506.0
            }
        );
        assert_eq!(
            plate.face_x,
            Span {
                start: 288.0,
                end: 542.0
            }
        );
        assert_eq!(
            plate.clip_x,
            Span {
                start: 287.0,
                end: 543.0
            }
        );
        assert_eq!(plate.face_x.width(), 254.0);
    }

    #[test]
    fn compact_and_long_clocks_stay_in_their_existing_rows() {
        let compact = partition_program_footer(466.0, D_COMPACT).unwrap();
        let capsule = program_transport_capsule(compact, 2.0).unwrap();
        valid(compact, 2.0, capsule);
        assert_eq!(compact.clock_placement, ClockPlacement::Inline);
        assert_eq!(
            compact.transport,
            Span {
                start: 197.0,
                end: 304.0
            }
        );
        assert_eq!(
            capsule.face_x,
            Span {
                start: 195.0,
                end: 306.0
            }
        );
        assert_eq!(capsule.clip_x.start, 194.0);

        let long = ProgramFooterMeasure {
            both_clocks: 260.0,
            ..D_COMPACT
        };
        let minimum = partition_program_footer(215.0, long).unwrap();
        let capsule = program_transport_capsule(minimum, 2.0).unwrap();
        valid(minimum, 2.0, capsule);
        assert_eq!(minimum.clock_placement, ClockPlacement::SeparateRows);
        assert_eq!(minimum.transport, capsule.face_x);
        assert_eq!(capsule.clip_x.start, 0.0);
        assert_eq!(capsule.clip_x.end, 108.0);
        let stacked = partition_program_footer(355.0, long).unwrap();
        assert_eq!(stacked.clock_placement, ClockPlacement::OwnRow);
        valid(
            stacked,
            2.0,
            program_transport_capsule(stacked, 2.0).unwrap(),
        );
    }

    #[test]
    fn rejects_missing_or_inconsistent_reservations_instead_of_overpainting() {
        let layout = partition_program_footer(466.0, D_COMPACT).unwrap();
        for protect in [0.0, f32::NAN, f32::INFINITY, -1.0, 5.125, MAX_LAYOUT_POINTS] {
            assert_eq!(program_transport_capsule(layout, protect), None);
        }
        for bad in [
            ProgramFooterLayout {
                clocks: Span {
                    start: 0.0,
                    end: layout.transport.start + 1.0,
                },
                ..layout
            },
            ProgramFooterLayout {
                transport: Span {
                    start: 203.0,
                    end: layout.trailing.start + 0.5,
                },
                ..layout
            },
            ProgramFooterLayout {
                trailing: Span {
                    start: 360.0,
                    end: f32::INFINITY,
                },
                ..layout
            },
            ProgramFooterLayout {
                trailing: Span {
                    start: 360.0,
                    end: 360.0,
                },
                ..layout
            },
            ProgramFooterLayout {
                clock_placement: ClockPlacement::OwnRow,
                ..layout
            },
        ] {
            assert_eq!(program_transport_capsule(bad, 2.0), None);
        }
    }

    #[test]
    fn fractional_guards_and_long_labels_preserve_untouched_compact_and_wide_slots() {
        let mut cases = 0;
        for whole in 290..1500 {
            for substep in 0..4 {
                let w = whole as f32 + substep as f32 * 0.127;
                let standard = if w >= 530.0 { D_WIDE } else { D_COMPACT };
                let layout = partition_program_footer(
                    w,
                    ProgramFooterMeasure {
                        both_clocks: 176.0 + (whole % 78) as f32 * 1.319,
                        trailing: standard.trailing + (whole % 10) as f32,
                        ..standard
                    },
                )
                .unwrap();
                for protect in [1.0, 2.0 / 1.5, 2.0, 2.0 / 0.75] {
                    valid(
                        layout,
                        protect,
                        program_transport_capsule(layout, protect).unwrap(),
                    );
                    cases += 1;
                }
            }
        }
        let max = partition_program_footer(MAX_LAYOUT_POINTS, D_WIDE).unwrap();
        for guard in [f32::MIN_POSITIVE, 2.0 / 1.75, 38.125, 128.0] {
            valid(max, guard, program_transport_capsule(max, guard).unwrap());
        }
        eprintln!(
            "{cases} same-row geometric cases across fractional widths/scales; no native DPI claim"
        );
    }
}

#[cfg(test)]
mod timeline_readout_tests {
    use super::*;

    fn span(start: f32, end: f32) -> Span {
        Span { start, end }
    }

    fn assert_inside(
        row_x: Span,
        row_y: Span,
        blockers: (f32, f32),
        dimensions: (f32, f32),
        guard: f32,
        plate: (Span, Span),
    ) {
        let f = f64::from;
        let (x, y) = plate;
        let (left, right) = blockers;
        let (width, height) = dimensions;
        assert!(row_x.start <= x.start && x.end <= row_x.end);
        assert!(f(x.start) - f(left) >= f(guard));
        assert!(f(right) - f(x.end) >= f(guard));
        assert!(f(y.start) - f(row_y.start) >= f(guard));
        assert!(f(row_y.end) - f(y.end) >= f(guard));
        assert!(f(x.end) - f(x.start) >= f(width));
        assert!(f(y.end) - f(y.start) >= f(height));
        assert!(f(x.start) - f(left) - f(guard) <= 1.0 / 1024.0);
        let y_mid = |s: Span| (f(s.start) + f(s.end)) * 0.5;
        assert!((y_mid(row_y) - y_mid(y)).abs() <= 0.5 / 1024.0);
    }

    #[test]
    fn readout_uses_existing_toolbar_gap_at_compact_and_wide_nominal_sizes() {
        for (window, toolbar_y, left, zoom_left) in [
            (900.0, 291.0, 505.0, 730.0),
            (960.0, 318.0, 505.0, 790.0),
            (1280.0, 438.0, 505.0, 1110.0),
            (1536.0, 528.0, 505.0, 1366.0),
        ] {
            // Conservative fixture budgets; not actual live Response bounds.
            let row_x = span(9.0, window - 9.0);
            let row_y = span(toolbar_y, toolbar_y + 26.0);
            let plate =
                timeline_readout_box(row_x, row_y, left, zoom_left, 94.0, 17.0, 2.0).unwrap();
            assert_inside(row_x, row_y, (left, zoom_left), (94.0, 17.0), 2.0, plate);
            assert_eq!(plate.0.start, left + 2.0);
            assert_eq!(plate.1, span(toolbar_y + 4.5, toolbar_y + 21.5));
        }
    }

    #[test]
    fn half_open_exact_fit_and_smaller_row_or_blocker_gap_refuses() {
        let row_x = span(12.0, 269.0);
        let row_y = span(21.0, 42.0);
        let plate = timeline_readout_box(row_x, row_y, 95.0, 193.0, 94.0, 17.0, 2.0);
        assert_eq!(plate, Some((span(97.0, 191.0), span(23.0, 40.0))));
        assert_eq!(
            timeline_readout_box(row_x, row_y, 95.0, 192.999, 94.0, 17.0, 2.0),
            None
        );
        assert_eq!(
            timeline_readout_box(row_x, span(21.0, 41.998), 95.0, 193.0, 94.0, 17.0, 2.0),
            None
        );
        assert_eq!(
            timeline_readout_box(row_x, row_y, 95.0, 193.0, 94.0001, 17.0, 2.0),
            None
        );
        // After clipping, malformed blocker input isn't nudged or guessed.
        assert_eq!(
            timeline_readout_box(row_x, row_y, 11.99, 210.0, 94.0, 17.0, 2.0),
            None
        );
        assert_eq!(
            timeline_readout_box(row_x, row_y, 95.0, 270.0, 94.0, 17.0, 2.0),
            None
        );
        assert!(timeline_readout_box(row_x, row_y, 12.0, 269.0, 94.0, 17.0, 2.0).is_some());
    }

    #[test]
    fn fractional_measured_widths_and_physical_guard_are_never_rounded_in() {
        let mut cases = 0;
        for whole in 300..1700 {
            for substep in 0..4 {
                let left = whole as f32 * 0.1367 + substep as f32 * 0.081;
                let right = left + 133.911;
                let a = span(4.5, f32::max(right + 2.331, 274.5));
                let b = span(left + 8.729, left + 35.681);
                let width = 90.34 + (whole % 40) as f32 * 0.157;
                let height = 16.0 + substep as f32 * 0.211;
                for scale in [0.75, 1.0, 1.25, 1.5, 2.0] {
                    let guard = 2.0_f32 / scale;
                    let plate =
                        timeline_readout_box(a, b, left, right, width, height, guard).unwrap();
                    assert_inside(a, b, (left, right), (width, height), guard, plate);
                    cases += 1;
                }
            }
        }
        let a = span(MAX_LAYOUT_POINTS - 208.0, MAX_LAYOUT_POINTS);
        let b = span(MAX_LAYOUT_POINTS - 26.125, MAX_LAYOUT_POINTS);
        let left = a.start + 9.125;
        let right = a.end - 3.125;
        let guard = 2.0 / 1.5;
        let plate = timeline_readout_box(a, b, left, right, 98.625, 17.625, guard).unwrap();
        assert_inside(a, b, (left, right), (98.625, 17.625), guard, plate);
        eprintln!("{cases} fractional measured-geometry cases; not a native DPI run");
    }

    #[test]
    fn rejects_nonfinite_reversed_nonpositive_and_extreme_bounds() {
        let a = span(8.0, 900.0);
        let b = span(290.0, 316.0);
        for bad in [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            -0.5,
            MAX_LAYOUT_POINTS + 0.25,
        ] {
            for result in [
                timeline_readout_box(span(bad, 900.0), b, 400.0, 740.0, 94.0, 17.0, 2.0),
                timeline_readout_box(a, span(290.0, bad), 400.0, 740.0, 94.0, 17.0, 2.0),
                timeline_readout_box(a, b, bad, 740.0, 94.0, 17.0, 2.0),
                timeline_readout_box(a, b, 400.0, bad, 94.0, 17.0, 2.0),
                timeline_readout_box(a, b, 400.0, 740.0, bad, 17.0, 2.0),
                timeline_readout_box(a, b, 400.0, 740.0, 94.0, bad, 2.0),
                timeline_readout_box(a, b, 400.0, 740.0, 94.0, 17.0, bad),
            ] {
                assert_eq!(result, None);
            }
        }
        assert_eq!(
            timeline_readout_box(span(940.0, 900.0), b, 400.0, 740.0, 94.0, 17.0, 2.0),
            None
        );
        assert_eq!(
            timeline_readout_box(a, b, 741.0, 740.0, 94.0, 17.0, 2.0),
            None
        );
        assert_eq!(
            timeline_readout_box(a, b, 740.0, 740.0, 94.0, 17.0, 2.0),
            None
        );
        assert_eq!(
            timeline_readout_box(a, b, 400.0, 740.0, 0.0, 17.0, 2.0),
            None
        );
        assert_eq!(
            timeline_readout_box(a, b, 400.0, 740.0, 94.0, 0.0, 2.0),
            None
        );
        assert_eq!(
            timeline_readout_box(a, b, 400.0, 740.0, 94.0, 17.0, 0.0),
            None
        );
    }
}

#[cfg(test)]
mod media_compact_footer_tests {
    use super::*;

    const fn row(width: f32, height: f32) -> MediaFooterRowMeasure {
        MediaFooterRowMeasure { width, height }
    }

    #[test]
    fn compact_roles_measurements_reserve_only_the_rows_actually_drawn() {
        let cases: &[(f32, f32, f32, &[MediaFooterRowMeasure], f32, f32)] = &[
            // 900/960, audio only: the existing menu and true count.
            (
                98.0,
                162.0,
                40.0,
                &[row(97.0, 24.0), row(47.0, 14.0)],
                49.0,
                113.0,
            ),
            // Same compact width, selected ordinary video / exact Native video.
            (
                98.0,
                162.0,
                40.0,
                &[row(97.0, 24.0), row(94.0, 28.0), row(47.0, 14.0)],
                81.0,
                81.0,
            ),
            (
                98.0,
                162.0,
                40.0,
                &[
                    row(97.0, 24.0),
                    row(94.0, 28.0),
                    row(47.0, 14.0),
                    row(97.0, 28.0),
                ],
                113.0,
                49.0,
            ),
            // 1536 genuine 1.5x and ordinary 1280 with one-line event action.
            (
                106.667,
                201.25,
                40.0,
                &[
                    row(105.4, 24.0),
                    row(101.3, 29.333),
                    row(48.0, 14.667),
                    row(106.0, 29.333),
                ],
                117.0,
                84.25,
            ),
            (
                152.0,
                301.25,
                56.0,
                &[row(102.0, 24.0), row(137.0, 14.0), row(47.0, 14.0)],
                67.0,
                234.25,
            ),
        ];

        for &(width, available, floor, rows, reserve, view) in cases {
            assert_eq!(
                partition_media_compact_footer(width, available, rows, 4.0, floor),
                Some(MediaFooterLayout {
                    scroll_height: view,
                    footer_reserve: reserve,
                }),
                "width {width}, floor {floor}, rows {rows:?}"
            );
        }
    }

    #[test]
    fn exact_edges_floors_and_noncompact_layout_are_not_coerced() {
        let rows = [row(78.0, 24.0), row(46.0, 14.0)];
        for (height, floor) in [(89.0_f32, 40.0), (105.0, 56.0)] {
            let below = f32::from_bits(height.to_bits() - 1);
            let above = f32::from_bits(height.to_bits() + 1);
            assert!(partition_media_compact_footer(78.0, below, &rows, 4.0, floor).is_none());
            assert_eq!(
                partition_media_compact_footer(78.0, height, &rows, 4.0, floor),
                Some(MediaFooterLayout {
                    scroll_height: floor,
                    footer_reserve: 49.0,
                })
            );
            assert!(partition_media_compact_footer(78.0, above, &rows, 4.0, floor).is_some());
        }
        let edge_low = f32::from_bits(78.0_f32.to_bits() - 1);
        let edge_high = f32::from_bits(160.0_f32.to_bits() - 1);
        for width in [edge_low, 160.0, 198.0, 231.0, 1000.0] {
            assert!(partition_media_compact_footer(width, 300.0, &rows, 4.0, 40.0).is_none());
        }
        assert!(partition_media_compact_footer(edge_high, 300.0, &rows, 4.0, 40.0).is_some());
        assert!(partition_media_compact_footer(98.0, 162.0, &[], 4.0, 40.0).is_none());

        // Measurements are accepted as complete, never shrunk to make them fit.
        let over = f32::from_bits(98.0_f32.to_bits() + 1);
        let bad = [row(over, 14.0), rows[1]];
        assert!(partition_media_compact_footer(98.0, 162.0, &bad, 4.0, 40.0).is_none());
    }

    #[test]
    fn invalid_measurements_fail_closed_without_an_artificial_scroll_area() {
        let rows = [row(95.0, 24.0), row(47.0, 14.0)];
        for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.0, f32::MAX] {
            assert!(partition_media_compact_footer(invalid, 150.0, &rows, 4.0, 40.0).is_none());
            assert!(partition_media_compact_footer(98.0, invalid, &rows, 4.0, 40.0).is_none());
            assert!(partition_media_compact_footer(98.0, 150.0, &rows, invalid, 40.0).is_none());
            assert!(partition_media_compact_footer(98.0, 150.0, &rows, 4.0, invalid).is_none());
            for bad in [row(invalid, 24.0), row(95.0, invalid)] {
                assert!(
                    partition_media_compact_footer(98.0, 150.0, &[bad, rows[1]], 4.0, 40.0)
                        .is_none()
                );
            }
        }
        for floor in [0.0, 39.9, 40.01, 55.99, 56.01, 64.0] {
            assert!(partition_media_compact_footer(98.0, 150.0, &rows, 4.0, floor).is_none());
        }
        for zeros in [row(0.0, 24.0), row(95.0, -0.0)] {
            assert!(
                partition_media_compact_footer(98.0, 150.0, &[zeros, rows[1]], 4.0, 40.0).is_none()
            );
        }
        for count in [1, 5] {
            assert!(
                partition_media_compact_footer(98.0, 150.0, &vec![rows[0]; count], 4.0, 40.0)
                    .is_none()
            );
        }
        assert!(partition_media_compact_footer(
            98.0,
            MAX_LAYOUT_POINTS,
            &[rows[0], row(40.0, MAX_LAYOUT_POINTS)],
            4.0,
            40.0,
        )
        .is_none());
    }

    #[test]
    fn reserve_and_viewport_partition_stay_conservative_at_fractional_layouts() {
        // Independent expected arithmetic uses exact thirty-seconds of a point.
        let mut cases = 0;
        for count in 2_i32..=4 {
            for w in 0_i32..128 {
                let width = 78.0 + 0.625 * w as f32;
                for g in 0_i32..32 {
                    let gaps32 = 96 + g * 5;
                    let raw32: i32 = (0..count)
                        .map(|i| 416 + (w + i * 19 + g) % 512)
                        .sum::<i32>()
                        + gaps32 * count;
                    let exact_reserve = ((raw32 + 96 + 31) / 32) as f32;
                    let rows: Vec<_> = (0..count)
                        .map(|i| row(width - 1.25, (416 + (w + i * 19 + g) % 512) as f32 / 32.0))
                        .collect();
                    for floor in [40.0, 56.0] {
                        for headroom in [-0.03125, 0.0, 0.28125] {
                            let available = exact_reserve + floor + headroom;
                            let actual = partition_media_compact_footer(
                                width,
                                available,
                                &rows,
                                gaps32 as f32 / 32.0,
                                floor,
                            );
                            if headroom < 0.0 {
                                assert!(actual.is_none());
                            } else {
                                let got = actual.expect("exact usable floor fits");
                                assert_eq!(got.footer_reserve, exact_reserve);
                                assert_eq!(got.scroll_height, floor + headroom);
                                assert!(got.footer_reserve >= raw32 as f32 / 32.0 + 3.0);
                                assert!(got.footer_reserve < raw32 as f32 / 32.0 + 4.0);
                                assert_eq!(got.scroll_height + got.footer_reserve, available);
                            }
                            cases += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 73_728);
    }
}
