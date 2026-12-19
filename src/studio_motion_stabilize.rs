//! Native authoring for one proven, original-raster V1 background correction.
use super::*;
use kadrs::{
    motion_stabilize::{validate_scope, StabilizePlan},
    motion_stabilize_review::{prepare_motion_stabilize_review, StabilizeReview},
};
use std::sync::TryLockError;

const TITLE: &str = "Стабилизация фона XY";
const POLL: Duration = Duration::from_millis(100);
const LIVE_CHECK: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) struct MotionStabilizeUi {
    view: Option<View>,
    worker: Option<Worker>,
    serial: u64,
    draft_checked: Option<(u64, Instant)>,
}

impl MotionStabilizeUi {
    pub(super) fn is_open(&self) -> bool {
        self.view.is_some()
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Scope {
    rev: u64,
    file: Option<PathBuf>,
    clip: u64,
    media: Media,
}

impl Scope {
    fn capture(app: &Studio, clip: u64) -> Result<Self> {
        anyhow::ensure!(
            app.choice == Some(Selection::Video(clip)),
            "Сначала выберите обычный клип V1 в монтаже."
        );
        let media = app
            .cut
            .base
            .clips
            .iter()
            .find(|c| c.id == clip)
            .context("Выбранный клип V1 не найден.")?
            .media
            .clone();
        Ok(Self {
            rev: app.rev,
            file: app.file.clone(),
            clip,
            media,
        })
    }

    fn matches(&self, app: &Studio) -> bool {
        app.rev == self.rev
            && app.file == self.file
            && app.choice == Some(Selection::Video(self.clip))
            && app
                .cut
                .base
                .clips
                .iter()
                .any(|c| c.id == self.clip && c.media == self.media)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Settings {
    strength: u16,
    crop: u16,
}

#[derive(Clone)]
struct Fields {
    strength: String,
    crop: String,
}

impl Fields {
    fn new(settings: Settings) -> Self {
        Self {
            strength: settings.strength.to_string(),
            crop: settings.crop.to_string(),
        }
    }

    fn settings(&self) -> Result<Settings> {
        fn exact(raw: &str, min: u16, max: u16, label: &str) -> Result<u16> {
            anyhow::ensure!(
                !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()),
                "{label}: введите целое число от {min} до {max}."
            );
            let n = raw
                .parse::<u16>()
                .with_context(|| format!("{label}: число вне диапазона."))?;
            anyhow::ensure!((min..=max).contains(&n), "{label}: допустимо {min}–{max}.");
            Ok(n)
        }
        Ok(Settings {
            strength: exact(&self.strength, 1, 1000, "Сила")?,
            crop: exact(&self.crop, 20, 200, "Предел обрезки")?,
        })
    }
}

struct View {
    scope: Scope,
    fields: Fields,
    /// Replaced on every raw field edit, new request, or explicit cancellation.
    epoch: u64,
    ready: Option<Ready>,
    notice: Option<(String, bool)>,
}

impl View {
    fn retire(&mut self, serial: u64) {
        self.epoch = serial;
        self.ready = None;
    }

    fn note(&mut self, text: impl Into<String>, error: bool) {
        self.notice = Some((text.into(), error));
    }
}

struct Worker {
    scope: Scope,
    epoch: u64,
    settings: Settings,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<StabilizeReview>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

struct Ready {
    epoch: u64,
    settings: Settings,
    checked: StabilizeReview,
    plan: StabilizePlan,
    original: egui::TextureHandle,
    stabilized: egui::TextureHandle,
    checked_at: Instant,
}

impl Ready {
    fn new(
        ctx: &egui::Context,
        epoch: u64,
        settings: Settings,
        expected: (u32, u32, u32),
        checked: StabilizeReview,
    ) -> Result<Self> {
        checked.revalidate()?;
        let frame = &checked.frame;
        let binding = &checked.binding;
        let plan = binding.plan()?;
        anyhow::ensure!(
            (frame.width, frame.height, frame.fps) == expected
                && frame.frame == plan.strongest_frame
                && (binding.width, binding.height, binding.fps) == expected
                && binding.strength_permille == settings.strength
                && binding.max_crop_permille == settings.crop,
            "Проверка вернула не тот кадр или параметры."
        );
        let size = [frame.width as usize, frame.height as usize];
        let bytes = size[0]
            .checked_mul(size[1])
            .and_then(|n| n.checked_mul(4))
            .context("Повреждён размер кадра A/B.")?;
        anyhow::ensure!(
            bytes > 0 && frame.before.len() == bytes && frame.after.len() == bytes,
            "Проверка вернула неполный кадр A/B."
        );
        let tex = |label, rgba: &[u8]| {
            ctx.load_texture(
                label,
                egui::ColorImage::from_rgba_unmultiplied(size, rgba),
                egui::TextureOptions::LINEAR,
            )
        };
        let original = tex("stabilize-xy-original", &frame.before);
        let stabilized = tex("stabilize-xy-stabilized", &frame.after);
        Ok(Self {
            epoch,
            settings,
            checked,
            plan,
            original,
            stabilized,
            checked_at: Instant::now(),
        })
    }

    fn applies_to(&self, view: &View) -> bool {
        self.epoch == view.epoch
            && view
                .fields
                .settings()
                .is_ok_and(|settings| settings == self.settings)
    }
}

#[derive(Clone, Copy)]
enum Action {
    Review,
    Apply,
    Clear,
    Cancel,
    Close,
}

fn next_serial(ui: &mut MotionStabilizeUi) -> u64 {
    ui.serial = ui.serial.wrapping_add(1);
    ui.serial
}

fn has_binding(cut: &Timeline, clip: u64) -> bool {
    cut.motion_stabilize
        .as_ref()
        .is_some_and(|b| b.clip_id == clip)
}

fn author_scope(cut: &Timeline, clip: u64) -> Result<u64> {
    anyhow::ensure!(
        !cut.track_locks.is_edit_locked(EditLane::V1),
        "EDIT LOCK: дорожка V1 защищена от правок."
    );
    anyhow::ensure!(
        matches!(cut.base.clips.as_slice(), [c] if c.id == clip),
        "Нужен один выбранный клип V1."
    );
    validate_scope(cut)
}

pub(super) fn inspector_entry(ui: &mut egui::Ui, cut: &Timeline, clip: u64) -> bool {
    let installed = has_binding(cut, clip);
    let response = ui
        .small_button(if installed {
            "Стабилизация фона XY… · включена"
        } else {
            "Стабилизация фона XY…"
        })
        .on_hover_text("Проверить оригинальные кадры и сравнить коррекцию. Монтаж меняется только после «Применить».");
    response.clicked()
}

impl Studio {
    fn stabilize_allowed(&self) -> bool {
        self.pending.is_none()
            && self.media_proof_switch.is_none()
            && !self.closing
            && !self.exiting
            && !self.recovery_blocks_editor()
            && !self.branch_busy()
            && self.progress.is_none()
            && !self.importing
    }

    pub(super) fn motion_stabilize_busy(&self) -> bool {
        self.motion_stabilize.worker.is_some()
    }

    pub(super) fn motion_stabilize_menu(&mut self, ui: &mut egui::Ui) {
        let clip = match self.choice {
            Some(Selection::Video(id)) => Some(id),
            _ => None,
        };
        if ui
            .add_enabled(
                clip.is_some() && self.stabilize_allowed(),
                egui::Button::new("Стабилизация фона XY…"),
            )
            .on_disabled_hover_text("Сначала выберите обычный клип на дорожке V1.")
            .clicked()
        {
            ui.close_menu();
            if let Some(clip) = clip {
                self.motion_stabilize_open(clip);
            }
        }
    }

    pub(super) fn motion_stabilize_open(&mut self, clip: u64) {
        if !self.stabilize_allowed() || self.motion_stabilize_busy() {
            return;
        }
        let scope = match Scope::capture(self, clip) {
            Ok(scope) => scope,
            Err(error) => {
                self.err(format!("{error:#}"));
                return;
            }
        };
        self.stop();
        let settings = self
            .cut
            .motion_stabilize
            .as_ref()
            .filter(|b| b.clip_id == clip)
            .map_or(
                Settings {
                    strength: 1000,
                    crop: 120,
                },
                |b| Settings {
                    strength: b.strength_permille,
                    crop: b.max_crop_permille,
                },
            );
        let epoch = next_serial(&mut self.motion_stabilize);
        self.motion_stabilize.view = Some(View {
            scope,
            fields: Fields::new(settings),
            epoch,
            ready: None,
            notice: None,
        });
    }

    pub(super) fn motion_stabilize_close(&mut self) {
        if let Some(worker) = &self.motion_stabilize.worker {
            worker.cancel.store(true, Ordering::Release);
        }
        self.motion_stabilize.view = None;
        next_serial(&mut self.motion_stabilize);
    }

    fn motion_stabilize_cancel(&mut self, edited: bool) {
        let had_result = self.motion_stabilize.worker.is_some()
            || self
                .motion_stabilize
                .view
                .as_ref()
                .is_some_and(|v| v.ready.is_some());
        if let Some(worker) = &self.motion_stabilize.worker {
            worker.cancel.store(true, Ordering::Release);
        }
        let serial = next_serial(&mut self.motion_stabilize);
        if let Some(view) = &mut self.motion_stabilize.view {
            view.retire(serial);
            if had_result {
                view.note(
                    if edited {
                        "Поля изменились. Проверьте заново."
                    } else {
                        "Проверка отменена. Монтаж не изменён."
                    },
                    false,
                );
            } else if edited {
                view.notice = None;
            }
        }
    }

    fn motion_stabilize_review(&mut self, ctx: &egui::Context) -> Result<()> {
        anyhow::ensure!(
            self.stabilize_allowed() && !self.motion_stabilize_busy(),
            "Дождитесь завершения текущей операции."
        );
        let view = self
            .motion_stabilize
            .view
            .as_ref()
            .context("Панель стабилизации закрыта.")?;
        anyhow::ensure!(
            view.scope.matches(self),
            "Монтаж или выбранный клип изменились."
        );
        author_scope(&self.cut, view.scope.clip)?;
        let settings = view.fields.settings()?;
        let scope = view.scope.clone();
        let tools = self.tools()?;
        let timeline = self.cut.clone();
        self.stop();
        if let Some(cancel) = &self.draft_cancel {
            cancel.store(true, Ordering::Release);
        }
        let epoch = next_serial(&mut self.motion_stabilize);
        if let Some(view) = &mut self.motion_stabilize.view {
            view.retire(epoch);
            view.notice = None;
        }
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let work_cancel = cancel.clone();
        let gate = self.render_gate.clone();
        let ctx2 = ctx.clone();
        thread::Builder::new()
            .name("kadrs-stabilize-review".into())
            .spawn(move || {
                let result = (|| {
                    let _guard = review_gate(&gate, &work_cancel)?;
                    prepare_motion_stabilize_review(
                        &tools,
                        &timeline,
                        settings.strength,
                        settings.crop,
                        &work_cancel,
                    )
                })();
                let _ = tx.send(result);
                ctx2.request_repaint();
            })
            .context("Не удалось запустить проверку стабилизации.")?;
        self.motion_stabilize.worker = Some(Worker {
            scope,
            epoch,
            settings,
            cancel,
            rx,
        });
        ctx.request_repaint();
        Ok(())
    }

    pub(super) fn motion_stabilize_tick(&mut self, ctx: &egui::Context) {
        let stale_view = self
            .motion_stabilize
            .view
            .as_ref()
            .is_some_and(|v| !self.stabilize_allowed() || !v.scope.matches(self));
        if stale_view {
            self.motion_stabilize_close();
            self.err("Стабилизация не применена: источник, клип или монтаж изменились.");
        }
        let ready = self
            .motion_stabilize
            .worker
            .as_ref()
            .map(|worker| worker.rx.try_recv());
        match ready {
            Some(Err(mpsc::TryRecvError::Empty)) => ctx.request_repaint_after(POLL),
            Some(result) => {
                let worker = self.motion_stabilize.worker.take().expect("polled worker");
                let live = !worker.cancel.load(Ordering::Acquire)
                    && self.stabilize_allowed()
                    && worker.scope.matches(self)
                    && self.motion_stabilize.view.as_ref().is_some_and(|v| {
                        v.epoch == worker.epoch
                            && v.scope == worker.scope
                            && v.fields.settings().is_ok_and(|s| s == worker.settings)
                    });
                if live {
                    let picture = result
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("Проверка прервана.")))
                        .and_then(|checked| {
                            anyhow::ensure!(
                                checked.binding.clip_id == worker.scope.clip,
                                "Проверка вернула другой клип."
                            );
                            Ready::new(
                                ctx,
                                worker.epoch,
                                worker.settings,
                                (self.cut.base.width, self.cut.base.height, self.cut.base.fps),
                                checked,
                            )
                        });
                    if let Some(view) = &mut self.motion_stabilize.view {
                        match picture {
                            Ok(ready) => {
                                view.ready = Some(ready);
                                view.notice = None;
                            }
                            Err(error) => {
                                view.note(format!("Стабилизация не проверена: {error:#}"), true)
                            }
                        }
                    }
                }
            }
            None => {}
        }
        if let Some(view) = &mut self.motion_stabilize.view {
            if let Some(ready) = &mut view.ready {
                let check = ready.checked_at.elapsed() >= LIVE_CHECK;
                if check {
                    ready.checked_at = Instant::now();
                    if let Err(error) = ready.checked.revalidate() {
                        view.ready = None;
                        view.note(
                            format!("Оригинал изменился после A/B: {error:#}. Проверьте заново."),
                            true,
                        );
                    }
                }
                if view.ready.is_some() {
                    ctx.request_repaint_after(LIVE_CHECK);
                }
            }
        }
    }

    pub(super) fn motion_stabilize_cache_tick(&mut self, ctx: &egui::Context) {
        let current = self
            .draft
            .as_ref()
            .filter(|draft| draft.rev == self.rev)
            .and_then(|draft| {
                draft
                    .stabilize_source
                    .as_ref()
                    .map(|witness| (draft.rev, witness.clone()))
            });
        let Some((rev, witness)) = current else {
            self.motion_stabilize.draft_checked = None;
            return;
        };
        let left = self
            .motion_stabilize
            .draft_checked
            .filter(|(checked_rev, _)| *checked_rev == rev)
            .and_then(|(_, when)| LIVE_CHECK.checked_sub(when.elapsed()))
            .filter(|left| !left.is_zero());
        if let Some(left) = left {
            ctx.request_repaint_after(left);
            return;
        }
        self.motion_stabilize.draft_checked = Some((rev, Instant::now()));
        if let Err(error) = witness.revalidate() {
            self.draft = None;
            self.texture = None;
            self.invalidate();
            let message = format!("Оригинал стабилизированного V1 изменился: {error:#}. Верните исходник или снимите стабилизацию.");
            self.draft_error = Some(message.clone());
            self.err(message);
        } else {
            ctx.request_repaint_after(LIVE_CHECK);
        }
    }

    fn motion_stabilize_apply(&mut self) -> Result<()> {
        anyhow::ensure!(
            self.stabilize_allowed() && !self.motion_stabilize_busy(),
            "Дождитесь завершения текущей операции."
        );
        let view = self
            .motion_stabilize
            .view
            .as_ref()
            .context("Панель стабилизации закрыта.")?;
        anyhow::ensure!(
            view.scope.matches(self),
            "Монтаж или выбранный клип изменились."
        );
        author_scope(&self.cut, view.scope.clip)?;
        let ready = view
            .ready
            .as_ref()
            .filter(|ready| ready.applies_to(view))
            .context("Для этих полей нет актуальной проверки A/B.")?;
        let binding = ready.checked.binding.clone();
        anyhow::ensure!(
            self.cut.motion_stabilize.as_ref() != Some(&binding),
            "Эти параметры уже применены."
        );
        ready
            .checked
            .revalidate_for(&self.cut)
            .context("Проверка A/B больше не действует")?;
        if self
            .mutate(|timeline| timeline.set_motion_stabilize(Some(binding)))
            .is_none()
        {
            bail!("{}", self.note.0);
        }
        self.sync_edit();
        self.motion_stabilize_close();
        self.note("Стабилизация фона XY применена. Перестраивается оригинальный Program.");
        Ok(())
    }

    fn motion_stabilize_clear(&mut self) -> Result<()> {
        anyhow::ensure!(
            self.stabilize_allowed() && !self.motion_stabilize_busy(),
            "Дождитесь завершения текущей операции."
        );
        let view = self
            .motion_stabilize
            .view
            .as_ref()
            .context("Панель стабилизации закрыта.")?;
        anyhow::ensure!(
            view.scope.matches(self) && has_binding(&self.cut, view.scope.clip),
            "Нет установленной стабилизации этого клипа."
        );
        anyhow::ensure!(
            !self.cut.track_locks.is_edit_locked(EditLane::V1),
            "EDIT LOCK: дорожка V1 защищена от правок."
        );
        // Clearing never demands access to or analysis of the old original.
        if self
            .mutate(|timeline| timeline.set_motion_stabilize(None))
            .is_none()
        {
            bail!("{}", self.note.0);
        }
        self.sync_edit();
        self.motion_stabilize_close();
        self.note("Стабилизация фона XY снята.");
        Ok(())
    }

    pub(super) fn motion_stabilize_window(&mut self, ctx: &egui::Context) {
        if !self.motion_stabilize.is_open() {
            return;
        }
        if !self.stabilize_allowed() {
            self.motion_stabilize_close();
            return;
        }
        let busy = self.motion_stabilize_busy();
        let canceling = self
            .motion_stabilize
            .worker
            .as_ref()
            .is_some_and(|worker| worker.cancel.load(Ordering::Acquire));
        let clip = self
            .motion_stabilize
            .view
            .as_ref()
            .expect("open view")
            .scope
            .clip;
        let scope = author_scope(&self.cut, clip).map_err(|error| format!("{error:#}"));
        let installed = self
            .cut
            .motion_stabilize
            .as_ref()
            .filter(|b| b.clip_id == clip);
        let locked = self.cut.track_locks.is_edit_locked(EditLane::V1);
        let outer = ctx.screen_rect();
        let response = egui::Modal::new(egui::Id::new("kadrs.stabilize-xy"))
            .frame(
                egui::Frame::popup(&ctx.style())
                    .fill(design::PANEL)
                    .stroke(Stroke::new(1.0_f32, design::LINE))
                    .corner_radius(6)
                    .inner_margin(16),
            )
            .backdrop_color(C::from_black_alpha(158))
            .show(ctx, |ui| {
                ui.set_width((outer.width() - 48.0).clamp(280.0, 765.0));
                show_editor(
                    ui,
                    self.motion_stabilize.view.as_mut().expect("open view"),
                    &scope,
                    installed,
                    busy,
                    canceling,
                    locked,
                    (outer.height() - 210.0).clamp(150.0, 510.0),
                )
            });
        let (edited, picked) = response.inner;
        if edited {
            self.motion_stabilize_cancel(true);
        }
        let action = picked.or_else(|| response.should_close().then_some(Action::Close));
        let result = match action {
            Some(Action::Review) if !edited => self.motion_stabilize_review(ctx),
            Some(Action::Apply) if !edited => self.motion_stabilize_apply(),
            Some(Action::Clear) => self.motion_stabilize_clear(),
            Some(Action::Cancel) => {
                self.motion_stabilize_cancel(false);
                Ok(())
            }
            Some(Action::Close) => {
                self.motion_stabilize_close();
                Ok(())
            }
            _ => Ok(()),
        };
        if let Err(error) = result {
            if let Some(view) = &mut self.motion_stabilize.view {
                view.ready = None;
                view.note(format!("{error:#}"), true);
            }
        }
    }
}

fn review_gate<'a>(
    gate: &'a Mutex<()>,
    cancel: &AtomicBool,
) -> Result<std::sync::MutexGuard<'a, ()>> {
    loop {
        anyhow::ensure!(!cancel.load(Ordering::Acquire), "Проверка отменена.");
        match gate.try_lock() {
            Ok(held) => return Ok(held),
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(12)),
            Err(TryLockError::Poisoned(_)) => bail!("Общий рендерер недоступен."),
        }
    }
}

fn retained(crop: u32, full: u32) -> f64 {
    100.0 * f64::from(crop) / f64::from(full)
}

fn exact_field(ui: &mut egui::Ui, id: &'static str, label: &str, raw: &mut String) -> bool {
    ui.label(label);
    let changed = ui
        .add(
            egui::TextEdit::singleline(raw)
                .id_salt(id)
                .desired_width(90.0)
                .char_limit(16),
        )
        .changed();
    ui.end_row();
    changed
}

fn show_editor(
    ui: &mut egui::Ui,
    view: &mut View,
    scope: &std::result::Result<u64, String>,
    installed: Option<&kadrs::motion_stabilize::StabilizeBinding>,
    busy: bool,
    canceling: bool,
    locked: bool,
    body: f32,
) -> (bool, Option<Action>) {
    ui.heading(TITLE);
    ui.label(format!(
        "V1 #{} · {}",
        view.scope.clip,
        name(&view.scope.media.path)
    ));
    ui.separator();
    let mut edited = false;
    egui::ScrollArea::vertical().id_salt("stabilize-xy-body").max_height(body).show(ui, |ui| {
        ui.weak("Только локальный дрейф XY фона относительно первого физического кадра. Без панорамирования, поворота, дорисовки и интерполяции.");
        ui.weak("Один полный SDR BT.709 клип V1, 1×, 0,5–3 с, 24/60/120 кадр/с. Звук и шкала времени не меняются.");
        match scope {
            Ok(count) => { ui.label(format!("По монтажу ожидается {count} кадров; счёт будет сверен на оригинале.")); }
            Err(reason) => { ui.colored_label(GOLD, reason); }
        }
        if let Some(binding) = installed {
            ui.label(Rich::new(format!("В монтаже: сила {}‰ · предел обрезки {}‰", binding.strength_permille, binding.max_crop_permille))
                .color(design::MINT));
        }
        ui.add_enabled_ui(scope.is_ok(), |ui| {
            egui::Grid::new("stabilize-xy-controls").spacing([14.0, 6.0]).show(ui, |ui| {
                edited |= exact_field(ui, "stabilize-strength", "Сила, ‰", &mut view.fields.strength);
                edited |= exact_field(ui, "stabilize-crop", "Предел обрезки на ось, ‰", &mut view.fields.crop);
            });
        });
        if let Err(error) = view.fields.settings() {
            ui.colored_label(GOLD, format!("{error:#}"));
        }
        ui.weak("Обрезается одинаковое окно на всех кадрах; доли относятся к полной ширине / высоте. Без прокси: активные Draft и Full используют оригинальный холст.");
        if busy {
            ui.horizontal_wrapped(|ui| {
                ui.spinner();
                ui.label(if canceling { "Останавливаем проверку…" } else { "Измеряем фон по физическим кадрам и готовим A/B…" });
            });
        }
        if let Some(ready) = view.ready.as_ref().filter(|r| !edited && r.applies_to(view)) {
            let frame = &ready.checked.frame;
            let plan = &ready.plan;
            let binding = &ready.checked.binding;
            ui.separator();
            ui.label(Rich::new(format!("Program A/B · кадр #{} с нуля · {} кадр/с", frame.frame, frame.fps))
                .color(design::MINT).strong());
            ui.label(format!("Минимальная уверенность: {:.1}% · окно {}×{} · холст {}×{}",
                f64::from(binding.min_confidence_permille) / 10.0, plan.crop_width, plan.crop_height,
                binding.width, binding.height));
            ui.label(format!("Сохранено поля: {:.1}% ширины / {:.1}% высоты · поля {} / {} пикс.",
                retained(plan.crop_width, binding.width), retained(plan.crop_height, binding.height),
                plan.margin_x, plan.margin_y));
            let max_w = ((ui.available_width() - 14.0) / 2.0).clamp(100.0, 360.0);
            let scale = (max_w / frame.width as f32).min(222.0 / frame.height as f32).min(1.0);
            let size = egui::vec2(frame.width as f32 * scale, frame.height as f32 * scale);
            ui.horizontal_top(|ui| {
                for (title, tex) in [("Оригинал", &ready.original), ("Стабилизировано", &ready.stabilized)] {
                    ui.vertical(|ui| {
                        ui.label(title);
                        ui.add(egui::Image::new((tex.id(), size)));
                    });
                }
            });
            ui.weak("Один и тот же кадр с наибольшей коррекцией. Это не воспроизведение и не прослушивание.");
        }
        if let Some((notice, error)) = &view.notice {
            ui.colored_label(if *error { GOLD } else { design::MINT }, notice);
        }
    });
    let can_apply = !busy
        && !edited
        && scope.is_ok()
        && view
            .ready
            .as_ref()
            .is_some_and(|r| r.applies_to(view) && installed != Some(&r.checked.binding));
    let mut action = None;
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                !busy && !edited && scope.is_ok() && view.fields.settings().is_ok(),
                egui::Button::new("Проверить и сравнить A/B"),
            )
            .clicked()
        {
            action = Some(Action::Review);
        }
        if ui
            .add_enabled(can_apply, egui::Button::new("Применить"))
            .clicked()
        {
            action = Some(Action::Apply);
        }
        if installed.is_some()
            && ui
                .add_enabled(!busy && !locked, egui::Button::new("Снять стабилизацию"))
                .clicked()
        {
            action = Some(Action::Clear);
        }
        if busy
            && ui
                .add_enabled(!canceling, egui::Button::new("Отменить проверку"))
                .clicked()
        {
            action = Some(Action::Cancel);
        }
        if ui.button("Закрыть").clicked() {
            action = Some(Action::Close);
        }
    });
    (edited, action)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_fields_do_not_clamp_or_silently_enable_defaults() {
        let mut f = Fields::new(Settings {
            strength: 1000,
            crop: 120,
        });
        assert_eq!(
            f.settings().unwrap(),
            Settings {
                strength: 1000,
                crop: 120
            }
        );
        for input in ["", "0", "1001", "+50", "1.5", "５０", " 80"] {
            f.strength = input.into();
            assert!(f.settings().is_err(), "{input}");
        }
        f.strength = "1".into();
        for input in ["19", "201", "65536", "−20"] {
            f.crop = input.into();
            assert!(f.settings().is_err(), "{input}");
        }
        f.crop = "020".into();
        assert_eq!(
            f.settings().unwrap(),
            Settings {
                strength: 1,
                crop: 20
            }
        );
    }

    #[test]
    fn canceled_review_never_acquires_gate() {
        let gate = Mutex::new(());
        let cancel = AtomicBool::new(true);
        assert!(review_gate(&gate, &cancel).is_err());
    }
}
