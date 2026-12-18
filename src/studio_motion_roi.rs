//! One decoded grayscale source anchor and an exact integer ROI in its raster.
use super::*;
use egui::Pos2;
use kadrs::motion_dna_roi::SubjectRoiAnchor;

#[derive(Clone)]
pub(super) struct Scope {
    pub project: Option<PathBuf>,
    pub media: Media,
    pub start_ms: u64,
    pub duration_ms: u64,
}

impl PartialEq for Scope {
    fn eq(&self, other: &Self) -> bool {
        self.project.as_deref().map(Path::as_os_str)
            == other.project.as_deref().map(Path::as_os_str)
            && self.media.path.as_os_str() == other.media.path.as_os_str()
            && self.media.duration_ms == other.media.duration_ms
            && self.media.has_audio == other.media.has_audio
            && self.start_ms == other.start_ms
            && self.duration_ms == other.duration_ms
    }
}

#[derive(Clone)]
pub(super) struct Ticket {
    pub scope: Scope,
    generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PixelBox {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone)]
pub(super) struct Receipt {
    pub ticket: Ticket,
    pub anchor: Arc<SubjectRoiAnchor>,
    pub rect: PixelBox,
}

impl Receipt {
    pub(super) fn revalidate(&self) -> Result<()> {
        let scope = &self.ticket.scope;
        self.anchor
            .verify_subject_roi_source(&scope.media, scope.start_ms, scope.duration_ms)
    }
}

struct Frame {
    anchor: Arc<SubjectRoiAnchor>,
    texture: egui::TextureHandle,
}

#[derive(Default)]
pub(super) struct Subject {
    scope: Option<Scope>,
    generation: u64,
    frame: Option<Frame>,
    rect: Option<PixelBox>,
    drag: Option<[Pos2; 2]>,
}

impl Subject {
    pub(super) fn sync(&mut self, scope: Option<Scope>) {
        if self.scope != scope {
            self.scope = scope;
            self.retire_anchor();
        }
    }

    pub(super) fn retire_anchor(&mut self) {
        self.advance();
        self.frame = None;
        self.rect = None;
        self.drag = None;
    }

    fn advance(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    pub(super) fn ticket(&self) -> Option<Ticket> {
        Some(Ticket {
            scope: self.scope.clone()?,
            generation: self.generation,
        })
    }

    pub(super) fn current(&self, ticket: &Ticket) -> bool {
        self.generation == ticket.generation
            && self.scope.as_ref() == Some(&ticket.scope)
            && self.drag.is_none()
    }

    pub(super) fn install(
        &mut self,
        ctx: &egui::Context,
        ticket: &Ticket,
        anchor: SubjectRoiAnchor,
    ) -> Result<()> {
        anyhow::ensure!(self.current(ticket), "Параметры образца уже изменились");
        let scope = &ticket.scope;
        anchor.verify_subject_roi_source(&scope.media, scope.start_ms, scope.duration_ms)?;
        anyhow::ensure!(
            (1..=320).contains(&anchor.width)
                && (1..=180).contains(&anchor.height)
                && anchor.pixels.len() == anchor.width as usize * anchor.height as usize,
            "Декодер вернул неверный размер кадра образца"
        );
        let image = egui::ColorImage::from_gray(
            [anchor.width as usize, anchor.height as usize],
            &anchor.pixels,
        );
        self.frame = Some(Frame {
            anchor: Arc::new(anchor),
            texture: ctx.load_texture("motion-dna-roi-anchor", image, egui::TextureOptions::LINEAR),
        });
        self.rect = None;
        Ok(())
    }

    pub(super) fn has_frame(&self) -> bool {
        self.frame.is_some()
    }

    pub(super) fn receipt(&self) -> Option<Receipt> {
        if self.drag.is_some() {
            return None;
        }
        Some(Receipt {
            ticket: self.ticket()?,
            anchor: self.frame.as_ref()?.anchor.clone(),
            rect: self.rect?,
        })
    }

    pub(super) fn matches(&self, receipt: &Receipt) -> bool {
        self.current(&receipt.ticket)
            && self.rect == Some(receipt.rect)
            && self
                .frame
                .as_ref()
                .is_some_and(|frame| Arc::ptr_eq(&frame.anchor, &receipt.anchor))
    }

    pub(super) fn draw(
        &mut self,
        ui: &mut egui::Ui,
        validate: impl Fn(PixelBox, u32, u32) -> Result<()>,
    ) -> Option<String> {
        let Some(frame) = &self.frame else {
            ui.weak("Сначала загрузите реальный первый кадр выбранного участка.");
            return None;
        };
        let (width, height) = (frame.anchor.width, frame.anchor.height);
        let tex = frame.texture.id();
        ui.monospace(format!(
            "Образец: {width}×{height} · PTS {} · {}/{} с/тик",
            frame.anchor.pts, frame.anchor.time_base_num, frame.anchor.time_base_den,
        ));
        let outer_width = ui.available_width().clamp(32.0, 384.0);
        let (outer, _) = ui.allocate_exact_size(
            egui::vec2(outer_width, outer_width * 9.0 / 16.0),
            egui::Sense::hover(),
        );
        let image = fit_raster(outer, width, height);
        let response = ui.interact(
            image,
            ui.id().with("motion-dna/subject-anchor"),
            egui::Sense::click_and_drag(),
        );
        let painter = ui.painter_at(outer);
        painter.rect_filled(outer, 2_u8, design::BACKGROUND);
        painter.image(
            tex,
            image,
            Rect::from_min_max(Pos2::ZERO, egui::pos2(1.0, 1.0)),
            C::WHITE,
        );

        if response.drag_started() {
            if let Some(origin) = ui
                .input(|input| input.pointer.press_origin())
                .filter(|p| image.contains(*p))
            {
                self.drag = Some([origin, origin]);
                // Even if dragged back to the same box, this is a new explicit
                // selection; any previous draft or in-flight fit stays retired.
                self.advance();
            }
        }
        let mut message = None;
        if response.dragged() || response.drag_stopped() {
            if let (Some(drag), Some(p)) = (
                &mut self.drag,
                ui.input(|input| input.pointer.latest_pos())
                    .or(response.interact_pointer_pos()),
            ) {
                drag[1] = p;
            }
        }
        let provisional = self
            .drag
            .and_then(|[a, b]| pick(image, width, height, a, b));
        let valid = provisional.map(|rect| validate(rect, width, height));
        if let Some((rect, color)) = provisional
            .map(|rect| {
                (
                    rect,
                    if valid.as_ref().is_some_and(|result| result.is_ok()) {
                        design::MINT
                    } else {
                        C::LIGHT_RED
                    },
                )
            })
            .or(self.rect.map(|rect| (rect, design::MINT)))
        {
            let p = |x, y| {
                egui::pos2(
                    image.left() + image.width() * (x as f32 / width as f32),
                    image.top() + image.height() * (y as f32 / height as f32),
                )
            };
            let outline = Rect::from_min_max(
                p(rect.x, rect.y),
                p(rect.x + rect.width, rect.y + rect.height),
            );
            painter.rect_filled(outline, 0.0, color.gamma_multiply(0.18));
            painter.rect_stroke(
                outline,
                0.0,
                Stroke::new(1.5_f32, color),
                egui::StrokeKind::Inside,
            );
        }
        if response.drag_stopped() && self.drag.take().is_some() {
            match (provisional, valid) {
                (Some(rect), Some(Ok(()))) => self.rect = Some(rect),
                (_, Some(Err(error))) => message = Some(format!("Область не выбрана: {error:#}")),
                _ => message = Some("Протяните рамку с ненулевой шириной и высотой.".into()),
            }
        } else if !ui.input(|input| input.pointer.primary_down()) {
            self.drag = None;
        }
        ui.horizontal_wrapped(|ui| {
            if let Some(rect) = self.rect {
                ui.monospace(format!(
                    "X [{}, {}) · Y [{}, {}) · {}×{} px",
                    rect.x,
                    rect.x + rect.width,
                    rect.y,
                    rect.y + rect.height,
                    rect.width,
                    rect.height,
                ));
            } else {
                ui.weak("Протяните рамку вокруг фактурной области на кадре.");
            }
            if ui
                .add_enabled(self.rect.is_some(), egui::Button::new("Сбросить область"))
                .clicked()
            {
                self.rect = None;
                self.drag = None;
                self.advance();
            }
        });
        message
    }
}

fn fit_raster(outer: Rect, width: u32, height: u32) -> Rect {
    let scale = (outer.width() / width as f32).min(outer.height() / height as f32);
    Rect::from_center_size(
        outer.center(),
        egui::vec2(width as f32 * scale, height as f32 * scale),
    )
}

fn pick(image: Rect, width: u32, height: u32, a: Pos2, b: Pos2) -> Option<PixelBox> {
    if !image.is_positive() || a == b || !a.is_finite() || !b.is_finite() {
        return None;
    }
    let axis = |a: f32, b: f32, start: f32, size: f32, limit: u32| {
        let coord = |x| {
            ((f64::from(x) - f64::from(start)) / f64::from(size)).clamp(0.0, 1.0) * f64::from(limit)
        };
        let from = coord(a.min(b));
        let to = coord(a.max(b));
        (to > from).then(|| (from.floor() as u32, to.ceil() as u32))
    };
    let (x, right) = axis(a.x, b.x, image.left(), image.width(), width)?;
    let (y, bottom) = axis(a.y, b.y, image.top(), image.height(), height)?;
    Some(PixelBox {
        x,
        y,
        width: right - x,
        height: bottom - y,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_uses_fitted_raster_and_clamps_outside_only_at_raster_edges() {
        let outer = Rect::from_min_size(egui::pos2(100.0, 20.0), egui::vec2(384.0, 216.0));
        let image = fit_raster(outer, 160, 160);
        assert_eq!(
            image,
            Rect::from_min_max(egui::pos2(184.0, 20.0), egui::pos2(400.0, 236.0))
        );
        assert_eq!(
            pick(
                image,
                160,
                160,
                egui::pos2(292.0, 128.0),
                egui::pos2(238.0, 74.0)
            ),
            Some(PixelBox {
                x: 40,
                y: 40,
                width: 40,
                height: 40
            }),
        );
        assert_eq!(
            pick(
                image,
                160,
                160,
                egui::pos2(210.0, 47.0),
                egui::pos2(500.0, 300.0)
            ),
            Some(PixelBox {
                x: 19,
                y: 20,
                width: 141,
                height: 140
            }),
        );
        assert!(pick(
            image,
            160,
            160,
            egui::pos2(200.0, 25.0),
            egui::pos2(200.0, 100.0)
        )
        .is_none());
        let scaled = Rect::from_min_max(egui::pos2(230.0, 25.0), egui::pos2(500.0, 295.0));
        assert_eq!(
            pick(
                scaled,
                160,
                160,
                egui::pos2(297.5, 92.5),
                egui::pos2(365.0, 160.0)
            ),
            Some(PixelBox {
                x: 40,
                y: 40,
                width: 40,
                height: 40
            }),
        );
    }

    #[test]
    fn exact_scope_does_not_revive_a_retired_ticket() {
        let original = Scope {
            project: Some("/fixture.kadrs".into()),
            media: Media {
                path: "/reference.mp4".into(),
                duration_ms: 4000,
                has_audio: false,
            },
            start_ms: 5,
            duration_ms: 2000,
        };
        let mut subject = Subject::default();
        subject.sync(Some(original.clone()));
        let ticket = subject.ticket().unwrap();
        subject.sync(Some(original.clone()));
        assert!(subject.current(&ticket));
        let mut different = original.clone();
        different.media.path = "/./reference.mp4".into();
        subject.sync(Some(different));
        assert!(!subject.current(&ticket));
        subject.sync(Some(original));
        assert!(!subject.current(&ticket));
        let ticket = subject.ticket().unwrap();
        subject.retire_anchor();
        assert!(!subject.current(&ticket));
    }
}
