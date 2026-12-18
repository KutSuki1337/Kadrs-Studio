//! Egui presentation of one app-owned backdrop. The only foreground hooks
//! are the two sidebar slots and the existing, separately allocated footer.

use crate::liquid_glass_backdrop::{
    BackdropAtlas, BackdropCache, BackdropError, BackdropKey, BackdropLayer, BackdropPaint,
    BackdropRecipe, GlassTier,
};
use eframe::egui::{
    self,
    epaint::{RectShape, Shadow},
    layers::ShapeIdx,
    Color32, CornerRadius, LayerId, Painter, Pos2, Rect, Shape, Stroke, StrokeKind,
};
use std::{
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant},
};

const RESIZE_WAIT: Duration = Duration::from_millis(150);
const MIN_RESIZE_WAKE: Duration = Duration::from_millis(6);
const CHASSIS: Color32 = Color32::from_rgb(241, 245, 251);
const UNIT: Rect = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
const LAYERS: [BackdropLayer; 3] = [
    BackdropLayer::Base,
    BackdropLayer::Frost,
    BackdropLayer::Float,
];
const LABELS: [&str; 3] = ["glass43.base", "glass43.frost", "glass43.float"];

/// Keep the current frame's margins and layout stroke width. The measured
/// sidebar's own rounded finish is drawn through its reserved paint slot.
pub(crate) fn sidebar_frame(mut frame: egui::Frame) -> egui::Frame {
    frame.fill = Color32::TRANSPARENT;
    frame.stroke.color = Color32::TRANSPARENT;
    frame.shadow = Shadow::NONE;
    frame
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Geometry {
    viewport: [u32; 2],
    scale_milli: u32,
    texture_limit: u32,
    rev: u64,
}

impl Geometry {
    fn new(ctx: &egui::Context, screen: Rect, rev: u64) -> Option<Self> {
        let scale = ctx.pixels_per_point();
        if !valid(screen) || !(0.5..=4.0).contains(&scale) {
            return None;
        }
        let px = [screen.width() * scale, screen.height() * scale].map(f32::round);
        if px.iter().any(|&v| !(1.0..=16_384.0).contains(&v)) {
            return None;
        }
        let max_side = ctx.input(|i| i.max_texture_side);
        Some(Self {
            viewport: px.map(|v| v as u32),
            scale_milli: (1000.0 * scale).round() as u32,
            texture_limit: max_side.min(u32::MAX as usize) as u32,
            rev,
        })
    }

    fn key(self) -> Option<BackdropKey> {
        BackdropKey::new(
            BackdropRecipe::Pearl,
            self.rev,
            self.viewport,
            self.scale_milli,
            self.texture_limit,
        )
        .ok()
    }
}

struct Layers {
    key: BackdropKey,
    handles: [egui::TextureHandle; 3],
}

impl Layers {
    fn image(atlas: &BackdropAtlas, layer: BackdropLayer) -> egui::ColorImage {
        egui::ColorImage::from_rgba_unmultiplied(atlas.size(), atlas.rgba(layer))
    }

    fn load(ctx: &egui::Context, key: BackdropKey, atlas: &BackdropAtlas) -> Self {
        Self {
            key,
            handles: std::array::from_fn(|i| {
                ctx.load_texture(
                    LABELS[i],
                    Self::image(atlas, LAYERS[i]),
                    egui::TextureOptions::LINEAR,
                )
            }),
        }
    }

    fn replace(&mut self, key: BackdropKey, atlas: &BackdropAtlas) {
        for (handle, layer) in self.handles.iter_mut().zip(LAYERS) {
            handle.set(Self::image(atlas, layer), egui::TextureOptions::LINEAR);
        }
        self.key = key;
    }

    fn id(&self, layer: BackdropLayer) -> egui::TextureId {
        self.handles[match layer {
            BackdropLayer::Base => 0,
            BackdropLayer::Frost => 1,
            BackdropLayer::Float => 2,
        }]
        .id()
    }
}

struct Build {
    key: BackdropKey,
    receiver: mpsc::Receiver<Result<BackdropCache, BackdropError>>,
    wake: Arc<Mutex<Option<egui::Context>>>,
}

impl Build {
    fn launch(key: BackdropKey, ctx: &egui::Context) -> std::io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(1);
        let wake = Arc::new(Mutex::new(Some(ctx.clone())));
        let notify = Arc::clone(&wake);
        std::thread::Builder::new()
            .name("kadrs-ui-backdrop".into())
            .spawn(move || {
                let mut cache = BackdropCache::default();
                let result = cache.prepare(key).map(|_| cache);
                if sender.send(result).is_ok() {
                    let wake = notify.lock().ok().and_then(|mut slot| slot.take());
                    if let Some(ctx) = wake {
                        ctx.request_repaint_of(egui::ViewportId::ROOT);
                    }
                }
            })?;
        Ok(Self {
            key,
            receiver,
            wake,
        })
    }

    fn wake_into(&self, ctx: Option<&egui::Context>) {
        if let Ok(mut slot) = self.wake.lock() {
            *slot = ctx.cloned();
        }
    }
}

impl Drop for Build {
    fn drop(&mut self) {
        self.wake_into(None);
    }
}

/// Transient per-window state. One serial worker, one result slot, one
/// GPU texture set. A changed key can immediately show only Solid until
/// the latest build is ready, never a stretched/stale blurred texture.
#[derive(Default)]
pub(crate) struct GlassView {
    context: Option<egui::Context>,
    screen: Option<Rect>,
    geometry: Option<Geometry>,
    geometry_key: Option<BackdropKey>,
    want: Option<BackdropKey>,
    settled: Option<Layers>,
    work: Option<Build>,
    wait: Option<Instant>,
    failed: Option<BackdropKey>,
}

/// This index is valid only on its originating painter and egui pass.
pub(crate) struct SidebarSlot {
    painter: Painter,
    index: ShapeIdx,
    pass: u64,
}

impl GlassView {
    /// Call once before this root viewport's existing panels. No new layout,
    /// pointer, keyboard, viewport-decoration or user-setting behavior here.
    pub(crate) fn begin_frame(
        &mut self,
        ctx: &egui::Context,
        geometry_rev: u64,
        reduce_transparency: bool,
    ) {
        if ctx.viewport_id() != egui::ViewportId::ROOT {
            return;
        }
        let replaced_context = self.context.as_ref() != Some(ctx);
        if replaced_context {
            if let Some(work) = &self.work {
                work.wake_into(Some(ctx));
            }
            self.context = Some(ctx.clone());
            self.settled = None;
            self.geometry = None;
            self.geometry_key = None;
            self.want = None;
            self.failed = None;
            self.wait = None;
        }

        let screen = ctx.screen_rect();
        self.screen = valid(screen).then_some(screen);
        let geometry = Geometry::new(ctx, screen, geometry_rev);
        if geometry != self.geometry {
            self.geometry = geometry;
            self.geometry_key = geometry.and_then(Geometry::key);
        }
        let wanted = if reduce_transparency {
            None
        } else {
            self.geometry_key
        };
        let now = Instant::now();
        if wanted != self.want {
            let resize = self.want.is_some() || self.settled.is_some() || self.work.is_some();
            self.want = wanted;
            self.failed = None;
            self.wait = wanted.map(|_| now + if resize { RESIZE_WAIT } else { Duration::ZERO });
            let needs_finish = wanted.is_some() && self.current().is_none();
            if let Some(work) = &self.work {
                work.wake_into(needs_finish.then_some(ctx));
            }
        }

        self.finish_ready(ctx);
        self.start_latest(ctx, now);
        if let Some(screen) = self.screen {
            let painter = ctx
                .layer_painter(LayerId::background())
                .with_clip_rect(screen);
            if let Some(layers) = self.current() {
                painter.image(layers.id(BackdropLayer::Base), screen, UNIT, Color32::WHITE);
            } else {
                painter.rect_filled(screen, 0, CHASSIS);
            }
        }
    }

    fn current(&self) -> Option<&Layers> {
        let key = self.want?;
        self.settled.as_ref().filter(|layers| layers.key == key)
    }

    fn finish_ready(&mut self, ctx: &egui::Context) {
        let Some(work) = &self.work else {
            return;
        };
        let data = match work.receiver.try_recv() {
            Ok(Ok(cache)) => Some(cache),
            Ok(Err(_)) | Err(mpsc::TryRecvError::Disconnected) => None,
            Err(mpsc::TryRecvError::Empty) => return,
        };
        let key = work.key;
        self.work = None;
        if Some(key) != self.want {
            return;
        }
        let Some(atlas) = data.as_ref().and_then(|cache| cache.atlas(key)) else {
            self.failed = Some(key);
            self.wait = None;
            return;
        };
        // Raw texture profile was checked while deriving the current key.
        // Egui applies these deltas before painting the referenced shapes.
        if let Some(layers) = &mut self.settled {
            layers.replace(key, atlas);
        } else {
            self.settled = Some(Layers::load(ctx, key, atlas));
        }
        self.wait = None;
    }

    fn start_latest(&mut self, ctx: &egui::Context, now: Instant) {
        let Some(key) = self.want else {
            self.wait = None;
            return;
        };
        if self.current().is_some() || self.failed == Some(key) {
            self.wait = None;
            return;
        }
        if self.work.is_some() {
            return;
        }
        if let Some(due) = self.wait {
            if now < due {
                // Egui may deliver an early repaint and resets the request
                // for this pass. Re-arm until the monotonic deadline. It
                // subtracts predicted_dt internally, so include that same
                // term to keep the effective timer bounded away from zero.
                let predicted = ctx.input(|i| Duration::try_from_secs_f32(i.predicted_dt));
                let delay = (due - now)
                    .max(MIN_RESIZE_WAKE)
                    .saturating_add(predicted.unwrap_or_default());
                ctx.request_repaint_after_for(delay, egui::ViewportId::ROOT);
                return;
            }
        }
        self.wait = None;
        match Build::launch(key, ctx) {
            Ok(work) => self.work = Some(work),
            Err(_) => self.failed = Some(key),
        }
    }

    /// The caller reserves this slot before painting the panel's original
    /// widgets, which otherwise remain responsible for input and layout.
    pub(crate) fn reserve_sidebar(&self, ui: &egui::Ui) -> SidebarSlot {
        let painter = ui.painter().clone();
        let pass = ui.ctx().cumulative_pass_nr();
        let index = painter.add(Shape::Noop);
        SidebarSlot {
            painter,
            index,
            pass,
        }
    }

    pub(crate) fn paint_sidebar(&self, slot: SidebarSlot, panel: Rect) {
        let ctx = slot.painter.ctx();
        if self.context.as_ref() != Some(ctx)
            || ctx.viewport_id() != egui::ViewportId::ROOT
            || slot.pass != ctx.cumulative_pass_nr()
            || !valid(panel)
        {
            return;
        }
        let Some(screen) = self.screen else {
            return;
        };
        let clip = slot.painter.clip_rect().intersect(panel).intersect(screen);
        if valid(clip) {
            slot.painter
                .with_clip_rect(clip)
                .set(slot.index, self.pane(panel, screen, GlassTier::Frost));
        }
    }

    /// Paint only the existing transport's protective lane and only before
    /// drawing its original controls. The caller budgets space separately
    /// from Program, clock and trailing controls; this is not a layout hook.
    pub(crate) fn paint_footer(&self, ui: &egui::Ui, paint_lane: Rect, capsule: Rect) {
        if self.context.as_ref() != Some(ui.ctx())
            || ui.ctx().viewport_id() != egui::ViewportId::ROOT
            || !valid(paint_lane)
            || !valid(capsule)
        {
            return;
        }
        let Some(screen) = self.screen else {
            return;
        };
        let clip = ui.clip_rect().intersect(paint_lane).intersect(screen);
        // Never paint a partly cut face or reconstruct its corners against
        // a clipped edge. The lane also clips the antialias fringe.
        if valid(clip) && clip.contains_rect(capsule) {
            ui.painter()
                .with_clip_rect(clip)
                .add(self.pane(capsule, screen, GlassTier::Float));
        }
    }

    fn pane(&self, rect: Rect, screen: Rect, tier: GlassTier) -> Shape {
        let layers = self.current();
        let paint = BackdropPaint::for_glass(tier, layers.is_some(), self.want.is_none());
        let radius = CornerRadius::same(match tier {
            GlassTier::Frost => 14,
            GlassTier::Float => (rect.height() * 0.5).clamp(0.0, 24.0) as u8,
        });
        let mut shapes = Vec::with_capacity(4);
        if let Some((layers, layer)) = layers.zip(paint.layer) {
            shapes.push(
                RectShape::filled(rect, radius, Color32::WHITE)
                    .with_texture(layers.id(layer), viewport_uv(rect, screen))
                    .into(),
            );
        }
        shapes.push(RectShape::filled(rect, radius, glow_overlay(paint.tint_rgba)).into());
        // A restrained Float keyline replaces its ambient shadow. This
        // defines the face without painting over adjacent controls.
        let keyline = match tier {
            GlassTier::Frost => [255, 255, 255, 166],
            GlassTier::Float => [164, 187, 220, 146],
        };
        shapes.push(
            RectShape::stroke(
                rect,
                radius,
                Stroke::new(1.0_f32, glow_overlay(keyline)),
                StrokeKind::Inside,
            )
            .into(),
        );
        Shape::Vec(shapes)
    }
}

/// These two light overlays are composed by the pinned egui Glow
/// fragment shader in gamma space (ONE, ONE_MINUS_SRC_ALPHA).
/// Color32's usual constructor multiplies in linear and re-encodes
/// first, which adds too much near-white light to the opaque atlas.
fn glow_overlay([r, g, b, a]: [u8; 4]) -> Color32 {
    let premultiply = |x: u8| ((u16::from(x) * u16::from(a) + 127) / 255) as u8;
    Color32::from_rgba_premultiplied(premultiply(r), premultiply(g), premultiply(b), a)
}

fn valid(rect: Rect) -> bool {
    rect.is_finite() && rect.is_positive()
}

fn viewport_uv(rect: Rect, screen: Rect) -> Rect {
    let point = |p: Pos2| {
        Pos2::new(
            (p.x - screen.min.x) / screen.width(),
            (p.y - screen.min.y) / screen.height(),
        )
    };
    Rect::from_min_max(point(rect.min), point(rect.max))
}
