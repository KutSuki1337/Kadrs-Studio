//! Shared desktop chrome and source thumbnails. UI rendering is not a copy of
//! the design reference: every card image comes from its actual local media.
use super::liquid_glass_motion::{ButtonFrame, ButtonInput, ButtonMotion};
use eframe::egui::{self, Align2, Color32 as C, FontId, Rect, RichText, Sense, Stroke};
use kadrs::{
    media::MediaTools,
    model::{Clip, Media},
};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
};

// Chassis colours are independent of decoded picture, waveform, and selection data.
pub(super) const BACKGROUND: C = C::from_rgb(241, 245, 251);
pub(super) const PANEL: C = C::from_rgb(248, 250, 253);
pub(super) const MONITOR: C = C::from_rgb(16, 23, 36);
pub(super) const PREVIEW_TEXT: C = C::from_rgb(247, 249, 253);
pub(super) const PREVIEW_MUTED: C = C::from_rgb(187, 200, 219);
pub(super) const SURFACE: C = C::from_rgb(237, 242, 248);
pub(super) const SURFACE_HOVER: C = C::from_rgb(229, 239, 251);
pub(super) const LINE: C = C::from_rgb(216, 224, 235);
pub(super) const TEXT: C = C::from_rgb(20, 22, 26);
pub(super) const MUTED: C = C::from_rgb(93, 104, 119);
// Keep existing semantic token names for all call sites. MINT now means
// accessible active blue; MINT_DARK is a *flat selection surface*, not text.
pub(super) const MINT: C = C::from_rgb(0, 95, 205);
pub(super) const MINT_DARK: C = C::from_rgb(217, 234, 255);
pub(super) const ACCENT: C = C::from_rgb(0, 122, 255);
pub(super) const PRIMARY: C = C::from_rgb(0, 102, 214);
pub(super) const PRIMARY_INK: C = C::WHITE;
pub(super) const PLAYHEAD: C = C::from_rgb(218, 91, 0);
pub(super) const PLAYHEAD_INK: C = C::from_rgb(20, 22, 26);
pub(super) const AUDIO_SURFACE: C = C::from_rgb(189, 217, 255);
pub(super) const AUDIO_WAVEFORM: C = C::from_rgb(0, 99, 210);
pub(super) const TITLE_SURFACE: C = C::from_rgb(222, 210, 255);
pub(super) const VIDEO: C = C::from_rgb(35, 83, 143);
pub(super) const AUDIO: C = C::from_rgb(21, 95, 120);
pub(super) const TITLE: C = C::from_rgb(139, 73, 16);
pub(super) const ALT_TRACK: C = C::from_rgb(98, 70, 159);
const TOOLBAR: C = C::from_rgb(242, 245, 250);
const INPUT: C = C::from_rgb(248, 250, 252);
const FOCUS: C = C::from_rgb(0, 103, 207);
const FOCUS_ON_PRIMARY: C = C::from_rgb(228, 243, 255);
const DISABLED: C = C::from_rgb(98, 109, 125);
pub(super) const SPACE: f32 = 4.0;
pub(super) const GUTTER: f32 = 8.0;
pub(super) const RADIUS: u8 = 8;
pub(super) const TRACK_RADIUS: u8 = 5;

pub(super) fn configure(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.visuals = egui::Visuals::light();
    style.visuals.panel_fill = PANEL;
    style.visuals.window_fill = PANEL;
    style.visuals.faint_bg_color = SURFACE;
    style.visuals.extreme_bg_color = INPUT;
    style.visuals.code_bg_color = SURFACE;
    style.visuals.override_text_color = None;
    style.visuals.selection.bg_fill = MINT_DARK;
    style.visuals.selection.stroke = Stroke::new(1.0_f32, MINT);
    style.visuals.window_stroke = Stroke::new(1.0_f32, LINE);
    style.visuals.window_corner_radius = egui::CornerRadius::same(16);
    style.visuals.menu_corner_radius = egui::CornerRadius::same(10);
    style.visuals.hyperlink_color = MINT;
    style.visuals.warn_fg_color = TITLE;
    style.visuals.error_fg_color = C::from_rgb(164, 34, 41);
    style.visuals.window_shadow = egui::epaint::Shadow {
        offset: [0, 3],
        blur: 15,
        spread: 0,
        color: C::from_rgba_unmultiplied(32, 55, 90, 20),
    };
    style.visuals.popup_shadow = egui::epaint::Shadow {
        offset: [0, 2],
        blur: 11,
        spread: 0,
        color: C::from_rgba_unmultiplied(32, 55, 90, 22),
    };
    style.visuals.widgets.noninteractive.bg_fill = PANEL;
    style.visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, LINE);
    style.visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT);
    for widget in [
        &mut style.visuals.widgets.noninteractive,
        &mut style.visuals.widgets.inactive,
        &mut style.visuals.widgets.hovered,
        &mut style.visuals.widgets.active,
        &mut style.visuals.widgets.open,
    ] {
        widget.corner_radius = egui::CornerRadius::same(RADIUS);
        // An egui widget or control remains as precisely sized as before.
        widget.expansion = 0.0;
    }
    style.visuals.widgets.inactive.bg_fill = INPUT;
    style.visuals.widgets.inactive.weak_bg_fill = SURFACE;
    style.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, LINE);
    style.visuals.widgets.inactive.fg_stroke = Stroke::new(1.2_f32, TEXT);
    style.visuals.widgets.hovered.bg_fill = SURFACE_HOVER;
    style.visuals.widgets.hovered.weak_bg_fill = SURFACE_HOVER;
    style.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, C::from_rgb(180, 203, 231));
    style.visuals.widgets.hovered.fg_stroke = Stroke::new(1.3_f32, TEXT);
    style.visuals.widgets.active.bg_fill = MINT_DARK;
    style.visuals.widgets.active.weak_bg_fill = MINT_DARK;
    style.visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, FOCUS);
    style.visuals.widgets.active.fg_stroke = Stroke::new(1.3_f32, MINT);
    style.visuals.widgets.open.bg_fill = SURFACE_HOVER;
    style.visuals.widgets.open.weak_bg_fill = SURFACE_HOVER;
    style.visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, LINE);
    style.visuals.widgets.open.fg_stroke = Stroke::new(1.2_f32, TEXT);
    style.visuals.slider_trailing_fill = true;
    style.visuals.handle_shape = egui::style::HandleShape::Circle;
    // Keep original control spacing and input geometry for Stage A.
    style.spacing.button_padding = egui::vec2(8.0, 4.0);
    style.spacing.item_spacing = egui::vec2(8.0, 4.0);
    style.spacing.interact_size = egui::vec2(40.0, 24.0);
    style.spacing.window_margin = egui::Margin::same(12);
    style.spacing.menu_margin = egui::Margin::same(4);
    ctx.set_style(style);
}

#[derive(Clone, Copy, Debug)]
pub(super) struct DesktopLayout {
    pub media_width: f32,
    pub inspector_width: f32,
    pub timeline_height: f32,
}

pub(super) fn layout(screen: egui::Vec2) -> DesktopLayout {
    let w = screen.x.max(420.0);
    let h = screen.y.max(360.0);
    let compact = w < 1180.0;
    // Leave usable room for the viewer even after OS scaling makes the same
    // physical viewport narrower in logical points. No strip can grow without bound.
    let mut media = (w * if compact { 0.24 } else { 0.2695 }).clamp(174.0, 560.0);
    let mut inspector = (w * if compact { 0.25 } else { 0.237 }).clamp(198.0, 490.0);
    let side_limit = w - (w * 0.41).clamp(188.0, 520.0);
    if media + inspector > side_limit {
        let factor = side_limit / (media + inspector);
        media *= factor;
        inspector *= factor;
    }
    DesktopLayout {
        media_width: media.round(),
        inspector_width: inspector.round(),
        timeline_height: (h * 0.408)
            .clamp(164.0, (h - 260.0).clamp(164.0, 480.0))
            .round(),
    }
}

pub(super) fn panel_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(PANEL)
        .stroke(Stroke::new(1.0_f32, LINE))
        .corner_radius(12)
        .inner_margin(egui::Margin::same(8))
}

pub(super) fn monitor_frame() -> egui::Frame {
    panel_frame().inner_margin(egui::Margin::symmetric(4, 4))
}

pub(super) fn bar_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(TOOLBAR)
        .stroke(Stroke::new(1.0_f32, LINE))
        .inner_margin(egui::Margin::symmetric(8, 4))
}

/// Preserve the ordinary egui Button response (no duplicate hit area, no
/// synthetic command). The Stage A spring is confined to icon_action.
pub(super) fn primary_button(label: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).strong().color(PRIMARY_INK))
        .fill(PRIMARY)
        .stroke(Stroke::NONE)
        .corner_radius(9)
}

/// Shape both already formatted Program timecodes without eliding digits.
/// The footer chooses a measured slot; the only supported break is between
/// the complete clocks. No formatting of frame counts or input handling here.
pub(super) fn program_timecode_galley(
    ui: &egui::Ui,
    current: &str,
    total: &str,
    stacked: bool,
) -> Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::default();
    let span = |color| egui::TextFormat {
        font_id: FontId::monospace(11.0),
        color,
        ..Default::default()
    };
    job.append(current, 0.0, span(MINT));
    job.append(if stacked { "\n/ " } else { "  /  " }, 0.0, span(MUTED));
    job.append(total, 0.0, span(MUTED));
    ui.fonts(|fonts| fonts.layout_job(job))
}

/// Paint only the complete existing held Program label in the actual unused
/// timeline toolbar gap. The caller owns clock/pixel readiness and interaction.
pub(super) fn paint_timeline_readout(
    painter: &egui::Painter,
    row: Rect,
    left_end: f32,
    right_start: f32,
    label: &str,
) {
    use super::liquid_glass_layout::{timeline_readout_box, Span};

    if !row.is_finite() || label.len() > 64 {
        return;
    }
    let mut fields = label.split(':');
    for field in 0..4 {
        let Some(digits) = fields.next() else {
            return;
        };
        if digits.len() < 2
            || (matches!(field, 1 | 2) && digits.len() != 2)
            || !digits.bytes().all(|byte| byte.is_ascii_digit())
        {
            return;
        }
    }
    if fields.next().is_some() {
        return;
    }
    let visible = row.intersect(painter.clip_rect());
    let pixels_per_point = painter.ctx().pixels_per_point();
    if !visible.is_finite()
        || !visible.is_positive()
        || !left_end.is_finite()
        || !right_start.is_finite()
        || !pixels_per_point.is_finite()
        || pixels_per_point <= 0.0
    {
        return;
    }
    const FILL: C = C::from_rgb(255, 236, 215);
    const INK: C = C::from_rgb(113, 44, 0);
    const EDGE: C = C::from_rgb(185, 78, 4);
    let galley = painter.layout_no_wrap(label.to_owned(), FontId::monospace(11.0), INK);
    let pad = egui::vec2(5.0, 2.0);
    let size = galley.size() + 2.0 * pad;
    // Keep 6pt from neighboring controls where possible, not 6pt vertically:
    // the existing row also has to fit the complete glyph and its padding.
    let guard = 2.0_f32.max(2.0 / pixels_per_point);
    let extra_horizontal = (6.0 - guard).max(0.0);
    let Some((x, y)) = timeline_readout_box(
        Span {
            start: visible.left(),
            end: visible.right(),
        },
        Span {
            start: visible.top(),
            end: visible.bottom(),
        },
        left_end + extra_horizontal,
        right_start - extra_horizontal,
        size.x,
        size.y,
        guard,
    ) else {
        return;
    };
    let badge = Rect::from_min_max(egui::pos2(x.start, y.start), egui::pos2(x.end, y.end));
    let p = painter.with_clip_rect(visible);
    p.rect(
        badge,
        4.0,
        FILL,
        Stroke::new(1.0_f32, EDGE),
        egui::StrokeKind::Inside,
    );
    p.galley(badge.min + pad, galley, INK);
}

/// Only the existing card metadata; selection, title, thumbnail and input are
/// owned by the caller. Never draw a fragment of a digit or filename glyph.
pub(super) fn paint_bin_metadata(
    painter: &egui::Painter,
    card: Rect,
    thumb: Rect,
    title: &str,
    duration: &str,
) {
    use unicode_segmentation::UnicodeSegmentation;

    if !card.is_finite()
        || !thumb.is_finite()
        || !card.is_positive()
        || !thumb.is_positive()
        || !card.contains_rect(thumb)
    {
        return;
    }
    let scale = painter.ctx().pixels_per_point();
    if !scale.is_finite() || scale <= 0.0 {
        return;
    }
    let snap = |p: f32| (p * scale).round() / scale;
    let ceil = |p: f32| (p * scale).ceil() / scale;
    let floor = |p: f32| (p * scale).floor() / scale;
    let clip = card.intersect(painter.clip_rect());
    if !clip.is_finite() || !clip.is_positive() {
        return;
    }

    // One full lower-right clock, including its legacy dark plate, or none.
    let image_clip = thumb.intersect(clip);
    if image_clip.is_positive() && !duration.is_empty() && duration.len() <= 64 {
        let clock =
            painter.layout_no_wrap(duration.to_owned(), FontId::monospace(9.0), PREVIEW_TEXT);
        let ink = clock.mesh_bounds;
        if clock.rows.len() == 1 && ink.is_finite() && ink.is_positive() {
            let footprint = clock.rect.union(ink);
            let size = egui::vec2(
                footprint.width() + 6.0,
                (footprint.height() + 4.0).max(15.0),
            );
            let max = thumb.right_bottom() - egui::vec2(3.0, 3.0);
            let badge = Rect::from_min_max(max - size, max);
            if thumb.shrink(3.0).contains_rect(badge) && image_clip.contains_rect(badge) {
                let origin = egui::pos2(
                    badge.right() - 3.0 - footprint.right(),
                    badge.center().y - footprint.center().y,
                );
                if badge.contains_rect(ink.translate(egui::vec2(snap(origin.x), snap(origin.y)))) {
                    let p = painter.with_clip_rect(image_clip);
                    p.rect_filled(badge, TRACK_RADIUS, C::from_black_alpha(186));
                    p.galley(origin, clock, PREVIEW_TEXT);
                }
            }
        }
    }

    let name_band = Rect::from_min_max(
        egui::pos2(card.left() + 6.0, thumb.bottom() + 1.0),
        card.right_bottom() - egui::vec2(5.0, 0.0),
    );
    let visible = name_band
        .intersect(clip)
        .intersect(painter.ctx().screen_rect());
    if !visible.is_positive() || title.is_empty() {
        return;
    }
    // Glow rounds each scissor edge to the device pixel, as epaint does to
    // the text origin. A contained legacy glyph must not move by one pixel
    // merely because its logical clip begins at a fraction of that pixel.
    let physical = Rect::from_min_max(
        egui::pos2(snap(visible.left()), snap(visible.top())),
        egui::pos2(snap(visible.right()), snap(visible.bottom())),
    );
    let strict = visible.intersect(physical);
    if !physical.is_positive() {
        return;
    }
    let shape = |value: String| painter.layout_no_wrap(value, FontId::proportional(11.0), TEXT);
    let name_x = |galley: &egui::Galley| -> Option<f32> {
        let ink = galley.mesh_bounds;
        if galley.rows.len() != 1 || !ink.is_finite() || !ink.is_positive() {
            return None;
        }
        let nominal = name_band.left();
        let old_x = snap(nominal);
        let right = galley.rect.right().max(ink.right());
        if old_x + ink.left() >= physical.left() && old_x + right <= physical.right() {
            return Some(nominal);
        }
        // True clipping still uses the stricter, inward repair. Never shift
        // a label sideways to compensate for a scrolled-away left edge.
        if visible.left() > nominal {
            return None;
        }
        let x = ceil(strict.left() - ink.left()).max(old_x);
        (snap(x) + ink.left() >= strict.left() && snap(x) + right <= strict.right()).then_some(x)
    };

    // At most 4095 noninitial cuts, 12 binary probes, plus full and ellipsis.
    const MAX_TITLE_BYTES: usize = 4096;
    let full = (title.len() <= MAX_TITLE_BYTES)
        .then(|| shape(title.to_owned()))
        .and_then(|g| name_x(&g).map(|x| (g, x)));
    let (galley, x) = if let Some(full) = full {
        full
    } else {
        let ellipsis = shape("…".to_owned());
        let Some(x) = name_x(&ellipsis) else {
            return;
        };
        let mut best = (ellipsis, x);
        if title.len() <= MAX_TITLE_BYTES {
            let cuts: Vec<_> = title
                .grapheme_indices(true)
                .skip(1)
                .map(|(byte, _)| byte)
                .collect();
            let (mut lo, mut hi) = (0, cuts.len());
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let end = cuts[mid];
                let mut candidate = String::with_capacity(end + '…'.len_utf8());
                candidate.push_str(&title[..end]);
                candidate.push('…');
                let g = shape(candidate);
                if let Some(x) = name_x(&g) {
                    // Only retain an actually measured complete candidate;
                    // a kerning quirk can't turn this search into clipping.
                    best = (g, x);
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
        }
        best
    };
    let ink = galley.mesh_bounds;
    let old_y = name_band.center().y - galley.size().y * 0.5;
    let at = |y| ink.translate(egui::vec2(snap(x), snap(y)));
    let y = if physical.contains_rect(at(old_y)) {
        old_y
    } else if visible.top() > name_band.top() || visible.bottom() < name_band.bottom() {
        // Fit ink only inside an already partly visible strip. Never move it
        // onto the image or create a sticky row as the viewport scrolls.
        let min = ceil(strict.top() - ink.top());
        let max = floor(strict.bottom() - ink.bottom());
        if min > max {
            return;
        }
        let y = snap(old_y).clamp(min, max);
        if !physical.contains_rect(at(y)) {
            return;
        }
        y
    } else {
        return;
    };
    painter
        .with_clip_rect(visible)
        .galley(egui::pos2(x, y), galley, TEXT);
}

/// Visible role for the existing search field, not a second focus target. The
/// caller supplies the existing locale's text and owns the TextEdit response.
pub(super) fn media_search_label(text: &str) -> RichText {
    RichText::new(text).size(11.0).strong().color(TEXT)
}

pub(super) struct MediaFooterGalleys {
    pub(super) menu: Arc<egui::Galley>,
    pub(super) draft: Option<Arc<egui::Galley>>,
    pub(super) count: Arc<egui::Galley>,
    pub(super) overwrite: Option<Arc<egui::Galley>>,
    pub(super) rows: [super::liquid_glass_layout::MediaFooterRowMeasure; 4],
    pub(super) len: usize,
    pub(super) pad_x: f32,
}

/// Measure the stock footer before allocating it. Bounded shaping preserves
/// the exact original strings, including the menu's title and Button metadata.
pub(super) fn media_footer_galleys(
    ui: &egui::Ui,
    width: f32,
    count: usize,
    has_video: bool,
    has_overwrite: bool,
) -> Option<MediaFooterGalleys> {
    use super::liquid_glass_layout::MediaFooterRowMeasure;
    use egui::{Align, FontSelection, TextStyle, WidgetText};

    let spacing = ui.spacing();
    let legacy_x = spacing.button_padding.x;
    let pad_y = spacing.button_padding.y;
    let regular_min = spacing.interact_size.y;
    if !(78.0..160.0).contains(&width)
        || (has_overwrite && !has_video)
        || !legacy_x.is_finite()
        || legacy_x < 4.0
        || !pad_y.is_finite()
        || pad_y < 0.0
        || !regular_min.is_finite()
        || regular_min <= 0.0
    {
        return None;
    }

    let file_row_align = ui.style().override_text_valign.unwrap_or(Align::Center);
    let job = |text, base_style, explicit_style, valign| {
        let rich = match explicit_style {
            Some(true) => RichText::new(text).text_style(TextStyle::Body),
            Some(false) => RichText::new(text).weak(),
            None => RichText::new(text),
        };
        WidgetText::from(rich).into_layout_job(ui.style(), FontSelection::Style(base_style), valign)
    };
    let shape = |job: egui::text::LayoutJob| {
        let font = &job.sections.first()?.format.font_id;
        if !font.size.is_finite() || !(0.0..=256.0).contains(&font.size) || font.size == 0.0 {
            return None;
        }
        let galley = ui.fonts(|fonts| fonts.layout_job(job));
        let size = galley.size();
        (!galley.elided
            && size.x.is_finite()
            && size.y.is_finite()
            && size.x > 0.0
            && size.y > 0.0
            && galley.mesh_bounds.is_finite()
            && galley.mesh_bounds.is_positive())
        .then_some(galley)
    };
    let menu_job = job(
        "На таймлайн…".to_owned(),
        TextStyle::Button,
        None,
        file_row_align,
    );
    let full_menu = shape(menu_job.clone())?;
    let pad_x = if full_menu.size().x + 8.0 <= width {
        ((width - full_menu.size().x) * 0.5).clamp(4.0, legacy_x)
    } else {
        4.0
    };
    let room = width - 2.0 * pad_x;

    let button = |mut job: egui::text::LayoutJob, natural: Arc<egui::Galley>| {
        if natural.rows.len() == 1 && natural.size().x <= room {
            return Some(natural);
        }
        let label = natural.text();
        let (first, last) = label.split_once(' ')?;
        job.wrap.max_width = room;
        job.wrap.max_rows = 2;
        job.wrap.overflow_character = None;
        let drawn = shape(job)?;
        // Reject unprovable narrow fonts/boxes instead of breaking a word,
        // truncating it, or changing the stock metadata to insert a newline.
        let [head, tail] = drawn.rows.as_slice() else {
            return None;
        };
        if drawn.size().x > room
            || head.text().trim_end() != first
            || tail.text().trim_start() != last
        {
            return None;
        }
        Some(drawn)
    };

    let menu = button(menu_job, full_menu)?;
    let draft = if has_video {
        let draft_job = job(
            "Черновик событий…".to_owned(),
            TextStyle::Button,
            Some(true),
            file_row_align,
        );
        Some(button(draft_job.clone(), shape(draft_job)?)?)
    } else {
        None
    };
    let count = shape(job(
        format!("{count} медиа"),
        TextStyle::Body,
        Some(false),
        file_row_align,
    ))?;
    if count.rows.len() != 1 || count.size().x > width {
        return None;
    }
    let overwrite = if has_overwrite {
        let overwrite_job = job(
            "Трёхточечная замена…".to_owned(),
            TextStyle::Button,
            Some(true),
            ui.text_valign(),
        );
        Some(button(overwrite_job.clone(), shape(overwrite_job)?)?)
    } else {
        None
    };

    let row = |g: &egui::Galley, x: f32, y: f32, min_h: f32| -> Option<MediaFooterRowMeasure> {
        let size = g.size();
        let outline = MediaFooterRowMeasure {
            width: size.x + 2.0 * x,
            height: (size.y + 2.0 * y).max(min_h),
        };
        let spare_y = (outline.height - size.y) * 0.5;
        let ink = g.mesh_bounds;
        // The logical UI advance and device-snapped mesh use different
        // grids. Allow one stock logical rounding unit at the ink edge;
        // the footer budget already guards the physical bottom.
        let edge_rounding = egui::emath::GUI_ROUNDING;
        (outline.width <= width
            && outline.height.is_finite()
            && ink.left() >= -x
            && ink.right() <= size.x + x
            && ink.top() >= -spare_y - edge_rounding
            && ink.bottom() <= size.y + spare_y + edge_rounding)
            .then_some(outline)
    };
    let mut rows = [MediaFooterRowMeasure {
        width: 0.0,
        height: 0.0,
    }; 4];
    let mut len = 0;
    rows[len] = row(&menu, pad_x, pad_y, regular_min)?;
    len += 1;
    if let Some(g) = &draft {
        rows[len] = row(g, pad_x, 0.0, 0.0)?;
        len += 1;
    }
    rows[len] = row(&count, 0.0, 0.0, 0.0)?;
    len += 1;
    if let Some(g) = &overwrite {
        rows[len] = row(g, pad_x, 0.0, 0.0)?;
        len += 1;
    }
    Some(MediaFooterGalleys {
        menu,
        draft,
        count,
        overwrite,
        rows,
        len,
        pad_x,
    })
}

/// One heading treatment for real inspector sections. Content and locale are
/// supplied by the existing inspector; the helper introduces no new roles.
pub(super) fn inspector_heading(text: &str) -> RichText {
    RichText::new(text).size(14.0).strong().color(TEXT)
}

/// Reflow a Title slider's existing role without constructing another widget.
/// The same galley goes through Slider::text, so its original full caption
/// still names the stock rail and numeric editor. Keep the widget's normal ink
/// (including its disabled foreground) via the symbolic text colour.
pub(super) fn title_slider_role(
    ui: &egui::Ui,
    caption: &str,
    wrap_width: f32,
) -> Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = wrap_width.max(0.0);
    job.append(
        caption,
        0.0,
        egui::TextFormat {
            font_id: FontId::proportional(11.0),
            color: C::PLACEHOLDER,
            ..Default::default()
        },
    );
    ui.fonts(|fonts| fonts.layout_job(job))
}

pub(super) fn brand(ui: &mut egui::Ui, compact: bool) {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(egui::vec2(24.0, 26.0), Sense::hover());
        let p = ui.painter_at(r);
        let point = |x, y| r.left_top() + egui::vec2(x, y);
        p.rect_filled(r.shrink2(egui::vec2(0.0, 1.0)), 6, PRIMARY);
        let mark = Stroke::new(2.0_f32, PRIMARY_INK);
        p.line_segment([point(8.0, 19.0), point(8.0, 6.0)], mark);
        p.line_segment([point(8.0, 13.0), point(16.0, 6.0)], mark);
        p.line_segment([point(8.0, 13.0), point(16.0, 19.0)], mark);
        if !compact {
            ui.label(
                RichText::new("Kadrs Studio")
                    .size(15.0)
                    .strong()
                    .color(TEXT),
            );
        }
    });
}

#[derive(Clone, Copy)]
pub(super) enum Icon {
    Media,
    Audio,
    Text,
    ClosedCaption,
    Play,
    Pause,
    Start,
    Video,
    Split,
    Tracks,
    Undo,
    Redo,
    Back,
    Forward,
    Trash,
    Magnet,
    Eye,
    EyeOff,
    Volume,
    VolumeOff,
    Effects,
    Transition,
    Filters,
    Fullscreen,
    End,
}

pub(super) fn glyph(p: &egui::Painter, rect: Rect, icon: Icon, color: C) {
    let size = rect.width().min(rect.height());
    let f = |x: f32, y: f32| rect.center() + egui::vec2((x - 0.5) * size, (y - 0.5) * size);
    let stroke = Stroke::new((size * 0.079).clamp(1.1, 1.65), color);
    let line = |a, b| {
        p.line_segment([a, b], stroke);
    };
    let frame = |a, b| {
        p.rect_stroke(
            Rect::from_min_max(a, b),
            1.0,
            stroke,
            egui::StrokeKind::Inside,
        );
    };
    match icon {
        Icon::Undo | Icon::Redo => {
            let flip = |x| {
                if matches!(icon, Icon::Redo) {
                    1.0 - x
                } else {
                    x
                }
            };
            let g = |x, y| f(flip(x), y);
            line(g(0.10, 0.42), g(0.32, 0.17));
            line(g(0.10, 0.42), g(0.33, 0.64));
            p.add(egui::Shape::line(
                vec![
                    g(0.12, 0.42),
                    g(0.61, 0.42),
                    g(0.80, 0.52),
                    g(0.85, 0.68),
                    g(0.71, 0.83),
                    g(0.48, 0.84),
                ],
                stroke,
            ));
        }
        Icon::Back | Icon::Forward | Icon::End => {
            let flip = |x| {
                if matches!(icon, Icon::Back) {
                    1.0 - x
                } else {
                    x
                }
            };
            let g = |x, y| f(flip(x), y);
            p.add(egui::Shape::convex_polygon(
                vec![g(0.25, 0.23), g(0.67, 0.5), g(0.25, 0.77)],
                color,
                Stroke::NONE,
            ));
            if !matches!(icon, Icon::Forward) {
                line(g(0.78, 0.22), g(0.78, 0.78));
            }
        }
        Icon::Trash => {
            line(f(0.17, 0.28), f(0.83, 0.28));
            line(f(0.38, 0.15), f(0.62, 0.15));
            p.add(egui::Shape::line(
                vec![f(0.25, 0.30), f(0.31, 0.83), f(0.69, 0.83), f(0.75, 0.30)],
                stroke,
            ));
            line(f(0.44, 0.42), f(0.44, 0.69));
            line(f(0.56, 0.42), f(0.56, 0.69));
        }
        Icon::Magnet => {
            p.add(egui::Shape::line(
                vec![
                    f(0.18, 0.22),
                    f(0.18, 0.58),
                    f(0.28, 0.76),
                    f(0.50, 0.83),
                    f(0.72, 0.76),
                    f(0.82, 0.58),
                    f(0.82, 0.22),
                ],
                stroke,
            ));
            line(f(0.07, 0.33), f(0.29, 0.33));
            line(f(0.71, 0.33), f(0.93, 0.33));
        }
        Icon::Eye | Icon::EyeOff => {
            p.add(egui::Shape::closed_line(
                vec![
                    f(0.07, 0.50),
                    f(0.27, 0.29),
                    f(0.50, 0.22),
                    f(0.73, 0.29),
                    f(0.93, 0.50),
                    f(0.73, 0.71),
                    f(0.50, 0.78),
                    f(0.27, 0.71),
                ],
                stroke,
            ));
            p.circle_stroke(f(0.5, 0.5), size * 0.12, stroke);
            if matches!(icon, Icon::EyeOff) {
                line(f(0.15, 0.15), f(0.85, 0.85));
            }
        }
        Icon::Volume | Icon::VolumeOff => {
            p.add(egui::Shape::closed_line(
                vec![
                    f(0.13, 0.40),
                    f(0.30, 0.40),
                    f(0.54, 0.22),
                    f(0.54, 0.78),
                    f(0.30, 0.60),
                    f(0.13, 0.60),
                ],
                stroke,
            ));
            if matches!(icon, Icon::VolumeOff) {
                line(f(0.67, 0.40), f(0.85, 0.60));
                line(f(0.67, 0.60), f(0.85, 0.40));
            } else {
                p.add(egui::Shape::line(
                    vec![f(0.69, 0.32), f(0.77, 0.50), f(0.69, 0.68)],
                    stroke,
                ));
                p.add(egui::Shape::line(
                    vec![f(0.83, 0.23), f(0.94, 0.50), f(0.83, 0.77)],
                    stroke,
                ));
            }
        }
        Icon::Effects => {
            let points: Vec<_> = (0..10)
                .map(|i| {
                    let r = if i % 2 == 0 { 0.44 } else { 0.19 };
                    let a = (i as f32 * std::f32::consts::TAU / 10.0) - std::f32::consts::FRAC_PI_2;
                    f(0.5 + r * a.cos(), 0.53 + r * a.sin())
                })
                .collect();
            p.add(egui::Shape::closed_line(points, stroke));
        }
        Icon::Transition => {
            p.add(egui::Shape::closed_line(
                vec![f(0.14, 0.17), f(0.50, 0.5), f(0.14, 0.83)],
                stroke,
            ));
            p.add(egui::Shape::closed_line(
                vec![f(0.86, 0.17), f(0.50, 0.5), f(0.86, 0.83)],
                stroke,
            ));
        }
        Icon::Filters => {
            for (x, y) in [(0.5, 0.36), (0.37, 0.60), (0.63, 0.60)] {
                p.circle_stroke(f(x, y), size * 0.19, stroke);
            }
        }
        Icon::Fullscreen => {
            for (x, y, dx, dy) in [
                (0.16, 0.16, 1.0, 1.0),
                (0.84, 0.16, -1.0, 1.0),
                (0.16, 0.84, 1.0, -1.0),
                (0.84, 0.84, -1.0, -1.0),
            ] {
                line(f(x, y), f(x + dx * 0.21, y));
                line(f(x, y), f(x, y + dy * 0.21));
            }
        }
        Icon::Media => {
            line(f(0.10, 0.77), f(0.10, 0.25));
            line(f(0.10, 0.25), f(0.38, 0.25));
            line(f(0.38, 0.25), f(0.47, 0.35));
            line(f(0.47, 0.35), f(0.89, 0.35));
            line(f(0.89, 0.35), f(0.86, 0.77));
            line(f(0.86, 0.77), f(0.10, 0.77));
        }
        Icon::Audio => {
            line(f(0.46, 0.18), f(0.46, 0.68));
            line(f(0.46, 0.18), f(0.82, 0.12));
            line(f(0.82, 0.12), f(0.82, 0.58));
            p.circle_filled(f(0.36, 0.72), size * 0.095, color);
            p.circle_filled(f(0.72, 0.63), size * 0.095, color);
        }
        Icon::Text => {
            line(f(0.17, 0.22), f(0.83, 0.22));
            line(f(0.50, 0.22), f(0.50, 0.78));
            line(f(0.35, 0.78), f(0.65, 0.78));
        }
        Icon::ClosedCaption => {
            frame(f(0.08, 0.23), f(0.91, 0.77));
            for x in [0.26, 0.57] {
                line(f(x + 0.15, 0.42), f(x, 0.42));
                line(f(x, 0.42), f(x, 0.59));
                line(f(x, 0.59), f(x + 0.15, 0.59));
            }
        }
        Icon::Pause => {
            line(f(0.37, 0.24), f(0.37, 0.76));
            line(f(0.63, 0.24), f(0.63, 0.76));
        }
        Icon::Play | Icon::Start => {
            let (a, b) = if matches!(icon, Icon::Start) {
                line(f(0.22, 0.23), f(0.22, 0.77));
                (0.78, 0.35)
            } else {
                (0.33, 0.77)
            };
            p.add(egui::Shape::convex_polygon(
                vec![f(a, 0.20), f(b, 0.50), f(a, 0.80)],
                color,
                Stroke::NONE,
            ));
        }
        Icon::Video => {
            frame(f(0.10, 0.21), f(0.90, 0.79));
            for y in [0.36, 0.58] {
                line(f(0.20, y), f(0.30, y));
                line(f(0.70, y), f(0.80, y));
            }
            line(f(0.38, 0.27), f(0.38, 0.73));
            line(f(0.62, 0.27), f(0.62, 0.73));
        }
        Icon::Split => {
            p.circle_stroke(f(0.29, 0.72), size * 0.12, stroke);
            p.circle_stroke(f(0.68, 0.72), size * 0.12, stroke);
            line(f(0.35, 0.63), f(0.76, 0.16));
            line(f(0.61, 0.63), f(0.22, 0.16));
        }
        Icon::Tracks => {
            for y in [0.25, 0.50, 0.75] {
                line(f(0.19, y), f(0.81, y));
                p.circle_filled(f(0.21, y), size * 0.055, color);
            }
        }
    }
}

// One small value bank per viewport, bounded even when a project's widgets
// come and go. The bank does not own Response, pointer state, or commands.
#[derive(Clone, Copy)]
struct MotionNode {
    id: egui::Id,
    seen: u64,
    state: ButtonMotion,
}

#[derive(Clone, Default)]
struct MotionBank {
    pass: u64,
    nodes: [Option<MotionNode>; 16],
}

impl MotionBank {
    fn sample(&mut self, pass: u64, now: f64, id: egui::Id, input: ButtonInput) -> ButtonFrame {
        if self.pass != pass {
            self.pass = pass;
            for slot in &mut self.nodes {
                // Prune genuinely absent controls, not adjacent egui passes.
                if slot.is_some_and(|node| pass.saturating_sub(node.seen) > 1) {
                    *slot = None;
                }
            }
        }
        let existing = self
            .nodes
            .iter()
            .position(|node| node.is_some_and(|node| node.id == id));
        let active = input.enabled
            && !input.reduced_motion
            && (input.hovered || input.held || input.activated);
        if !active && (existing.is_none() || !input.enabled || input.reduced_motion) {
            if let Some(index) = existing {
                self.nodes[index] = None;
            }
            return ButtonMotion::default().update(now, input);
        }
        let index = existing.unwrap_or_else(|| {
            self.nodes
                .iter()
                .position(Option::is_none)
                .unwrap_or_else(|| {
                    self.nodes
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, slot)| slot.map_or(0, |node| node.seen))
                        .map_or(0, |(index, _)| index)
                })
        });
        let mut node = existing
            .and_then(|slot| self.nodes[slot])
            .unwrap_or(MotionNode {
                id,
                seen: pass,
                state: ButtonMotion::default(),
            });
        node.seen = pass;
        let frame = node.state.update(now, input);
        self.nodes[index] = (active || frame.needs_repaint).then_some(node);
        frame
    }
}

fn opacity(rgb: [u8; 3], alpha: f32) -> C {
    C::from_rgba_unmultiplied(rgb[0], rgb[1], rgb[2], (255.0 * alpha).round() as u8)
}

fn face_color(base: C, delta: f32, alpha: f32) -> C {
    let shade = |v: u8| {
        let v = f32::from(v);
        (if delta >= 0.0 {
            v + (255.0 - v) * delta
        } else {
            v * (1.0 + delta)
        })
        .round()
        .clamp(0.0, 255.0) as u8
    };
    opacity([shade(base.r()), shade(base.g()), shade(base.b())], alpha)
}

fn icon_motion(ui: &egui::Ui, response: &egui::Response) -> ButtonFrame {
    let ctx = ui.ctx();
    let pass = ctx.cumulative_pass_nr();
    let now = ctx.input(|i| i.time);
    let id = egui::Id::new(("kadrs.stage-a.icon-motion", ctx.viewport_id()));
    let enabled = response.enabled() && ui.is_rect_visible(response.rect);
    let input = ButtonInput {
        enabled,
        hovered: response.hovered(),
        held: response.is_pointer_button_down_on(),
        activated: response.clicked(),
        // Honour the existing UI animation policy; no new user setting or
        // unsupported claim about OS preference detection.
        reduced_motion: ui.style().animation_time <= 0.0,
    };
    let frame = ctx.data_mut(|data| {
        data.get_temp_mut_or_default::<MotionBank>(id)
            .sample(pass, now, response.id, input)
    });
    if frame.needs_repaint {
        ctx.request_repaint();
    }
    frame
}

pub(super) fn icon_action(
    ui: &mut egui::Ui,
    icon: Icon,
    label: &str,
    compact: bool,
    selected: bool,
) -> egui::Response {
    icon_action_impl(ui, icon, label, compact, selected, false)
}

/// The existing compact transport button with more legible ink. Its single
/// Response, face, colours, focus and response-driven spring are unchanged.
pub(super) fn program_play_pause(ui: &mut egui::Ui, icon: Icon, label: &str) -> egui::Response {
    icon_action_impl(ui, icon, label, true, true, true)
}

fn icon_action_impl(
    ui: &mut egui::Ui,
    icon: Icon,
    label: &str,
    compact: bool,
    selected: bool,
    emphasize_program_glyph: bool,
) -> egui::Response {
    let size = if compact {
        egui::vec2(30.0, 26.0)
    } else {
        egui::vec2(52.0, 48.0)
    };
    let (r, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label)
    });
    let spring = icon_motion(ui, &response);
    // Motion changes paint only, bounded by the parent's clip and a small
    // visual margin. All hit-testing and focus retain the nominal r.
    let p = ui.painter().with_clip_rect(r.expand2(egui::vec2(2.0, 3.0)));
    let enabled = response.enabled();
    let primary = matches!(icon, Icon::Play | Icon::Pause);
    let nominal_face = if primary {
        Rect::from_center_size(r.center(), egui::Vec2::splat(r.width().min(r.height())))
    } else {
        r
    };
    let face = Rect::from_center_size(
        nominal_face.center() - egui::vec2(0.0, spring.elevation_pt),
        nominal_face.size() * spring.scale,
    );
    let radius = if primary { 15 } else { RADIUS };
    let color = if !enabled {
        DISABLED
    } else if primary {
        PRIMARY_INK
    } else if selected || response.hovered() {
        MINT
    } else {
        MUTED
    };
    let material = (spring.shadow_opacity / 0.09)
        .max(spring.inset_opacity / 0.075)
        .max((spring.face_brightness_delta / 0.028).abs())
        .clamp(0.0, 1.0);
    if spring.shadow_opacity > 0.0 {
        p.add(
            egui::epaint::Shadow {
                offset: [0, 1],
                spread: 0,
                blur: 6,
                color: opacity([32, 55, 90], spring.shadow_opacity),
            }
            .as_shape(face, radius),
        );
    }
    if primary || selected || material > 0.0 {
        let (base, strength) = if primary {
            (if enabled { PRIMARY } else { SURFACE }, 1.0)
        } else if selected {
            (MINT_DARK, 1.0)
        } else {
            (SURFACE_HOVER, material)
        };
        p.rect_filled(
            face,
            radius,
            face_color(base, spring.face_brightness_delta, strength),
        );
    }
    if spring.edge_opacity > 0.0 {
        p.rect_stroke(
            face,
            radius,
            Stroke::new(1.0_f32, opacity([255, 255, 255], spring.edge_opacity)),
            egui::StrokeKind::Inside,
        );
    }
    if spring.inset_opacity > 0.0 {
        p.rect_stroke(
            face.shrink(0.6),
            radius,
            Stroke::new(1.0_f32, opacity([16, 36, 79], spring.inset_opacity)),
            egui::StrokeKind::Inside,
        );
    }
    if selected && !compact {
        p.rect_filled(
            Rect::from_min_size(
                r.left_top() + egui::vec2(0.0, 5.0),
                egui::vec2(2.0, r.height() - 10.0),
            ),
            1.0,
            ACCENT,
        );
    }
    let center = if compact {
        face.center()
    } else {
        face.center() - egui::vec2(0.0, 7.0)
    };
    if emphasize_program_glyph && primary && enabled {
        glyph(
            &p.with_clip_rect(r),
            Rect::from_center_size(center, egui::Vec2::splat(21.0 * spring.scale)),
            icon,
            color,
        );
    } else {
        glyph(
            &p,
            Rect::from_center_size(center, egui::Vec2::splat(18.0 * spring.scale)),
            icon,
            color,
        );
    }
    if !compact {
        p.text(
            r.center_bottom() - egui::vec2(0.0, 6.0),
            Align2::CENTER_BOTTOM,
            label,
            FontId::proportional(10.0),
            color,
        );
    }
    if enabled && response.has_focus() {
        p.rect_stroke(
            nominal_face,
            radius,
            Stroke::new(1.0_f32, if primary { FOCUS_ON_PRIMARY } else { FOCUS }),
            egui::StrokeKind::Inside,
        );
    }
    response.on_hover_text(label)
}

const THUMB_W: usize = 192;
const THUMB_H: usize = 108;
const THUMB_LIMIT: usize = 72;
type ThumbKey = (PathBuf, u64);
#[derive(Clone, Default)]
struct ThumbCache(Arc<Mutex<ThumbState>>);

#[derive(Default)]
struct ThumbState {
    entries: HashMap<ThumbKey, Option<egui::TextureHandle>>,
    oldest: VecDeque<ThumbKey>,
    running: bool,
}

impl ThumbState {
    fn insert(&mut self, path: ThumbKey, texture: Option<egui::TextureHandle>) {
        if self.entries.len() >= THUMB_LIMIT {
            if let Some(old) = self.oldest.pop_front() {
                self.entries.remove(&old);
            }
        }
        self.oldest.push_back(path.clone());
        self.entries.insert(path, texture);
    }
}

/// One bounded background job per GUI context, using the existing validated
/// local preview path and its FFmpeg timeouts. Nothing blocks painting; failed
/// media retain the truthful type marker rather than a fake preview image.
pub(super) fn thumbnail(
    ctx: &egui::Context,
    tools: &MediaTools,
    media: &Media,
) -> Option<egui::TextureHandle> {
    thumbnail_at(ctx, tools, media, (media.duration_ms / 8).min(1_200))
}

pub(super) fn thumbnail_at(
    ctx: &egui::Context,
    tools: &MediaTools,
    media: &Media,
    at_ms: u64,
) -> Option<egui::TextureHandle> {
    let end = media.duration_ms;
    if end == 0 {
        return None;
    }
    let sample = (at_ms.saturating_add(62) / 125 * 125).min(end - 1);
    let key = (media.path.clone(), sample);
    let cache = ctx.data_mut(|d| {
        d.get_temp_mut_or_default::<ThumbCache>(egui::Id::new("kadrs.12.media-thumbnails"))
            .clone()
    });
    let mut state = cache.0.lock().ok()?;
    if let Some(existing) = state.entries.get(&key).cloned() {
        state.oldest.retain(|p| p != &key);
        state.oldest.push_back(key.clone());
        return existing;
    }
    if state.running || media.duration_ms == 0 {
        return None;
    }
    state.running = true;
    drop(state);
    let gui = ctx.clone();
    let media = media.clone();
    let tools = tools.clone();
    let failure = cache.clone();
    if std::thread::Builder::new()
        .name("kadrs-thumb".into())
        .spawn(move || {
            let path = media.path.clone();
            let end = media.duration_ms;
            let clip = Clip {
                id: 0,
                in_ms: 0,
                out_ms: end,
                media,
                blur_frames: 0,
                volume: 1.0,
            };
            let texture = tools
                .preview(&clip, sample, THUMB_W as u32, THUMB_H as u32, 24)
                .ok()
                .filter(|data| data.len() == THUMB_W * THUMB_H * 4)
                .map(|rgba| {
                    gui.load_texture(
                        format!("source {} @{}", path.display(), sample),
                        egui::ColorImage::from_rgba_unmultiplied([THUMB_W, THUMB_H], &rgba),
                        egui::TextureOptions::LINEAR,
                    )
                });
            if let Ok(mut state) = cache.0.lock() {
                state.insert(key, texture);
                state.running = false;
            }
            gui.request_repaint();
        })
        .is_err()
    {
        if let Ok(mut state) = failure.0.lock() {
            state.running = false;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stage_a_chrome_keeps_known_solid_text_contrast() {
        fn luminance(c: C) -> f64 {
            let channel = |c: u8| {
                let v = f64::from(c) / 255.0;
                if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * channel(c.r()) + 0.7152 * channel(c.g()) + 0.0722 * channel(c.b())
        }
        for (text, fill) in [
            (PRIMARY_INK, PRIMARY),
            (TEXT, PANEL),
            (MUTED, PANEL),
            (MINT, MINT_DARK),
            (PREVIEW_TEXT, MONITOR),
            (PREVIEW_MUTED, MONITOR),
        ] {
            let l = luminance(text);
            let r = luminance(fill);
            assert!(
                (l.max(r) + 0.05) / (l.min(r) + 0.05) >= 4.5,
                "{text:?} on {fill:?}"
            );
        }
    }

    #[test]
    fn button_motion_bank_is_bounded_and_prunes_widget_ids_not_drawn() {
        let mut bank = MotionBank::default();
        for n in 0..64 {
            bank.sample(
                1,
                0.0,
                egui::Id::new(n),
                ButtonInput {
                    enabled: true,
                    hovered: true,
                    ..Default::default()
                },
            );
        }
        assert_eq!(bank.nodes.iter().flatten().count(), 16);
        let id = egui::Id::new("other-pass");
        let flat = bank.sample(
            3,
            0.25,
            id,
            ButtonInput {
                enabled: true,
                ..Default::default()
            },
        );
        assert!(!flat.needs_repaint && flat.shadow_opacity == 0.0);
        assert!(bank.nodes.iter().all(Option::is_none));
    }

    #[test]
    fn real_stage_a_icon_draw_springs_without_moving_hit_or_delaying_command() {
        use egui::{Event, Key, Modifiers, PointerButton};
        let ctx = egui::Context::default();
        configure(&ctx);
        let draw = |t, events, disable: bool, focus: bool| {
            let mut observed = None;
            let out = ctx.run(
                egui::RawInput {
                    time: Some(t),
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(260.0, 100.0),
                    )),
                    events,
                    ..egui::RawInput::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.add_enabled_ui(!disable, |ui| {
                            let r = icon_action(ui, Icon::Back, "Предыдущий кадр", true, false);
                            if focus {
                                r.request_focus();
                            }
                            observed = Some((r.id, r.rect, r.clicked()));
                        });
                    });
                },
            );
            (observed.unwrap(), out)
        };
        fn shadow(output: &egui::FullOutput) -> Option<(&egui::epaint::RectShape, Rect)> {
            output.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Rect(r) if r.blur_width > 0.0 => Some((r, s.clip_rect)),
                _ => None,
            })
        }
        let (base, idle) = draw(0.0, vec![], false, false);
        assert_eq!(base.1.size(), egui::vec2(30.0, 26.0));
        assert!(shadow(&idle).is_none());
        let at = base.1.center();
        draw(0.01, vec![Event::PointerMoved(at)], false, false);
        let (hover, raised) = draw(0.151, vec![], false, false);
        assert_eq!((hover.0, hover.1), (base.0, base.1));
        let (visible_shadow, clip) = shadow(&raised).expect("actual Stage A raised material");
        assert!(visible_shadow.fill.a() > 0);
        assert!(clip.intersects(base.1) && clip.size().x <= base.1.width() + 4.0);
        let pointer = |pressed| Event::PointerButton {
            pos: at,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let (pressed, _) = draw(0.18, vec![pointer(true)], false, false);
        assert!(!pressed.2);
        let (held, stopped_shadow) = draw(0.261, vec![], false, false);
        assert_eq!(held.1, base.1);
        assert!(shadow(&stopped_shadow).is_none());
        let (released, _) = draw(0.28, vec![pointer(false)], false, false);
        assert!(released.2 && released.1 == base.1);
        let outside = egui::pos2(200.0, 70.0);
        draw(0.6, vec![Event::PointerMoved(outside)], false, true);
        let (settled, _) = draw(0.8, vec![], false, false);
        assert!(!settled.2);
        let enter = Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        let (key, _) = draw(0.81, vec![enter], false, false);
        assert!(key.2 && key.1 == base.1);
        let (disabled, flat) = draw(0.84, vec![Event::PointerMoved(at)], true, false);
        assert!(!disabled.2 && shadow(&flat).is_none());

        // Simulates the existing style policy arriving from a host; no OS
        // preference detection or new application setting is claimed.
        ctx.style_mut(|s| s.animation_time = 0.0);
        draw(0.90, vec![], false, false);
        let (_, static_feedback) = draw(0.91, vec![Event::PointerMoved(at)], false, false);
        assert!(shadow(&static_feedback).is_none());
    }

    #[test]
    fn stage_b_timecode_shapes_and_paints_full_ordinals_and_placeholders() {
        let cases = [
            ("00:00:01:119", "00:00:03:104"),
            ("--:--:--:--", "--:--:--:--"),
            ("12345:12:34:118", "12345:12:48:119"),
        ];
        for scale in [1.0, 1.5] {
            for (current, total) in cases {
                let ctx = egui::Context::default();
                configure(&ctx);
                let mut raw = egui::RawInput::default();
                raw.viewports
                    .get_mut(&egui::ViewportId::ROOT)
                    .unwrap()
                    .native_pixels_per_point = Some(scale);
                let output = ctx.run(raw, |ctx| {
                    assert_eq!(ctx.pixels_per_point(), scale);
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let same = program_timecode_galley(ui, current, total, false);
                        let split = program_timecode_galley(ui, current, total, true);
                        assert_eq!(same.text(), format!("{current}  /  {total}"));
                        assert_eq!(split.text(), format!("{current}\n/ {total}"));
                        assert_eq!(same.rows.len(), 1);
                        assert_eq!(split.rows.len(), 2);
                        assert!(split.size().x < same.size().x && split.size().y > same.size().y);
                        assert!(!same.elided && !split.elided);
                        assert_eq!(same.job.sections[0].format.color, MINT);
                        assert_eq!(same.job.sections[2].format.color, MUTED);
                        let original_sense = ui.add(egui::Label::new(current).truncate()).sense;
                        for (galley, expected_width) in [
                            (same.clone(), same.size().x),
                            (split.clone(), split.size().x),
                        ] {
                            let shown = ui.add(egui::Label::new(galley).extend());
                            assert!(shown.rect.width() >= expected_width);
                            assert_eq!(shown.sense, original_sense);
                        }
                    });
                });
                for expected in [
                    format!("{current}  /  {total}"),
                    format!("{current}\n/ {total}"),
                ] {
                    assert!(output.shapes.iter().any(|entry| matches!(&entry.shape,
                        egui::Shape::Text(text) if text.galley.text() == expected
                        && !text.galley.elided
                        && entry.clip_rect.contains_rect(text.galley.rect.translate(text.pos.to_vec2())))));
                }
            }
        }
    }

    #[test]
    fn stage_b_role_and_heading_keep_supplied_locale_on_real_labels() {
        let ctx = egui::Context::default();
        configure(&ctx);
        let output = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                for (text, heading) in [
                    ("Поиск", false),
                    ("Search", false),
                    ("Инспектор", true),
                    ("Inspector", true),
                ] {
                    let display = if heading {
                        inspector_heading(text)
                    } else {
                        media_search_label(text)
                    };
                    let r = ui.add(egui::Label::new(display).extend().selectable(false));
                    assert!(r.rect.width() > 0.0 && !r.sense.senses_click());
                }
            });
        });
        for expected in ["Поиск", "Search", "Инспектор", "Inspector"] {
            assert!(output.shapes.iter().any(|entry| matches!(&entry.shape,
                egui::Shape::Text(text) if text.galley.text() == expected && !text.galley.elided)));
        }
    }

    #[test]
    fn title_slider_wrap_keeps_real_stock_value_and_focus_after_resize() {
        use egui::{Event, Key, Modifiers, PointerButton};
        const ROLE: &str = "Размер текста";
        for scale in [1.0, 1.5] {
            for start in [0.078_f32, 0.115, 0.25] {
                let ctx = egui::Context::default();
                configure(&ctx);
                let mut value = start;
                let draw = |value: &mut f32, t, width, events| {
                    let mut raw = egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(width, 120.0),
                        )),
                        time: Some(t),
                        events,
                        ..egui::RawInput::default()
                    };
                    raw.viewports
                        .get_mut(&egui::ViewportId::ROOT)
                        .unwrap()
                        .native_pixels_per_point = Some(scale);
                    let mut id = egui::Id::NULL;
                    let output = ctx.run(raw, |ctx| {
                        egui::CentralPanel::default()
                            .frame(egui::Frame::NONE)
                            .show(ctx, |ui| {
                                assert_eq!(ctx.pixels_per_point(), scale);
                                assert_eq!(ui.spacing().slider_width, 100.0);
                                ui.spacing_mut().item_spacing = egui::vec2(4.0, 2.0);
                                let role =
                                    title_slider_role(ui, ROLE, ui.available_width() - 166.0);
                                assert_eq!(role.text(), ROLE);
                                id = ui.add(egui::Slider::new(value, 0.02..=0.25).text(role)).id;
                            });
                    });
                    let widths_and_rows: Vec<_> = output
                        .shapes
                        .iter()
                        .filter_map(|s| match &s.shape {
                            egui::Shape::Text(text) => Some((
                                text.galley.text().to_owned(),
                                text.galley.rows.len(),
                                text.pos.x + text.galley.rect.max.x,
                            )),
                            _ => None,
                        })
                        .collect();
                    assert!(widths_and_rows.iter().all(|(_, _, right)| *right <= width));
                    (id, widths_and_rows)
                };
                let at = egui::pos2(125.0, 12.0);
                let click = |pressed| Event::PointerButton {
                    pos: at,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                };
                let key = |key, modifiers| Event::Key {
                    key,
                    physical_key: Some(key),
                    pressed: true,
                    repeat: false,
                    modifiers,
                };
                let (rail_id, idle) = draw(&mut value, 0.1, 216.0, vec![]);
                assert!(idle.iter().any(|(s, rows, _)| s == ROLE && *rows == 2));
                assert!(idle.iter().any(|(s, _, _)| s == &format!("{start:.3}")));
                assert_eq!(value.to_bits(), start.to_bits());
                draw(
                    &mut value,
                    0.2,
                    216.0,
                    vec![Event::PointerMoved(at), click(true)],
                );
                draw(&mut value, 0.3, 216.0, vec![click(false)]);
                let (editor_id, _) = draw(&mut value, 0.4, 216.0, vec![]);
                assert_ne!(editor_id, rail_id);
                assert_eq!(ctx.memory(|m| m.focused()), Some(editor_id));
                for (time, width, rows) in [(0.5, 211.0, 2), (0.6, 260.0, 1)] {
                    let (still_editing, labels) = draw(&mut value, time, width, vec![]);
                    assert_eq!(still_editing, editor_id);
                    assert_eq!(ctx.memory(|m| m.focused()), Some(editor_id));
                    assert!(labels.iter().any(|(s, n, _)| s == ROLE && *n == rows));
                    assert_eq!(value.to_bits(), start.to_bits());
                }
                draw(
                    &mut value,
                    0.7,
                    211.0,
                    vec![key(Key::A, Modifiers::COMMAND), Event::Text("0.115".into())],
                );
                draw(
                    &mut value,
                    0.8,
                    211.0,
                    vec![key(Key::Enter, Modifiers::NONE)],
                );
                assert_eq!(value.to_bits(), 0.115_f32.to_bits());
            }
        }
    }

    #[test]
    fn program_glyph_is_larger_inside_the_exact_hit_and_rest_stays_flat() {
        fn draw(
            icon: Icon,
            program: bool,
            enabled: bool,
            scale: f32,
        ) -> (egui::Response, egui::FullOutput) {
            let ctx = egui::Context::default();
            configure(&ctx);
            let mut raw = egui::RawInput::default();
            raw.viewports
                .get_mut(&egui::ViewportId::ROOT)
                .unwrap()
                .native_pixels_per_point = Some(scale);
            let mut shown = None;
            let out = ctx.run(raw, |ctx| {
                assert_eq!(ctx.pixels_per_point(), scale);
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.add_enabled_ui(enabled, |ui| {
                        shown = Some(if program {
                            program_play_pause(ui, icon, "Воспроизвести / пауза")
                        } else {
                            icon_action(ui, icon, "Воспроизвести / пауза", true, true)
                        });
                    });
                });
            });
            (shown.unwrap(), out)
        }
        let marks = |out: &egui::FullOutput| {
            out.shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Path(path) if path.fill == PRIMARY_INK => {
                        Some((s.shape.visual_bounding_rect(), s.clip_rect))
                    }
                    egui::Shape::LineSegment { stroke, .. } if stroke.color == PRIMARY_INK => {
                        Some((s.shape.visual_bounding_rect(), s.clip_rect))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let face = |out: &egui::FullOutput| {
            out.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Rect(r) if r.fill == PRIMARY => Some(r.clone()),
                _ => None,
            })
        };
        for scale in [1.0, 1.5] {
            for icon in [Icon::Play, Icon::Pause] {
                let (old, legacy) = draw(icon, false, true, scale);
                let (new, program) = draw(icon, true, true, scale);
                assert_eq!((new.id, new.rect, new.sense), (old.id, old.rect, old.sense));
                assert_eq!(new.rect.size(), egui::vec2(30.0, 26.0));
                assert_eq!(new.sense, Sense::click());
                let program_face = face(&program).unwrap();
                assert_eq!(Some(&program_face), face(&legacy).as_ref());
                assert_eq!(program_face.rect.size(), egui::Vec2::splat(26.0));
                assert_eq!(
                    (program_face.blur_width, program_face.stroke.width),
                    (0.0, 0.0)
                );
                assert!(!program.shapes.iter().any(|s| matches!(&s.shape,
                    egui::Shape::Rect(r) if r.blur_width > 0.0)));
                let old_ink = marks(&legacy);
                let new_ink = marks(&program);
                let expect = if matches!(icon, Icon::Play) { 1 } else { 2 };
                assert_eq!((old_ink.len(), new_ink.len()), (expect, expect));
                for ((was, _), (now, clip)) in old_ink.into_iter().zip(new_ink) {
                    assert!(now.height() > was.height());
                    assert!(new.rect.contains_rect(now));
                    assert_eq!(clip, new.rect);
                }
                let (_, old_disabled) = draw(icon, false, false, scale);
                let (disabled, new_disabled) = draw(icon, true, false, scale);
                assert!(!disabled.enabled());
                assert_eq!(new_disabled.shapes, old_disabled.shapes);
            }
        }
    }

    #[test]
    fn program_play_pause_keeps_real_release_enter_and_outside_cancel() {
        use egui::{Event, Key, Modifiers, PointerButton};
        let ctx = egui::Context::default();
        configure(&ctx);
        let draw = |t, events, focus, icon| {
            let mut observed = None;
            let _ = ctx.run(
                egui::RawInput {
                    time: Some(t),
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(240.0, 80.0),
                    )),
                    events,
                    ..egui::RawInput::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let label = if matches!(icon, Icon::Play) {
                            "Воспроизвести"
                        } else {
                            "Пауза"
                        };
                        let r = program_play_pause(ui, icon, label);
                        if focus {
                            r.request_focus();
                        }
                        observed = Some((r.id, r.rect, r.clicked(), r.is_pointer_button_down_on()));
                    });
                },
            );
            observed.unwrap()
        };
        let (id, rect, _, _) = draw(0.0, vec![], false, Icon::Play);
        let at = rect.center();
        let outside = egui::pos2(185.0, 65.0);
        let pointer = |pos, pressed| Event::PointerButton {
            pos,
            pressed,
            button: PointerButton::Primary,
            modifiers: Modifiers::NONE,
        };
        draw(0.1, vec![Event::PointerMoved(at)], false, Icon::Play);
        let press = draw(0.2, vec![pointer(at, true)], false, Icon::Play);
        assert!(press.3 && !press.2);
        draw(0.3, vec![Event::PointerMoved(outside)], false, Icon::Play);
        assert!(!draw(0.4, vec![pointer(outside, false)], false, Icon::Play).2);
        draw(0.5, vec![Event::PointerMoved(at)], false, Icon::Play);
        assert!(!draw(0.6, vec![pointer(at, true)], false, Icon::Play).2);
        let release = draw(0.7, vec![pointer(at, false)], false, Icon::Play);
        assert!(release.2 && !release.3);
        let paused = draw(0.8, vec![], true, Icon::Pause);
        assert_eq!((paused.0, paused.1, paused.2), (id, rect, false));
        let enter = Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        let key = draw(0.9, vec![enter], false, Icon::Pause);
        assert_eq!((key.0, key.1, key.2), (id, rect, true));
        assert!(!draw(1.0, vec![], false, Icon::Play).2);
    }

    fn draw_test_readout(
        label: &str,
        scale: f32,
        toolbar: Rect,
        clip: Rect,
        left: f32,
        right: f32,
    ) -> egui::FullOutput {
        let ctx = egui::Context::default();
        configure(&ctx);
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(420.0, 90.0),
            )),
            ..Default::default()
        };
        raw.viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .native_pixels_per_point = Some(scale);
        ctx.run(raw, |ctx| {
            assert_eq!(ctx.pixels_per_point(), scale);
            egui::CentralPanel::default().show(ctx, |ui| {
                let next_id = ui.next_auto_id();
                let cursor = ui.cursor();
                paint_timeline_readout(
                    &ui.painter().with_clip_rect(clip),
                    toolbar,
                    left,
                    right,
                    label,
                );
                assert_eq!(ui.next_auto_id(), next_id);
                assert_eq!(ui.cursor(), cursor);
            });
        })
    }

    #[test]
    fn timeline_readout_paints_full_existing_clock_inside_clip_without_layout() {
        let toolbar = Rect::from_min_max(egui::pos2(16.0, 20.0), egui::pos2(390.0, 46.0));
        let clip = Rect::from_min_max(egui::pos2(20.0, 18.0), egui::pos2(365.0, 48.0));
        for scale in [1.0, 1.5] {
            for label in ["00:00:01:119", "1234:02:03:118"] {
                let out = draw_test_readout(label, scale, toolbar, clip, 124.0, 295.0);
                let mut boxes = out.shapes.iter().filter_map(|s| match &s.shape {
                    egui::Shape::Rect(r) if r.fill == C::from_rgb(255, 236, 215) => Some((s, r)),
                    _ => None,
                });
                let (shape, background) = boxes.next().expect("exact passive readout plate");
                assert!(boxes.next().is_none());
                assert_eq!(shape.clip_rect, toolbar.intersect(clip));
                assert_eq!(background.blur_width, 0.0);
                assert_eq!(
                    background.stroke,
                    Stroke::new(1.0_f32, C::from_rgb(185, 78, 4))
                );
                assert!(background.rect.left() >= 130.0 && background.rect.right() <= 289.0);
                let mut clocks = out.shapes.iter().filter_map(|s| match &s.shape {
                    egui::Shape::Text(g) => Some((s, g)),
                    _ => None,
                });
                let (shape, clock) = clocks.next().expect("real readout text shape");
                assert!(clocks.next().is_none());
                assert_eq!(clock.galley.text(), label);
                assert!(!clock.galley.elided);
                assert_eq!(clock.galley.rows.len(), 1);
                assert_eq!(
                    clock.galley.job.sections[0].format.color,
                    C::from_rgb(113, 44, 0)
                );
                assert_eq!(shape.clip_rect, toolbar.intersect(clip));
                assert!(background
                    .rect
                    .contains_rect(clock.galley.rect.translate(clock.pos.to_vec2())));
            }
        }
    }

    #[test]
    fn timeline_readout_omits_invalid_labels_and_any_partial_fit() {
        let toolbar = Rect::from_min_max(egui::pos2(16.0, 20.0), egui::pos2(390.0, 46.0));
        let normal_clip = Rect::from_min_max(egui::pos2(20.0, 18.0), egui::pos2(365.0, 48.0));
        let narrow_clip = Rect::from_min_max(egui::pos2(20.0, 18.0), egui::pos2(156.0, 48.0));
        let short_clip = Rect::from_min_max(egui::pos2(20.0, 19.0), egui::pos2(365.0, 30.0));
        for (label, clip, left, right) in [
            ("--:--:--:--", normal_clip, 110.0, 295.0),
            ("", normal_clip, 110.0, 295.0),
            ("0:00:00:05", normal_clip, 110.0, 295.0),
            ("00:00:00:05\n", normal_clip, 110.0, 295.0),
            ("00:00:01:119", normal_clip, 110.0, 175.0),
            ("00:00:01:119", normal_clip, f32::NAN, 295.0),
            ("00:00:01:119", narrow_clip, 110.0, 295.0),
            ("00:00:01:119", short_clip, 110.0, 295.0),
        ] {
            let frame = draw_test_readout(label, 1.5, toolbar, clip, left, right);
            assert!(
                !frame.shapes.iter().any(|s| match &s.shape {
                    egui::Shape::Text(_) => true,
                    egui::Shape::Rect(r) => r.fill == C::from_rgb(255, 236, 215),
                    _ => false,
                }),
                "paint leaked for {label:?}"
            );
        }
    }

    fn test_bin_metadata(
        title: &str,
        scale: f32,
        width: f32,
        clip_top: f32,
        clip_bottom: f32,
    ) -> egui::FullOutput {
        test_bin_metadata_at(title, scale, 32.0, width, clip_top, clip_bottom)
    }

    fn test_bin_metadata_at(
        title: &str,
        scale: f32,
        left: f32,
        width: f32,
        clip_top: f32,
        clip_bottom: f32,
    ) -> egui::FullOutput {
        let ctx = egui::Context::default();
        configure(&ctx);
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(500.0, 180.0),
            )),
            ..Default::default()
        };
        raw.viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .native_pixels_per_point = Some(scale);
        ctx.run(raw, |ctx| {
            assert_eq!(ctx.pixels_per_point(), scale);
            egui::CentralPanel::default().show(ctx, |ui| {
                let id = ui.next_auto_id();
                let cursor = ui.cursor();
                let card = Rect::from_min_size(egui::pos2(left, 20.0), egui::vec2(width, 88.0));
                let thumb = Rect::from_min_max(card.min, egui::pos2(card.right(), 88.0));
                let clip =
                    Rect::from_min_max(egui::pos2(25.0, clip_top), egui::pos2(492.0, clip_bottom));
                paint_bin_metadata(
                    &ui.painter().with_clip_rect(clip),
                    card,
                    thumb,
                    title,
                    "12:04:59:119",
                );
                assert_eq!(ui.next_auto_id(), id);
                assert_eq!(ui.cursor(), cursor);
            });
        })
    }

    fn metadata_text(
        out: &egui::FullOutput,
        family: egui::FontFamily,
    ) -> Option<(&egui::epaint::ClippedShape, &egui::epaint::TextShape)> {
        out.shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Text(g) if g.galley.job.sections[0].format.font_id.family == family => {
                Some((s, g))
            }
            _ => None,
        })
    }

    #[test]
    fn bin_metadata_preserves_complete_name_and_contained_duration() {
        for scale in [1.0, 1.5] {
            let title = "Ёлка ЗВУК A.wav";
            let frame = test_bin_metadata(title, scale, 198.0, 16.0, 112.0);
            let (name_shape, name) = metadata_text(&frame, egui::FontFamily::Proportional).unwrap();
            assert_eq!(name.galley.text(), title);
            assert_eq!(name.pos.x, 38.0);
            assert_eq!(name.pos.y, 98.5 - name.galley.size().y * 0.5);
            let (clock_shape, clock) = metadata_text(&frame, egui::FontFamily::Monospace).unwrap();
            assert_eq!(clock.galley.text(), "12:04:59:119");
            let plate = frame
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Rect(r) if r.fill == C::from_black_alpha(186) => Some(r),
                    _ => None,
                })
                .expect("actual dark duration plate");
            assert_eq!(plate.rect.right_bottom(), egui::pos2(227.0, 85.0));
            assert!(clock_shape.clip_rect.contains_rect(plate.rect));
            for (s, g) in [(name_shape, name), (clock_shape, clock)] {
                let snap = |v: f32| (v * scale).round() / scale;
                assert!(s.clip_rect.contains_rect(
                    g.galley
                        .mesh_bounds
                        .translate(egui::vec2(snap(g.pos.x), snap(g.pos.y)))
                ));
                assert_eq!(g.galley.rows.len(), 1);
            }
        }
    }

    #[test]
    fn bin_metadata_ellipsizes_at_genuine_graphemes_and_never_partially_shows_digits() {
        use unicode_segmentation::UnicodeSegmentation;
        for scale in [1.0, 1.5] {
            for title in [
                "Фрагмент Ёлка Заглавными буквами.MOV",
                "Cafe\u{301} музыка 🎥 Archive Long.mov",
                "СЦЕНА 👩‍👩‍👧‍👦 СЪЁМКА 🇰🇬 Длинное Имя.wav",
                "Ae\u{301}👩‍💻🇰🇬 ещё кадры.avi",
            ] {
                let mut cuts = 0;
                for width in [44.0, 64.0, 80.0, 98.0, 120.0] {
                    let out = test_bin_metadata(title, scale, width, 16.0, 112.0);
                    let (shape, name) =
                        metadata_text(&out, egui::FontFamily::Proportional).unwrap();
                    let text = name.galley.text();
                    if text != title {
                        let head = text.strip_suffix('…').expect("whole ellipsis");
                        assert!(title.starts_with(head));
                        assert!(title.grapheme_indices(true).any(|(i, _)| i == head.len()));
                        cuts += 1;
                    }
                    let snap = |v: f32| (v * scale).round() / scale;
                    assert!(shape.clip_rect.contains_rect(
                        name.galley
                            .mesh_bounds
                            .translate(egui::vec2(snap(name.pos.x), snap(name.pos.y)))
                    ));
                    let clock = metadata_text(&out, egui::FontFamily::Monospace);
                    if width <= 64.0 {
                        assert!(clock.is_none());
                        assert!(!out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Rect(r) if r.fill == C::from_black_alpha(186))));
                    } else if width >= 98.0 {
                        assert_eq!(clock.unwrap().1.galley.text(), "12:04:59:119");
                    }
                }
                assert!(cuts > 0);
            }
        }
    }

    #[test]
    fn bin_metadata_preserves_original_fractional_anchor_in_rounded_glow_scissor() {
        let mut saw_fractional_seam = false;
        for (scale, left) in [(1.0, 63.125), (1.5, 63.375)] {
            let frame = test_bin_metadata_at("input-001.mp4", scale, left, 98.0, 16.0, 112.0);
            let (shape, name) = metadata_text(&frame, egui::FontFamily::Proportional).unwrap();
            assert_eq!(name.galley.text(), "input-001.mp4");
            assert_eq!(name.pos.x, left + 6.0);
            assert_eq!(name.pos.y, 98.5 - name.galley.size().y * 0.5);
            let snap = |p: f32| (p * scale).round() / scale;
            let device_ink = name
                .galley
                .mesh_bounds
                .translate(egui::vec2(snap(name.pos.x), snap(name.pos.y)));
            let scissor = Rect::from_min_max(
                egui::pos2(snap(shape.clip_rect.left()), snap(shape.clip_rect.top())),
                egui::pos2(
                    snap(shape.clip_rect.right()),
                    snap(shape.clip_rect.bottom()),
                ),
            );
            saw_fractional_seam |= device_ink.left() < shape.clip_rect.left();
            assert!(scissor.contains_rect(device_ink));
        }
        // The exact whole-pixel witness exercises the seam; at other DPI
        // the font's measured left bearing can already cover the fraction.
        assert!(saw_fractional_seam);
    }

    #[test]
    fn bin_metadata_extreme_names_and_partial_scroll_are_bounded_or_omitted() {
        let overlong = "Ж".repeat(3000);
        let frame = test_bin_metadata(&overlong, 1.5, 98.0, 16.0, 112.0);
        assert_eq!(
            metadata_text(&frame, egui::FontFamily::Proportional)
                .unwrap()
                .1
                .galley
                .text(),
            "…"
        );
        let tiny_strip = test_bin_metadata("input-001.mp4", 1.0, 98.0, 16.0, 90.0);
        assert!(metadata_text(&tiny_strip, egui::FontFamily::Proportional).is_none());
        let sliced_clock = test_bin_metadata("input-001.mp4", 1.5, 98.0, 80.0, 112.0);
        assert!(metadata_text(&sliced_clock, egui::FontFamily::Monospace).is_none());
        assert!(!sliced_clock.shapes.iter().any(
            |s| matches!(&s.shape, egui::Shape::Rect(r) if r.fill == C::from_black_alpha(186))
        ));
    }

    #[test]
    fn media_footer_measures_stock_widgets_with_whole_canonical_labels() {
        for scale in [1.0, 1.5] {
            for width in [98.0, 106.666_67, 152.0] {
                for (video, overwrite, total) in
                    [(false, false, 2), (true, false, 3), (true, true, 4)]
                {
                    let ctx = egui::Context::default();
                    configure(&ctx);
                    let mut raw = egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(width, 240.0),
                        )),
                        ..Default::default()
                    };
                    raw.viewports
                        .get_mut(&egui::ViewportId::ROOT)
                        .unwrap()
                        .native_pixels_per_point = Some(scale);
                    let out = ctx.run(raw, |ctx| {
                        assert_eq!(ctx.pixels_per_point(), scale);
                        egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
                            let next = ui.next_auto_id();
                            let cursor = ui.cursor();
                            let plan = media_footer_galleys(ui, width, 27, video, overwrite).unwrap_or_else(|| panic!("refused {scale}× width {width}, video={video}, overwrite={overwrite}"));
                            assert_eq!(ui.next_auto_id(), next);
                            assert_eq!(ui.cursor(), cursor);
                            assert_eq!(plan.len, total);
                            assert!((4.0..=8.0).contains(&plan.pad_x));
                            assert_eq!(plan.menu.text(), "На таймлайн…");
                            assert_eq!(plan.count.text(), "27 медиа");
                            assert_eq!(plan.count.rows.len(), 1);
                            assert!(plan.menu.rows.len() <= 2);
                            assert_eq!(plan.draft.as_ref().map(|g| g.text()), video.then_some("Черновик событий…"));
                            assert_eq!(plan.overwrite.as_ref().map(|g| g.text()), overwrite.then_some("Трёхточечная замена…"));

                            ui.spacing_mut().button_padding.x = plan.pad_x;
                            let check = |r: egui::Response, idx: usize| {
                                let actual = r.rect.size();
                                assert!((actual.x - plan.rows[idx].width).abs() <= 0.1);
                                assert!((actual.y - plan.rows[idx].height).abs() <= 0.1);
                                assert!(r.rect.right() <= width + 0.1);
                            };
                            let mut idx = 0;
                            ui.horizontal_wrapped(|ui| {
                                ui.set_row_height(plan.rows[idx].height);
                                check(ui.menu_button(plan.menu.clone(), |_| ()).response, idx);
                                idx += 1;
                                ui.end_row();
                                if let Some(g) = &plan.draft {
                                    ui.set_row_height(plan.rows[idx].height);
                                    check(ui.small_button(g.clone()), idx);
                                    idx += 1;
                                    ui.end_row();
                                }
                                ui.set_row_height(plan.rows[idx].height);
                                check(ui.label(plan.count.clone()), idx);
                                idx += 1;
                            });
                            if let Some(g) = &plan.overwrite {
                                check(ui.small_button(g.clone()), idx);
                                idx += 1;
                            }
                            assert_eq!(idx, total);
                        });
                    });
                    for expected in ["На таймлайн…", "27 медиа"] {
                        assert!(out.shapes.iter().any(|s| matches!(&s.shape,
                            egui::Shape::Text(g) if g.galley.text() == expected && !g.galley.elided)));
                    }
                }
            }
        }
    }

    #[test]
    fn media_footer_wrap_preserves_the_original_menu_role_or_declines_unusable_geometry() {
        let ctx = egui::Context::default();
        configure(&ctx);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let menu = media_footer_galleys(ui, 78.0, 4, false, false).unwrap();
                assert_eq!(menu.menu.text(), "На таймлайн…");
                assert_eq!(menu.menu.rows.len(), 2);
                assert_eq!(menu.menu.rows[0].text().trim_end(), "На");
                assert_eq!(menu.menu.rows[1].text().trim_start(), "таймлайн…");
                for width in [f32::NAN, f32::INFINITY, 77.0, 160.0] {
                    assert!(media_footer_galleys(ui, width, 4, true, true).is_none());
                }
                assert!(media_footer_galleys(ui, 98.0, 4, false, true).is_none());
                assert!(media_footer_galleys(ui, 98.0, usize::MAX, false, false).is_none());
                ui.style_mut()
                    .text_styles
                    .insert(egui::TextStyle::Button, FontId::proportional(46.0));
                assert!(media_footer_galleys(ui, 98.0, 4, true, true).is_none());
            });
        });
    }

    #[test]
    fn stopped_play_remains_flat_blue_even_without_selection() {
        let ctx = egui::Context::default();
        configure(&ctx);
        let mut hit = Rect::NOTHING;
        let out = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                hit = icon_action(ui, Icon::Play, "Воспроизвести", true, false).rect;
            });
        });
        assert_eq!(hit.size(), egui::vec2(30.0, 26.0));
        assert!(out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Rect(r)
            if r.fill == PRIMARY && r.rect.center() == hit.center()
                && r.rect.size() == egui::Vec2::splat(26.0) && r.blur_width == 0.0 && r.stroke.width == 0.0)));
    }

    #[test]
    fn desktop_layout_keeps_target_proportions_and_usable_compact_center() {
        let full = layout(egui::vec2(1340.0, 900.0));
        assert_eq!(
            (full.media_width, full.inspector_width, full.timeline_height),
            (361.0, 318.0, 367.0)
        );
        let compact = layout(egui::vec2(948.0, 650.0));
        assert!(948.0 - compact.media_width - compact.inspector_width >= 420.0);
        assert!(650.0 - compact.timeline_height >= 330.0);
        let scaled = layout(egui::vec2(670.0, 450.0));
        assert!(670.0 - scaled.media_width - scaled.inspector_width >= 263.0);
        assert!(450.0 - scaled.timeline_height >= 260.0);
    }
}
