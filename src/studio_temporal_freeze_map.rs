//! Read-only view of the existing production Freeze alpha plane.
use super::*;
use kadrs::temporal_freeze_map::{
    prepare_temporal_freeze_coverage, validate_temporal_freeze_coverage_scope, FreezeCoverageFrame,
    VerifiedFreezeCoverage,
};

const CHECK_EVERY: Duration = Duration::from_millis(650);
const POLL: Duration = Duration::from_millis(100);

#[derive(Default)]
pub(super) struct FreezeMapUi {
    expanded: bool,
    input: String,
    generation: u64,
    job: Option<Job>,
    ready: Option<Ready>,
    notice: Option<(String, bool)>,
}

struct Job {
    stamp: Stamp,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<VerifiedFreezeCoverage>>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

struct Ready {
    stamp: Stamp,
    checked: VerifiedFreezeCoverage,
    texture: egui::TextureHandle,
    last_checked: Instant,
}

#[derive(Clone)]
struct Stamp {
    generation: u64,
    project: Option<PathBuf>,
    rev: u64,
    selection: Option<Selection>,
    clip: u64,
    source: PathBuf,
    authored: TemporalStroke,
    frame: u64,
}

impl FreezeMapUi {
    pub(super) fn engaged(&self) -> bool {
        self.expanded || self.busy()
    }

    pub(super) fn busy(&self) -> bool {
        // Cancellation retires authority now, not the worker slot.
        self.job.is_some()
    }

    pub(super) fn hide(&mut self) {
        self.retire();
        self.expanded = false;
        self.input.clear();
    }

    fn showing_or_pending(&self) -> bool {
        self.ready.is_some()
            || self
                .job
                .as_ref()
                .is_some_and(|job| !job.cancel.load(Ordering::Acquire))
    }

    fn retire(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Release);
        }
        self.ready = None;
        self.notice = None;
    }

    fn changed(&mut self) {
        if self.showing_or_pending() {
            self.retire();
            self.notice = Some(("Условия изменились. Запросите карту заново.".into(), false));
        } else {
            self.retire();
        }
    }

    pub(super) fn authoring_gesture(&mut self) {
        if self.showing_or_pending() {
            self.changed();
        }
    }

    pub(super) fn cancel(&mut self) {
        self.retire();
        self.notice = Some(("Просмотр отменён. Монтаж не изменён.".into(), false));
    }
}

fn program_number(value: &str) -> Option<u64> {
    (!value.is_empty() && value.len() <= 20 && value.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| value.parse().ok())
        .flatten()
}

fn same_stroke(a: &TemporalStroke, b: &TemporalStroke) -> bool {
    a.id == b.id
        && a.start_ms == b.start_ms
        && a.end_ms == b.end_ms
        && a.mode == b.mode
        && a.radius.to_bits() == b.radius.to_bits()
        && a.feather.to_bits() == b.feather.to_bits()
        && a.strength.to_bits() == b.strength.to_bits()
        && a.points.len() == b.points.len()
        && a.points
            .iter()
            .zip(&b.points)
            .all(|(p, q)| p.x.to_bits() == q.x.to_bits() && p.y.to_bits() == q.y.to_bits())
}

fn clean_freeze<'a>(
    state: &TemporalUi,
    installed: &'a [TemporalStroke],
) -> Option<&'a TemporalStroke> {
    if !state.open
        || state.section != Section::Brush
        || state.dragging
        || state.points.active
        || state.points.edited
        || state.points.stale_file
        || state.points.unsettled()
    {
        return None;
    }
    let [saved] = installed else { return None };
    let draft = state.draft.as_ref()?;
    let original = draft.original.as_ref()?;
    (matches!(saved.mode, TemporalMode::Freeze { .. })
        && !saved.points.is_empty()
        && same_stroke(saved, original)
        && same_stroke(saved, &draft.stroke))
    .then_some(saved)
}

impl Stamp {
    fn current(&self, app: &Studio) -> bool {
        let state = &app.temporal16;
        state.freeze_map.expanded
            && state.open
            && self.generation == state.freeze_map.generation
            && self.project == app.file
            && self.rev == app.rev
            && self.selection == app.choice
            && state.clip_id == Some(self.clip)
            && program_number(&state.freeze_map.input) == Some(self.frame)
            && app.freeze_map_available()
            && app.freeze_map_clip().is_some_and(|(clip, stroke)| {
                clip.media.path == self.source && same_stroke(stroke, &self.authored)
            })
    }
}

impl Studio {
    // The full media/raster/profile validator stays in the backend. No file
    // probing is done on repaint or just to open the disclosure.
    pub(super) fn freeze_map_available(&self) -> bool {
        self.temporal16.open
            && self.temporal16.section == Section::Brush
            && self.pending.is_none()
            && self.media_proof_switch.is_none()
            && !self.closing
            && !self.exiting
            && !self.importing
            && self.stream.is_none()
            && !self.autoplay
            && self.progress.is_none()
            && !self.recovery_blocks_editor()
            && !self.branch_busy()
            && !self.autocut_write_busy()
            && self.temporal16.follow.job.is_none()
            && self.temporal16.impact.job.is_none()
            && self.temporal16.reverse.job.is_none()
    }

    fn freeze_map_clip(&self) -> Option<(&Clip, &TemporalStroke)> {
        let [clip] = self.cut.base.clips.as_slice() else {
            return None;
        };
        if self.cut.native_v1.is_some()
            || self.temporal16.clip_id != Some(clip.id)
            || !self.cut.temporal_enabled(clip.id)
        {
            return None;
        }
        let stroke = clean_freeze(&self.temporal16, self.cut.temporal_strokes_for(clip.id))?;
        (self.cut.temporal_follow(clip.id, stroke.id).is_none()
            && self.cut.temporal_impact(clip.id, stroke.id).is_none())
        .then_some((clip, stroke))
    }

    pub(super) fn start_freeze_map(&mut self, ctx: &egui::Context) {
        if self.temporal16.freeze_map.busy()
            || !self.temporal16.freeze_map.expanded
            || !self.freeze_map_available()
        {
            return;
        }
        let Some(frame) = program_number(&self.temporal16.freeze_map.input) else {
            return;
        };
        let request = (|| {
            let (clip, stroke) = self
                .freeze_map_clip()
                .context("Нужен один применённый и неизменённый мазок Freeze на обычном V1.")?;
            validate_temporal_freeze_coverage_scope(&self.cut, clip.id, stroke.id, frame)?;
            Ok::<_, anyhow::Error>((
                clip.id,
                clip.media.path.clone(),
                stroke.clone(),
                self.tools()?,
            ))
        })();
        let state = &mut self.temporal16.freeze_map;
        state.retire();
        let (clip, source, authored, tools) = match request {
            Ok(value) => value,
            Err(error) => {
                state.notice = Some((format!("Карта маски недоступна: {error:#}"), true));
                return;
            }
        };
        let stamp = Stamp {
            generation: state.generation,
            project: self.file.clone(),
            rev: self.rev,
            selection: self.choice,
            clip,
            source,
            authored,
            frame,
        };
        let stroke = stamp.authored.id;
        let timeline = self.cut.clone(); // Read-only, no detached draft or setter.
        let gate = self.render_gate.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = cancel.clone();
        let wake = ctx.clone();
        let (tx, rx) = mpsc::channel();
        match thread::Builder::new()
            .name("kadrs-freeze-mask-map".into())
            .spawn(move || {
                let result = (|| {
                    let _guard = follow_render_gate(&gate, &token)?;
                    prepare_temporal_freeze_coverage(&tools, &timeline, clip, stroke, frame, &token)
                })();
                let _ = tx.send(result);
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.temporal16.freeze_map.job = Some(Job { stamp, cancel, rx });
                ctx.request_repaint_after(POLL);
            }
            Err(error) => {
                self.temporal16.freeze_map.notice = Some((
                    format!("Не удалось запустить просмотр маски: {error}"),
                    true,
                ));
            }
        }
    }

    pub(super) fn guard_freeze_map_ui(&mut self) {
        let state = &self.temporal16.freeze_map;
        let stale = state
            .ready
            .as_ref()
            .is_some_and(|ready| !ready.stamp.current(self))
            || state
                .job
                .as_ref()
                .is_some_and(|job| !job.cancel.load(Ordering::Acquire) && !job.stamp.current(self));
        if stale {
            self.temporal16.freeze_map.changed();
        }
    }

    pub(super) fn tick_freeze_map(&mut self, ctx: &egui::Context) {
        let state = &self.temporal16.freeze_map;
        if state.job.is_none() && state.ready.is_none() {
            return;
        }
        if ctx.input(|input| input.viewport().close_requested()) {
            self.temporal16.freeze_map.hide();
        } else {
            self.guard_freeze_map_ui();
        }
        let outcome = self
            .temporal16
            .freeze_map
            .job
            .as_ref()
            .map(|job| job.rx.try_recv());
        match outcome {
            Some(Err(mpsc::TryRecvError::Empty)) => ctx.request_repaint_after(POLL),
            Some(reply) => {
                let job = self
                    .temporal16
                    .freeze_map
                    .job
                    .take()
                    .expect("polled Freeze map");
                if !job.cancel.load(Ordering::Acquire) && job.stamp.current(self) {
                    let result = reply
                        .unwrap_or_else(|_| {
                            Err(anyhow::anyhow!("Просмотр маски завершился без результата."))
                        })
                        .and_then(|checked| {
                            checked.revalidate_source()?;
                            let frame = checked.frame();
                            anyhow::ensure!(
                                frame.clip_id == job.stamp.clip
                                    && frame.stroke_id == job.stamp.authored.id
                                    && frame.program_frame == job.stamp.frame
                                    && [frame.width, frame.height, frame.fps]
                                        == [
                                            self.cut.base.width,
                                            self.cut.base.height,
                                            self.cut.base.fps
                                        ],
                                "Результат не совпал с выбранным кадром, мазком и холстом."
                            );
                            let texture = upload(ctx, frame)?;
                            checked.revalidate_source()?;
                            Ok(Ready {
                                stamp: job.stamp.clone(),
                                checked,
                                texture,
                                last_checked: Instant::now(),
                            })
                        });
                    match result {
                        Ok(ready) => self.temporal16.freeze_map.ready = Some(ready),
                        Err(error) => {
                            self.temporal16.freeze_map.notice =
                                Some((format!("Карта маски недоступна: {error:#}"), true))
                        }
                    }
                }
                ctx.request_repaint();
            }
            None => {}
        }
        if let Some(ready) = self.temporal16.freeze_map.ready.as_mut() {
            if ready.last_checked.elapsed() >= CHECK_EVERY {
                ready.last_checked = Instant::now();
                if let Err(error) = ready.checked.revalidate_source() {
                    let view = &mut self.temporal16.freeze_map;
                    view.retire();
                    view.notice = Some((
                        format!("Исходник изменился. Запросите карту заново: {error:#}"),
                        true,
                    ));
                    return;
                }
            }
            ctx.request_repaint_after(CHECK_EVERY.saturating_sub(ready.last_checked.elapsed()));
        }
    }
}

fn upload(ctx: &egui::Context, frame: &FreezeCoverageFrame) -> Result<egui::TextureHandle> {
    anyhow::ensure!(
        (80..=640).contains(&frame.width)
            && (80..=360).contains(&frame.height)
            && frame.alpha.len() == (frame.width * frame.height) as usize,
        "Карта маски не совпадает с размерами холста."
    );
    let pixels = frame.alpha.iter().copied().map(C::from_gray).collect();
    let image = egui::ColorImage {
        size: [frame.width as usize, frame.height as usize],
        pixels,
    };
    Ok(ctx.load_texture(
        "Temporal Freeze exact alpha U8",
        image,
        egui::TextureOptions::NEAREST,
    ))
}

fn pixel_at(rect: Rect, pos: egui::Pos2, width: u32, height: u32) -> Option<(u32, u32)> {
    if width == 0
        || height == 0
        || !rect.is_finite()
        || !rect.is_positive()
        || !pos.x.is_finite()
        || !pos.y.is_finite()
        || pos.x < rect.left()
        || pos.y < rect.top()
        || pos.x >= rect.right()
        || pos.y >= rect.bottom()
    {
        return None;
    }
    let coordinate = |p: f32, low: f32, span: f32, extent: u32| {
        let offset = (f64::from(p) - f64::from(low)) * f64::from(extent) / f64::from(span);
        // Rect rejects a positive half-open OUT; only defend against float
        // representation error for an already-in-bounds pointer.
        (offset.floor() as u32).min(extent - 1)
    };
    Some((
        coordinate(pos.x, rect.left(), rect.width(), width),
        coordinate(pos.y, rect.top(), rect.height(), height),
    ))
}

fn attribution(alpha: u8, current: u64, donor: Option<u64>) -> String {
    match (alpha, donor) {
        (0, _) | (_, None) => format!("только текущий #{current}"),
        (_, Some(donor)) if donor == current => format!("тот же локальный кадр #{current}"),
        (255, Some(donor)) => format!("только донор #{donor}"),
        (_, Some(donor)) => format!("текущий #{current} + донор #{donor}"),
    }
}

fn show_map(ui: &mut egui::Ui, ready: &Ready) {
    let frame = ready.checked.frame();
    ui.label(
        Rich::new(format!(
            "Program #{} · {} кадр/с · {}×{}",
            frame.program_frame, frame.fps, frame.width, frame.height
        ))
        .strong()
        .monospace(),
    );
    ui.label(format!(
        "Локальные номера от 0 (после обрезки): текущий #{} · {}",
        frame.current_local,
        frame
            .donor_local
            .map_or_else(|| "донор не применяется".into(), |d| format!("донор #{d}")),
    ));
    if let Some((first, end)) = frame.active_local {
        ui.weak(format!(
            "Локальное окно маски [{first}, {end}) · пикселей с α > 0: {}",
            frame.weighted_pixels
        ));
    } else {
        ui.weak("Нет активного окна после обрезки, проверки силы и растеризации.");
    }
    match frame.donor_local {
        Some(donor) if donor == frame.current_local => {
            ui.weak("Донор и текущий — один кадр. Карта реальна, но отличия изображения не подразумеваются.");
        }
        None => {
            ui.weak(
                if frame
                    .active_local
                    .is_some_and(|(first, end)| !(first..end).contains(&frame.current_local))
                {
                    "Этот кадр вне полуоткрытого окна. Покрытие 0, донор не применяется."
                } else {
                    "Нет ненулевого покрытия для этого кадра, донор не применяется."
                },
            );
        }
        _ => {}
    }
    ui.weak("Покрытие α8: чёрный 0 · белый 255. Это данные маски, не кадр Program и не изображение донора.");
    let native = ready.texture.size_vec2();
    let factor = (ui.available_width().max(1.0) / native.x)
        .min(200.0 / native.y)
        .min(1.0);
    let response = ui.add(egui::Image::new((ready.texture.id(), native * factor)));
    let hovered = response
        .hover_pos()
        .filter(|pos| ui.clip_rect().contains(*pos))
        .and_then(|pos| pixel_at(response.rect, pos, frame.width, frame.height));
    let label = hovered
        .and_then(|(x, y)| {
            let alpha = frame.alpha.get((y * frame.width + x) as usize).copied()?;
            Some(format!(
                "X {x}, Y {y} · α {alpha}/255 · {}",
                attribution(alpha, frame.current_local, frame.donor_local)
            ))
        })
        .unwrap_or_else(|| "Наведите на карту: X, Y, α и локальные кадры".to_owned());
    ui.label(Rich::new(label).small().monospace());
}

pub(super) fn panel(
    ui: &mut egui::Ui,
    state: &mut TemporalUi,
    view: &View<'_>,
    target: &Target,
    preceding_action: bool,
) -> Option<Action> {
    if state.section != Section::Brush {
        return None;
    }
    let was_freeze = state
        .draft
        .as_ref()
        .and_then(|draft| draft.original.as_ref())
        .is_some_and(|saved| matches!(saved.mode, TemporalMode::Freeze { .. }));
    let clean = target.eligible && clean_freeze(state, view.strokes).is_some();
    let map = &mut state.freeze_map;
    if !was_freeze && !map.engaged() {
        return None;
    }
    if (!clean || preceding_action) && map.showing_or_pending() {
        map.changed();
    }
    ui.separator();
    let title = if map.expanded {
        "Скрыть карту Freeze"
    } else {
        "Карта маски Freeze…"
    };
    if ui.button(title).clicked() {
        if map.expanded {
            map.hide();
            return None;
        }
        map.expanded = true;
    }
    if !map.expanded {
        return None;
    }
    ui.weak(
        "Только просмотр применённого мазка. Настоящее покрытие холста, без изменения монтажа.",
    );
    if !clean {
        ui.weak(
            "Нужен один неизменённый применённый мазок Freeze, без активного редактирования точек.",
        );
    }
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.label("Кадр Program (от 0)");
        changed = ui
            .add(
                egui::TextEdit::singleline(&mut map.input)
                    .id_salt("kadrs26.freeze-map.frame")
                    .hint_text("Номер кадра")
                    .desired_width(104.0)
                    .char_limit(20),
            )
            .changed();
    });
    if changed {
        map.changed();
    }
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        if ui.add_enabled(clean && view.freeze_map_available && !map.busy()
                && !preceding_action && program_number(&map.input).is_some(),
            egui::Button::new("Показать покрытие"))
            .on_disabled_hover_text("Введите целый неотрицательный номер. Нужен применённый Freeze на обычном V1 и остановленный монтаж.")
            .clicked()
        {
            action = Some(Action::InspectFreezeMap);
        }
        if let Some(job) = &map.job {
            ui.spinner();
            if job.cancel.load(Ordering::Acquire) {
                ui.weak("Останавливаем проверку…");
            } else {
                ui.weak("Проверяем оригинал и растеризуем покрытие…");
                if ui.button("Отменить просмотр").clicked() {
                    action = Some(Action::CancelFreezeMap);
                }
            }
        }
    });
    if let Some((message, error)) = &map.notice {
        ui.label(
            Rich::new(message)
                .small()
                .color(if *error { C::LIGHT_RED } else { MUTE }),
        );
    }
    if !preceding_action && clean {
        if let Some(ready) = &map.ready {
            show_map(ui, ready);
        }
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved() -> TemporalStroke {
        TemporalStroke {
            id: 7,
            start_ms: 1003,
            end_ms: 1507,
            mode: TemporalMode::Freeze { anchor_ms: 763 },
            points: vec![BrushPoint { x: 0.0, y: 0.5 }],
            radius: 0.125,
            feather: 0.5,
            strength: 0.8125,
        }
    }

    #[test]
    fn exact_entry_is_only_the_saved_single_unchanged_freeze() {
        let one = saved();
        let mut state = TemporalUi {
            open: true,
            draft: Some(edit_existing(&one)),
            ..Default::default()
        };
        assert_eq!(clean_freeze(&state, std::slice::from_ref(&one)), Some(&one));
        state.draft.as_mut().unwrap().stroke.points[0].x = -0.0;
        assert!(clean_freeze(&state, std::slice::from_ref(&one)).is_none());
        state.draft = Some(edit_existing(&one));
        state.points.active = true;
        assert!(clean_freeze(&state, std::slice::from_ref(&one)).is_none());
        state.points.active = false;
        state.section = Section::Follow;
        assert!(clean_freeze(&state, std::slice::from_ref(&one)).is_none());
        state.section = Section::Brush;
        assert!(clean_freeze(&state, &[one.clone(), one]).is_none());
    }

    #[test]
    fn program_decimals_and_display_pixel_boundaries_are_half_open() {
        assert_eq!(program_number("0"), Some(0));
        assert_eq!(program_number("18"), Some(18));
        for n in ["", "-1", "3.5", "+4", "4 ", "18446744073709551616"] {
            assert_eq!(program_number(n), None);
        }
        let r = Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(96.0, 56.0));
        assert_eq!(pixel_at(r, egui::pos2(10.0, 20.0), 192, 112), Some((0, 0)));
        assert_eq!(
            pixel_at(r, egui::pos2(58.25, 47.75), 192, 112),
            Some((96, 55))
        );
        assert_eq!(
            pixel_at(r, egui::pos2(105.75, 75.75), 192, 112),
            Some((191, 111))
        );
        assert_eq!(pixel_at(r, egui::pos2(106.0, 50.0), 192, 112), None);
        assert_eq!(pixel_at(r, egui::pos2(14.0, 76.0), 192, 112), None);
        assert_eq!(pixel_at(r, egui::pos2(f32::NAN, 21.0), 192, 112), None);
    }

    #[test]
    fn cancellation_and_reopen_retire_epoch_but_do_not_admit_a_second_worker() {
        let mut map = FreezeMapUi {
            expanded: true,
            input: "18".into(),
            ..Default::default()
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let (_tx, rx) = mpsc::channel();
        let generation = map.generation;
        map.job = Some(Job {
            stamp: Stamp {
                generation,
                project: None,
                rev: 1,
                selection: None,
                clip: 22,
                source: "owned.mp4".into(),
                authored: saved(),
                frame: 18,
            },
            cancel: cancel.clone(),
            rx,
        });
        map.hide();
        assert!(map.busy() && cancel.load(Ordering::Acquire));
        map.expanded = true;
        map.input = "18".into();
        assert_ne!(map.generation, generation);
        assert!(!map.showing_or_pending());
    }

    #[test]
    fn map_escape_or_backdrop_wins_over_the_render_action() {
        assert!(matches!(
            settle_temporal_modal_action(Some(Action::InspectFreezeMap), true, false, true),
            Some(Action::Close)
        ));
        assert!(
            settle_temporal_modal_action(Some(Action::InspectFreezeMap), true, true, true)
                .is_none()
        );
    }

    #[test]
    fn mask_pixel_labels_distinguish_black_self_and_mixture() {
        assert_eq!(attribution(0, 18, Some(6)), "только текущий #18");
        assert_eq!(attribution(204, 6, Some(6)), "тот же локальный кадр #6");
        assert_eq!(attribution(255, 18, Some(6)), "только донор #6");
        assert_eq!(attribution(104, 18, Some(6)), "текущий #18 + донор #6");
    }
}
