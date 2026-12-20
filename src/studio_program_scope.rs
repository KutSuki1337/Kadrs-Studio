//! A read-only waveform of the paused, already composed Program RGB8 frame.
use super::*;
use kadrs::{
    program_scope::{self, Waveform, LEVELS},
    program_scope_state::{Key, ProgramScopeState, ScopeView, Ticket},
};

const TITLE: &str = "Осциллограмма яркости Program";
const LEVEL_TICKS: [u8; 5] = [0, 64, 128, 192, 255];

#[derive(Default)]
pub(super) struct ScopeUi {
    state: ProgramScopeState,
    active: Option<(Key, ScopeWork)>,
    atlas: Option<PlotAtlas>,
}

struct PlotAtlas {
    size: [usize; 2],
    texture: egui::TextureHandle,
}

#[derive(Clone)]
pub(super) struct ScopeWork {
    ticket: Ticket,
    useful: Arc<AtomicBool>,
}

pub(super) struct ScopeReceipt {
    ticket: Ticket,
    result: std::result::Result<Waveform, String>,
}

impl ScopeWork {
    /// Only the existing stopped Program job calls this, on its own RGBA data.
    /// It borrows that frame and has no decoder, source or renderer of its own.
    pub(super) fn calculate(
        &self,
        size: (u32, u32),
        data: &Result<Vec<u8>>,
    ) -> Option<ScopeReceipt> {
        if !self.useful.load(Ordering::Acquire) {
            return None;
        }
        let result = match data {
            Ok(rgba) => {
                program_scope::from_rgba(size.0, size.1, rgba).map_err(|error| format!("{error:#}"))
            }
            Err(error) => Err(format!("Кадр Program не прочитан: {error:#}")),
        };
        self.useful.load(Ordering::Acquire).then_some(ScopeReceipt {
            ticket: self.ticket,
            result,
        })
    }

    pub(super) fn failure(&self, reason: impl Into<String>) -> ScopeReceipt {
        ScopeReceipt {
            ticket: self.ticket,
            result: Err(reason.into()),
        }
    }
}

impl ScopeUi {
    fn cancel_active(&mut self) {
        if let Some((_, work)) = self.active.take() {
            work.useful.store(false, Ordering::Release);
        }
    }

    fn set_open(&mut self, open: bool) {
        self.state.set_open(open);
        if !open {
            self.cancel_active();
            self.atlas = None;
        }
    }

    fn sync(&mut self, key: Option<Key>) {
        if self
            .active
            .as_ref()
            .is_some_and(|(active, _)| Some(*active) != key)
        {
            self.cancel_active();
        }
        self.state.sync(key);
        if !matches!(self.state.view(), ScopeView::Ready(..)) {
            self.atlas = None;
        }
    }

    fn request(&mut self, key: Key) -> Option<ScopeWork> {
        let ticket = self.state.request()?;
        let work = ScopeWork {
            ticket,
            useful: Arc::new(AtomicBool::new(true)),
        };
        self.active = Some((key, work.clone()));
        Some(work)
    }

    fn complete(&mut self, receipt: ScopeReceipt, program_error: Option<String>) {
        let result = match program_error {
            // A good waveform alone cannot replace a failed Program presentation.
            Some(error) => Err(error),
            None => receipt.result,
        };
        if !self.state.complete(receipt.ticket, result) {
            return;
        }
        if self
            .active
            .as_ref()
            .is_some_and(|(_, work)| work.ticket == receipt.ticket)
        {
            self.cancel_active();
        }
        // A new accepted result invalidates the old atlas. Build only when
        // the viewport provides actual physical-pixel dimensions.
        self.atlas = None;
    }

    fn texture_for(
        &mut self,
        ctx: &egui::Context,
        pixels: [usize; 2],
    ) -> Option<&egui::TextureHandle> {
        let ScopeView::Ready(_, wave) = self.state.view() else {
            return None;
        };
        let size = atlas_size(wave, pixels)?;
        if !self.atlas.as_ref().is_some_and(|atlas| atlas.size == size) {
            self.atlas = Some(PlotAtlas {
                size,
                texture: ctx.load_texture(
                    "kadrs56.program-waveform",
                    density_image(wave, size),
                    egui::TextureOptions::NEAREST,
                ),
            });
        }
        self.atlas.as_ref().map(|atlas| &atlas.texture)
    }
}

impl Drop for ScopeUi {
    fn drop(&mut self) {
        self.cancel_active();
    }
}

impl Studio {
    fn program_scope_suppressed(&self) -> bool {
        self.pending.is_some()
            || self.closing
            || self.exiting
            || self.progress.is_some()
            || self.branch_busy()
            || self.recovery_blocks_editor()
            || self.matte47.is_open()
            || self.export13.is_open()
            || self.impact14.is_open()
            || self.rhythm15.is_open()
            || self.temporal16.is_open()
            || self.transition17.is_open()
            || self.merge18.is_open()
            || self.proxy19.is_open()
            || self.linked20.is_open()
            || self.autocut21.is_open()
            || self.scene22.is_open()
            || self.catalog24.is_open()
            || self.precision25.is_open()
            || self.auto_caption28.is_open()
            || self.killfeed_is_open()
    }

    fn program_scope_key(&self) -> Option<Key> {
        if !self.program_scope.state.is_open()
            || self.program_scope_suppressed()
            || self.stream.is_some()
            || self.autoplay
            || self.len() == 0
        {
            return None;
        }
        let (revision, frame) = self.paused_goal()?;
        Some(Key {
            revision,
            frame,
            full: self.preview_quality == PreviewQuality::Full,
        })
    }

    pub(super) fn program_scope_sync(&mut self) {
        let key = self.program_scope_key();
        self.program_scope.sync(key);
    }

    pub(super) fn program_scope_requested(&mut self) -> Option<ScopeWork> {
        self.program_scope_sync();
        let key = self.program_scope_key()?;
        self.program_scope.request(key)
    }

    pub(super) fn program_scope_accepts(&self, receipt: &ScopeReceipt) -> bool {
        self.program_scope
            .active
            .as_ref()
            .is_some_and(|(_, work)| work.ticket == receipt.ticket)
    }

    pub(super) fn program_scope_complete(
        &mut self,
        _ctx: &egui::Context,
        receipt: ScopeReceipt,
        program_error: Option<String>,
    ) {
        self.program_scope_sync();
        // The Still handler provides the exact validated Program upload. Also
        // require its ready revision/ordinal to still be the current one.
        let error = program_error.or_else(|| {
            self.program_texture()
                .is_none()
                .then(|| "Кадр Program не показан.".into())
        });
        self.program_scope.complete(receipt, error);
    }

    fn program_scope_set_open(&mut self, open: bool) {
        self.program_scope.set_open(open);
        self.program_scope_sync();
    }

    pub(super) fn program_scope_close(&mut self) {
        self.program_scope_set_open(false);
    }

    pub(super) fn program_scope_menu(&mut self, ui: &mut egui::Ui) {
        let mut open = self.program_scope.state.is_open();
        if ui
            .checkbox(&mut open, TITLE)
            .on_hover_text(
                "Диагностика кодов RGB8 уже собранного кадра Program на паузе. Проект не меняется.",
            )
            .changed()
        {
            ui.close_menu();
            self.program_scope_set_open(open);
            ui.ctx().request_repaint();
        }
    }

    pub(super) fn program_scope_window(&mut self, ctx: &egui::Context) {
        self.program_scope_sync();
        if !self.program_scope.state.is_open() || self.program_scope_suppressed() {
            return;
        }
        let screen = ctx.screen_rect();
        let width = (screen.width() * 0.29).clamp(244.0, 376.0);
        let graph_height = (screen.height() * 0.22).clamp(117.0, 190.0);
        let mut open = true;
        egui::Window::new(TITLE)
            .id(egui::Id::new("kadrs56.program-waveform"))
            .default_pos(egui::pos2(
                (screen.right() - width - 18.0).max(screen.left() + 8.0),
                screen.top() + 56.0,
            ))
            .default_width(width)
            .max_width(width + 6.0)
            .resizable(false)
            .collapsible(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_width(width);
                let view = self.program_scope.state.view();
                let caption = match &view {
                    ScopeView::Ready(key, _) => frame_label(*key),
                    ScopeView::Pending(key) => format!("Ожидаем кадр #{} · {}", key.frame, quality(*key)),
                    ScopeView::Unavailable(key, _) => format!("Нет данных для кадра #{} · {}", key.frame, quality(*key)),
                    ScopeView::NoFrame | ScopeView::Closed => "Нет показанного кадра Program".into(),
                };
                ui.add(
                    egui::Label::new(
                        Rich::new(caption).monospace().strong().color(if matches!(&view, ScopeView::Ready(..)) {
                            design::MINT
                        } else {
                            design::MUTED
                        }),
                    )
                    .truncate(),
                );
                ui.small("RGB8 · веса 709 · код 0–255").on_hover_text(
                    "Округлённый код (2126R + 7152G + 722B + 5000) / 10000, до масштабирования окна. Не Y′, не IRE и не измерение светимости; цветовое пространство не определяется.",
                );
                let message = match &view {
                    ScopeView::Ready(_, _) => None,
                    ScopeView::Pending(_) => Some("Ждём текущий кадр на паузе"),
                    ScopeView::Unavailable(..) => Some("Осциллограмма недоступна"),
                    _ if self.stream.is_some() || self.autoplay => Some("Поставьте Program на паузу"),
                    _ if self.len() == 0 => Some("В Program пока нет кадров"),
                    _ if self.draft_error.is_some() => Some("Предпросмотр Program недоступен"),
                    _ => Some("Предпросмотр Program готовится"),
                };
                let (outer, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), graph_height), Sense::hover());
                let raw_plot = Rect::from_min_max(
                    outer.min + egui::vec2(30.0, 5.0),
                    outer.max - egui::vec2(4.0, 18.0),
                );
                if let Some((plot, pixels)) = snap_plot(raw_plot, ctx.pixels_per_point()) {
                    let texture = self.program_scope.texture_for(ctx, pixels);
                    paint_plot(ui, outer, plot, pixels[1].min(LEVELS), texture, message);
                }
                match self.program_scope.state.view() {
                    ScopeView::Ready(_, wave) => {
                        ui.small(format!("{} пикс. · {} столбцов · чем больше пикселей, тем ярче", wave.pixels(), wave.columns()));
                    }
                    ScopeView::Unavailable(_, error) => {
                        ui.add(egui::Label::new(Rich::new(error).small().color(C::LIGHT_RED)).truncate())
                            .on_hover_text(error);
                    }
                    _ => { ui.small("Осциллограмма доступна только на паузе."); }
                }
                ui.small("Черновой и полный просмотр могут различаться.");
            });
        if !open {
            self.program_scope_close();
            ctx.request_repaint();
        }
    }
}

fn quality(key: Key) -> &'static str {
    if key.full {
        "Полный (Full)"
    } else {
        "Черновой (Draft)"
    }
}

fn frame_label(key: Key) -> String {
    format!("Кадр Program #{} · {}", key.frame, quality(key))
}

/// The drawable rectangle is inset by less than one physical pixel per
/// edge. Aligning inside device pixels guarantees enough raster samples for
/// an atlas no larger than the resulting integer extent, even at fractional DPI.
fn snap_plot(rect: Rect, scale: f32) -> Option<(Rect, [usize; 2])> {
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let left = (rect.left() * scale).ceil();
    let right = (rect.right() * scale).floor();
    let top = (rect.top() * scale).ceil();
    let bottom = (rect.bottom() * scale).floor();
    if !(right > left && bottom > top) {
        return None;
    }
    let pixels = [(right - left) as usize, (bottom - top) as usize];
    Some((
        Rect::from_min_max(
            egui::pos2(left / scale, top / scale),
            egui::pos2(right / scale, bottom / scale),
        ),
        pixels,
    ))
}

fn atlas_size(wave: &Waveform, pixels: [usize; 2]) -> Option<[usize; 2]> {
    (pixels[0] > 0 && pixels[1] > 0).then(|| [wave.columns().min(pixels[0]), LEVELS.min(pixels[1])])
}

fn level_row(level: u8, height: usize) -> usize {
    (LEVELS - 1 - usize::from(level)) * height / LEVELS
}

fn density_image(wave: &Waveform, [width, height]: [usize; 2]) -> egui::ColorImage {
    let columns = wave.columns();
    let mut density = vec![0_u32; width * height];
    for (level, counts) in wave.counts().chunks_exact(columns).enumerate() {
        let row = level_row(level as u8, height);
        for (column, &count) in counts.iter().enumerate() {
            let x = column * width / columns;
            let cell = &mut density[row * width + x];
            *cell = (*cell).max(count);
        }
    }
    let mut image = egui::ColorImage::new([width, height], C::TRANSPARENT);
    let peak = f64::from(wave.peak().max(1));
    for (pixel, count) in image.pixels.iter_mut().zip(density) {
        if count != 0 {
            // Max-pool display footprints, keeping each occupied exact bin
            // represented without inventing additive density at narrow DPI.
            let alpha = (54.0 + (f64::from(count) / peak).sqrt() * 201.0).round() as u8;
            let mint = design::MINT;
            *pixel = C::from_rgba_unmultiplied(mint.r(), mint.g(), mint.b(), alpha);
        }
    }
    image
}

fn paint_plot(
    ui: &mut egui::Ui,
    outer: Rect,
    plot: Rect,
    rows: usize,
    texture: Option<&egui::TextureHandle>,
    message: Option<&str>,
) {
    let painter = ui.painter_at(outer);
    painter.rect_filled(plot, 0.0, design::MONITOR);
    // An inside border could erase the only occupied row at code 0 or 255.
    painter.rect_stroke(
        plot,
        0.0,
        Stroke::new(1.0_f32, design::LINE),
        egui::StrokeKind::Outside,
    );
    let mono = FontId::monospace(10.0);
    for level in LEVEL_TICKS {
        // Match the physical footprint of the exact code byte (including endpoints).
        let normalized = (level_row(level, rows) as f32 + 0.5) / rows as f32;
        let y = plot.top() + normalized * plot.height();
        painter.hline(plot.x_range(), y, Stroke::new(1.0_f32, design::LINE));
        painter.text(
            egui::pos2(plot.left() - 5.0, y),
            Align2::RIGHT_CENTER,
            level.to_string(),
            mono.clone(),
            design::MUTED,
        );
    }
    for i in 1..4 {
        let x = plot.left() + i as f32 * plot.width() / 4.0;
        painter.vline(x, plot.y_range(), Stroke::new(1.0_f32, design::LINE));
    }
    if let Some(texture) = texture {
        painter.image(
            texture.id(),
            plot,
            Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            C::WHITE,
        );
    } else if let Some(message) = message {
        painter.text(
            plot.center(),
            Align2::CENTER_CENTER,
            message,
            FontId::proportional(12.0),
            design::MUTED,
        );
    }
    let y = plot.bottom() + 9.0;
    painter.text(
        egui::pos2(plot.left(), y),
        Align2::LEFT_CENTER,
        "0%",
        mono.clone(),
        design::MUTED,
    );
    painter.text(
        egui::pos2(plot.center().x, y),
        Align2::CENTER_CENTER,
        "положение X",
        mono.clone(),
        design::MUTED,
    );
    painter.text(
        egui::pos2(plot.right(), y),
        Align2::RIGHT_CENTER,
        "100%",
        mono,
        design::MUTED,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texture_preserves_columns_and_maps_high_codes_to_the_top() -> Result<()> {
        let wave = program_scope::from_rgba(2, 1, &[255, 255, 255, 255, 0, 0, 0, 255])?;
        let image = density_image(&wave, [2, 256]);
        assert_eq!(image.size, [2, 256]);
        assert_ne!(image.pixels[0], C::TRANSPARENT);
        assert_eq!(image.pixels[1], C::TRANSPARENT);
        assert_eq!(image.pixels[254 * 2], C::TRANSPARENT);
        assert_ne!(image.pixels[255 * 2 + 1], C::TRANSPARENT);
        Ok(())
    }

    #[test]
    fn fractional_viewport_preserves_sparse_bins_and_both_code_endpoints() -> Result<()> {
        let mut rgba = [0_u8; 64 * 4];
        for pixel in rgba.chunks_exact_mut(4) {
            pixel[3] = 255;
        }
        rgba[20 * 4..21 * 4].copy_from_slice(&[123, 123, 123, 255]);
        rgba[63 * 4..64 * 4].copy_from_slice(&[255, 255, 255, 255]);
        let wave = program_scope::from_rgba(64, 1, &rgba)?;
        let rect = Rect::from_min_max(egui::pos2(3.29, 1.45), egui::pos2(6.75, 16.74));
        let (snapped, pixels) = snap_plot(rect, 1.25).unwrap();
        assert_eq!(pixels, [3, 18]);
        assert!(rect.contains_rect(snapped));
        assert_eq!(atlas_size(&wave, pixels), Some([3, 18]));
        let image = density_image(&wave, pixels);

        // The single code-123 sample at column 20 is skipped by ordinary
        // nearest downsampling on both axes, but max-pooling preserves it.
        let spike_y = level_row(123, 18);
        assert_eq!(spike_y, 9);
        assert_ne!(image.pixels[spike_y * 3], C::TRANSPARENT);
        assert_eq!(image.pixels[spike_y * 3 + 1], C::TRANSPARENT);
        assert_ne!(image.pixels[2], C::TRANSPARENT); // code 255 at final column
        assert_ne!(image.pixels[17 * 3], C::TRANSPARENT); // code 0 at first
        assert_eq!(level_row(255, 18), 0);
        assert_eq!(level_row(0, 18), 17);
        Ok(())
    }

    #[test]
    fn display_footprints_take_max_not_sum_and_atlas_caches_by_effective_extent() -> Result<()> {
        let ctx = egui::Context::default();
        let pixels: Vec<_> = [123, 123, 123, 124, 230, 230, 230, 230, 230]
            .into_iter()
            .flat_map(|level| [level, level, level, 255])
            .collect();
        let wave = program_scope::from_rgba(1, 9, &pixels)?;
        let image = density_image(&wave, [1, 2]);
        assert_eq!(image.pixels[0].a(), 255); // five codes at the peak
        assert_eq!(
            image.pixels[1].a(),
            (54.0 + (3.0_f64 / 5.0).sqrt() * 201.0).round() as u8
        );

        let mut pane = ScopeUi::default();
        let key = Key {
            revision: 1,
            frame: 0,
            full: false,
        };
        pane.set_open(true);
        pane.sync(Some(key));
        let ticket = pane.request(key).unwrap();
        pane.complete(
            ScopeReceipt {
                ticket: ticket.ticket,
                result: Ok(wave),
            },
            None,
        );
        assert!(pane.atlas.is_none());
        let first = pane.texture_for(&ctx, [10, 2]).unwrap().id();
        let unchanged = pane.texture_for(&ctx, [100, 2]).unwrap().id();
        assert_eq!(first, unchanged);
        assert_eq!(pane.atlas.as_ref().unwrap().size, [1, 2]);
        let resized = pane.texture_for(&ctx, [100, 3]).unwrap().id();
        assert_ne!(first, resized);
        assert_eq!(pane.atlas.as_ref().unwrap().size, [1, 3]);
        assert!(pane.request(key).is_none());
        Ok(())
    }

    #[test]
    fn ordinary_program_handler_keeps_the_shown_frame_on_activation_failure_and_stale_refresh(
    ) -> Result<()> {
        let ctx = egui::Context::default();
        let mut app = Studio::new(&ctx, Startup::default());
        let dir = Arc::new(tempfile::tempdir()?);
        let media = Media {
            path: dir.path().join("scope-test.mp4"),
            duration_ms: 1000,
            has_audio: false,
        };
        app.cut.base.fps = 24;
        app.cut.append_video(media.clone())?;
        app.saved = app.cut.clone();
        app.draft = Some(Draft {
            _dir: dir,
            media,
            w: 1,
            h: 1,
            clock: ProgramClock::new(24, 24)?,
            native: false,
            rev: app.rev,
            proxy_clips: 0,
            proxy_sources: Vec::new(),
            stabilize_source: None,
            angle_bake_sources: Default::default(),
        });
        let key = (app.rev, 0);
        let rgba = Ok(vec![100, 100, 100, 255]);
        app.tx.send(Job::Still {
            key,
            size: (1, 1),
            data: rgba,
            scope: None,
            refresh_only: false,
        })?;
        app.events(&ctx);
        assert!(app.program_texture().is_some());

        app.program_scope_set_open(true);
        let work = app.program_scope_requested().unwrap();
        assert!(app.program_texture().is_some()); // not blanked at activation
        assert!(app.program_scope_requested().is_none()); // no additional still request
        app.tx.send(Job::Still {
            key,
            size: (1, 1),
            data: Err(anyhow::anyhow!("test decode failure")),
            scope: Some(work.failure("test decode failure")),
            refresh_only: true,
        })?;
        app.events(&ctx);
        assert!(matches!(
            app.program_scope.state.view(),
            ScopeView::Unavailable(..)
        ));
        assert!(app.program_texture().is_some());
        assert!(app.still_failed.is_none());

        app.program_scope_close();
        app.program_scope_set_open(true);
        let work = app.program_scope_requested().unwrap();
        let rgba = Ok(vec![200, 200, 200, 255]);
        let late = work.calculate((1, 1), &rgba);
        app.seek(125);
        app.seek(0);
        app.tx.send(Job::Still {
            key,
            size: (1, 1),
            data: rgba,
            scope: late,
            refresh_only: true,
        })?;
        app.events(&ctx);
        assert!(matches!(
            app.program_scope.state.view(),
            ScopeView::Pending(_)
        ));
        assert!(app.program_scope.atlas.is_none());
        assert!(app.program_texture().is_some());
        assert!(app.program_scope_requested().is_some());
        assert!(!app.dirty());
        assert!(app.history.is_empty());
        Ok(())
    }

    #[test]
    fn scope_only_refresh_ticket_is_once_per_open_and_rejects_old_receipts() -> Result<()> {
        let ctx = egui::Context::default();
        let key = Key {
            revision: 4,
            frame: 3,
            full: false,
        };
        let mut pane = ScopeUi::default();
        pane.sync(None);
        assert!(pane.request(key).is_none());
        pane.set_open(true);
        pane.sync(Some(key));
        let first = pane.request(key).unwrap();
        assert!(pane.request(key).is_none());
        let data = Ok(vec![180, 180, 180, 255]);
        let late = first.calculate((1, 1), &data).unwrap();

        pane.set_open(false);
        assert!(first.calculate((1, 1), &data).is_none());
        pane.set_open(true);
        pane.sync(Some(key));
        let new_open = pane.request(key).unwrap();
        pane.complete(late, None);
        assert!(matches!(pane.state.view(), ScopeView::Pending(_)));
        assert!(pane.atlas.is_none());
        pane.complete(new_open.calculate((1, 1), &data).unwrap(), None);
        assert!(matches!(pane.state.view(), ScopeView::Ready(_, _)));
        assert!(pane.texture_for(&ctx, [64, 94]).is_some());
        assert!(pane.request(key).is_none());

        // A leave-and-return must not attach a pre-pause/seek receipt even if
        // the observable key is identical again.
        pane.sync(None);
        assert!(pane.atlas.is_none());
        pane.sync(Some(key));
        assert!(pane.request(key).is_some());
        Ok(())
    }
}
