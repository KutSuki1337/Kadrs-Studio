//! Shared desktop chrome and source thumbnails. UI rendering is not a copy of
//! the design reference: every card image comes from its actual local media.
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

pub(super) const BACKGROUND: C = C::from_rgb(16, 17, 19);
pub(super) const PANEL: C = C::from_rgb(23, 24, 27);
pub(super) const MONITOR: C = C::from_rgb(11, 12, 14);
pub(super) const SURFACE: C = C::from_rgb(28, 29, 33);
pub(super) const SURFACE_HOVER: C = C::from_rgb(42, 46, 50);
pub(super) const LINE: C = C::from_rgb(53, 57, 61);
pub(super) const MINT: C = C::from_rgb(54, 214, 176);
pub(super) const MINT_DARK: C = C::from_rgb(31, 57, 52);
pub(super) const TEXT: C = C::from_rgb(237, 239, 242);
pub(super) const MUTED: C = C::from_rgb(168, 175, 182);
pub(super) const VIDEO: C = C::from_rgb(119, 160, 211);
pub(super) const AUDIO: C = C::from_rgb(81, 212, 180);
pub(super) const TITLE: C = C::from_rgb(230, 180, 110);
pub(super) const ALT_TRACK: C = C::from_rgb(162, 150, 214);
pub(super) const SPACE: f32 = 4.0;
pub(super) const GUTTER: f32 = 8.0;
pub(super) const RADIUS: u8 = 4;
pub(super) const TRACK_RADIUS: u8 = 3;

pub(super) fn configure(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.visuals = egui::Visuals::dark();
    style.visuals.panel_fill = PANEL;
    style.visuals.window_fill = PANEL;
    style.visuals.faint_bg_color = SURFACE;
    style.visuals.extreme_bg_color = MONITOR;
    style.visuals.override_text_color = Some(TEXT);
    style.visuals.selection.bg_fill = MINT_DARK;
    style.visuals.selection.stroke = Stroke::new(1.0_f32, MINT);
    style.visuals.window_stroke = Stroke::new(1.0_f32, LINE);
    style.visuals.window_corner_radius = egui::CornerRadius::same(6);
    style.visuals.menu_corner_radius = egui::CornerRadius::same(RADIUS);
    style.visuals.hyperlink_color = MINT;
    style.visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, LINE);
    style.visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, MUTED);
    for widget in [
        &mut style.visuals.widgets.noninteractive,
        &mut style.visuals.widgets.inactive,
        &mut style.visuals.widgets.hovered,
        &mut style.visuals.widgets.active,
        &mut style.visuals.widgets.open,
    ] {
        widget.corner_radius = egui::CornerRadius::same(RADIUS);
        widget.expansion = 0.0;
    }
    style.visuals.widgets.inactive.bg_fill = SURFACE;
    style.visuals.widgets.inactive.weak_bg_fill = SURFACE;
    style.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, LINE);
    style.visuals.widgets.inactive.fg_stroke = Stroke::new(1.2_f32, MUTED);
    style.visuals.widgets.hovered.bg_fill = SURFACE_HOVER;
    style.visuals.widgets.hovered.weak_bg_fill = SURFACE_HOVER;
    style.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, MUTED);
    style.visuals.widgets.hovered.fg_stroke = Stroke::new(1.3_f32, TEXT);
    style.visuals.widgets.active.bg_fill = MINT_DARK;
    style.visuals.widgets.active.weak_bg_fill = MINT_DARK;
    style.visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, MINT);
    style.visuals.widgets.active.fg_stroke = Stroke::new(1.3_f32, MINT);
    style.visuals.widgets.open.bg_fill = SURFACE_HOVER;
    style.visuals.widgets.open.weak_bg_fill = SURFACE_HOVER;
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
        .inner_margin(egui::Margin::same(8))
}

pub(super) fn monitor_frame() -> egui::Frame {
    panel_frame().inner_margin(egui::Margin::symmetric(4, 4))
}

pub(super) fn bar_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(BACKGROUND)
        .stroke(Stroke::new(1.0_f32, LINE))
        .inner_margin(egui::Margin::symmetric(8, 4))
}

pub(super) fn brand(ui: &mut egui::Ui, compact: bool) {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(egui::vec2(24.0, 26.0), Sense::hover());
        let p = ui.painter_at(r);
        let point = |x, y| r.left_top() + egui::vec2(x, y);
        let mark = Stroke::new(2.6_f32, MINT);
        p.line_segment([point(6.0, 21.0), point(10.0, 5.0)], mark);
        p.line_segment([point(10.0, 13.0), point(22.0, 5.0)], mark);
        p.line_segment([point(10.0, 13.0), point(20.0, 21.0)], mark);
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

pub(super) fn icon_action(
    ui: &mut egui::Ui,
    icon: Icon,
    label: &str,
    compact: bool,
    selected: bool,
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
    let p = ui.painter_at(r);
    let color = if !ui.is_enabled() {
        LINE
    } else if selected || response.hovered() {
        MINT
    } else {
        MUTED
    };
    if selected || response.hovered() || response.has_focus() {
        p.rect_filled(r, RADIUS, if selected { MINT_DARK } else { SURFACE_HOVER });
        if response.has_focus() {
            p.rect_stroke(
                r,
                RADIUS,
                Stroke::new(1.0_f32, MINT),
                egui::StrokeKind::Inside,
            );
        }
    }
    if selected && !compact {
        p.rect_filled(
            Rect::from_min_size(
                r.left_top() + egui::vec2(0.0, 5.0),
                egui::vec2(2.0, r.height() - 10.0),
            ),
            1.0,
            MINT,
        );
    }
    let center = if compact {
        r.center()
    } else {
        r.center() - egui::vec2(0.0, 7.0)
    };
    glyph(
        &p,
        Rect::from_center_size(center, egui::Vec2::splat(18.0)),
        icon,
        color,
    );
    if !compact {
        p.text(
            r.center_bottom() - egui::vec2(0.0, 6.0),
            Align2::CENTER_BOTTOM,
            label,
            FontId::proportional(10.0),
            color,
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
