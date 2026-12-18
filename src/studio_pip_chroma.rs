//! Native authoring of one exact RGB8 PiP chroma key. Program uses the
//! previously applied edit until a separate, verified Apply transaction.
use super::studio03::mask_with_chroma_supported;
use super::*;
use kadrs::{
    compose::{prove_pip_chroma_source, PipChromaSourceWitness},
    effects::Mask,
    pip_chroma::{
        PipChromaKey, MAX_PIP_CHROMA_SOFTNESS_MILLI, MAX_PIP_CHROMA_THRESHOLD_MILLI,
        MIN_PIP_CHROMA_THRESHOLD_MILLI,
    },
    timeline::TrackKind,
};

const TITLE: &str = "Цветовой ключ SDR";

#[derive(Default)]
pub(super) struct PipChromaUi {
    draft: Option<DraftKey>,
    worker: Option<Worker>,
}

impl PipChromaUi {
    pub(super) fn is_open(&self) -> bool {
        self.draft.is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Fields {
    hex: String,
    threshold: String,
    softness: String,
}

impl Fields {
    fn initial() -> Self {
        Self {
            hex: "#00FF00".into(),
            threshold: "100".into(),
            softness: "0".into(),
        }
    }

    fn from_saved(key: PipChromaKey) -> Self {
        Self {
            hex: color_text(key.rgb),
            threshold: key.threshold_milli.to_string(),
            softness: key.softness_milli.to_string(),
        }
    }

    fn candidate(&self, id: u64) -> Result<PipChromaKey> {
        let rgb =
            parse_rgb(&self.hex).context("Цвет должен быть в виде #RRGGBB, например #00FF00.")?;
        let threshold = decimal(
            &self.threshold,
            MIN_PIP_CHROMA_THRESHOLD_MILLI,
            MAX_PIP_CHROMA_THRESHOLD_MILLI,
        )
        .context("Порог: целое число от 10 до 350.")?;
        let softness = decimal(&self.softness, 0, MAX_PIP_CHROMA_SOFTNESS_MILLI)
            .context("Мягкость: целое число от 0 до 350.")?;
        let key = PipChromaKey {
            clip_id: id,
            rgb,
            threshold_milli: threshold,
            softness_milli: softness,
        };
        key.validate()?;
        Ok(key)
    }
}

fn decimal(input: &str, min: u16, max: u16) -> Option<u16> {
    if input.is_empty() || input.len() > 3 || !input.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number = input.parse().ok()?;
    (min..=max).contains(&number).then_some(number)
}

fn color_text([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

fn parse_rgb(input: &str) -> Option<[u8; 3]> {
    let bytes = input.as_bytes();
    if bytes.len() != 7 || bytes[0] != b'#' || !bytes[1..].iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    Some([
        u8::from_str_radix(&input[1..3], 16).ok()?,
        u8::from_str_radix(&input[3..5], 16).ok()?,
        u8::from_str_radix(&input[5..7], 16).ok()?,
    ])
}

#[derive(Clone)]
struct Scope {
    project: Option<PathBuf>,
    rev: u64,
    overlay: Overlay,
    lane: u8,
    fps: u32,
    saved: Option<PipChromaKey>,
    applied_mask: Option<Mask>,
}

impl Scope {
    fn current(&self, app: &Studio) -> bool {
        self.rev == app.rev
            && self.project.as_deref().map(Path::as_os_str)
                == app.file.as_deref().map(Path::as_os_str)
            && app.choice == Some(Selection::Overlay(self.overlay.id))
            && app.cut.base.fps == self.fps
            && app.cut.overlay_track(self.overlay.id) == self.lane
            && app.cut.pip_chroma == self.saved
            && current_mask(&app.cut, self.overlay.id) == self.applied_mask
            && app.cut.overlays.iter().any(|clip| {
                clip == &self.overlay
                    && clip.media.path.as_os_str() == self.overlay.media.path.as_os_str()
                    && clip.x.to_bits() == self.overlay.x.to_bits()
                    && clip.y.to_bits() == self.overlay.y.to_bits()
                    && clip.width.to_bits() == self.overlay.width.to_bits()
                    && clip.opacity.to_bits() == self.overlay.opacity.to_bits()
            })
    }
}

struct DraftKey {
    scope: Scope,
    fields: Fields,
    swatch: [u8; 3],
    ready: Option<Ready>,
    notice: Option<(String, bool)>,
}

impl DraftKey {
    fn current_key(&self) -> Result<PipChromaKey> {
        self.fields.candidate(self.scope.overlay.id)
    }

    fn ready_for(&self, key: PipChromaKey) -> Option<&PipChromaSourceWitness> {
        self.ready
            .as_ref()
            .filter(|r| r.input.matches(&self.fields, key))
            .map(|r| &r.source)
    }
}

#[derive(Clone)]
struct CheckInput {
    raw: Fields,
    key: PipChromaKey,
}

impl CheckInput {
    fn matches(&self, current: &Fields, key: PipChromaKey) -> bool {
        self.key == key && self.raw == *current
    }
}

struct Ready {
    input: CheckInput,
    source: PipChromaSourceWitness,
}
struct Worker {
    input: CheckInput,
    scope: Scope,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<PipChromaSourceWitness>>,
    started: Instant,
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

#[derive(Clone, Copy)]
enum Action {
    Close,
    Stop,
    Verify,
    Apply,
    Clear,
}

fn entry_refusal(cut: &Timeline, id: u64) -> Option<&'static str> {
    if cut
        .track_locks
        .is_edit_locked(EditLane::Video(cut.overlay_track(id)))
    {
        Some("Снимите блокировку редактирования этой видеодорожки.")
    } else if cut.pip_chroma.is_some_and(|key| key.clip_id != id) {
        Some("Сначала снимите ключ с другого слоя: один цветовой ключ на проект.")
    } else if cut.native_v1.is_some() || !matches!(cut.base.fps, 24 | 60 | 120) {
        Some("Нужен обычный проект с частотой 24, 60 или 120 кадр/с, без Native V1.")
    } else {
        None
    }
}

fn current_mask(cut: &Timeline, id: u64) -> Option<Mask> {
    cut.visual_fx.get(&id).and_then(|fx| fx.mask)
}

fn committed_status(key: bool, mask: Option<Mask>, shown: bool) -> Option<(&'static str, bool)> {
    let title = match (key, mask) {
        (true, Some(mask)) if mask_with_chroma_supported(mask) => "Ключ + прямоугольная маска",
        (true, Some(_)) => "Ключ и маска несовместимы",
        (true, None) => "Только цветовой ключ",
        (false, Some(_)) => "Только маска слоя",
        (false, None) => return None,
    };
    Some((title, shown))
}

pub(super) fn inspector_entry(ui: &mut egui::Ui, cut: &Timeline, id: u64) -> bool {
    let refusal = entry_refusal(cut, id);
    let key = cut.pip_chroma.is_some_and(|binding| binding.clip_id == id);
    let mask = current_mask(cut, id);
    let shown = cut.is_track_enabled(TrackKind::Video, cut.overlay_track(id));
    if let Some((text, visible)) = committed_status(key, mask, shown) {
        ui.horizontal_wrapped(|ui| {
            ui.label(Rich::new(text).small().color(if visible {
                design::MINT
            } else {
                design::MUTED
            }));
            if !visible {
                ui.weak("слой скрыт");
            }
        })
        .response
        .on_hover_text("Сохранённое состояние слоя. Неприменённые поля не меняют Program.");
    }
    ui.add_enabled(refusal.is_none(), egui::Button::new("Цветовой ключ SDR…"))
        .on_hover_text("Удалить выбранный цвет на одном статичном V2+. Эффект появится в Program после применения.")
        .on_disabled_hover_text(refusal.unwrap_or(""))
        .clicked()
}

impl Studio {
    pub(super) fn pip_chroma_open(&mut self, id: u64, ctx: &egui::Context) {
        if self.pip_chroma_blocked()
            || self.pip_chroma_busy()
            || self.pip_chroma_ui.is_open()
            || self.choice != Some(Selection::Overlay(id))
            || entry_refusal(&self.cut, id).is_some()
        {
            return;
        }
        let Some(overlay) = self.cut.overlays.iter().find(|clip| clip.id == id).cloned() else {
            return;
        };
        let saved = self.cut.pip_chroma;
        let scope = Scope {
            project: self.file.clone(),
            rev: self.rev,
            overlay,
            lane: self.cut.overlay_track(id),
            fps: self.cut.base.fps,
            saved,
            applied_mask: current_mask(&self.cut, id),
        };
        self.stop();
        self.pip_chroma_ui.draft = Some(DraftKey {
            fields: saved.map_or_else(Fields::initial, Fields::from_saved),
            swatch: saved.map_or([0, 255, 0], |key| key.rgb),
            scope,
            ready: None,
            notice: None,
        });
        ctx.request_repaint();
    }

    fn pip_chroma_blocked(&self) -> bool {
        self.pending.is_some()
            || self.media_proof_switch.is_some()
            || self.exiting
            || self.closing
            || self.progress.is_some()
            || self.recovery_blocks_editor()
    }

    pub(super) fn pip_chroma_busy(&self) -> bool {
        self.pip_chroma_ui.worker.is_some()
    }

    pub(super) fn pip_chroma_close(&mut self) {
        if let Some(worker) = &self.pip_chroma_ui.worker {
            worker.cancel.store(true, Ordering::Release);
        }
        self.pip_chroma_ui.draft = None;
    }

    pub(super) fn pip_chroma_tick(&mut self, ctx: &egui::Context) {
        if self.pip_chroma_blocked()
            || ctx.input(|input| input.viewport().close_requested())
            || self
                .pip_chroma_ui
                .draft
                .as_ref()
                .is_some_and(|draft| !draft.scope.current(self))
        {
            self.pip_chroma_close();
        }
        let Some(worker) = self.pip_chroma_ui.worker.as_ref() else {
            return;
        };
        let result = match worker.rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(50));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Проверка завершилась без ответа."))
            }
        };
        // Consume the one pending slot only when the worker has answered.
        let Some(worker) = self.pip_chroma_ui.worker.take() else {
            return;
        };
        if worker.cancel.load(Ordering::Acquire) || !worker.scope.current(self) {
            return;
        }
        let Some(draft) = &mut self.pip_chroma_ui.draft else {
            return;
        };
        if !draft
            .current_key()
            .is_ok_and(|key| worker.input.matches(&draft.fields, key))
        {
            return;
        }
        match result.and_then(|proof| {
            proof
                .revalidate()
                .context("Исходник цветового ключа изменился")?;
            Ok(proof)
        }) {
            Ok(source) => {
                draft.ready = Some(Ready {
                    input: worker.input.clone(),
                    source,
                });
                draft.notice = None;
            }
            Err(error) => {
                draft.notice = Some((
                    format!("Оригинал для цветового ключа не подтверждён: {error:#}"),
                    true,
                ))
            }
        }
        ctx.request_repaint();
    }

    pub(super) fn pip_chroma_window(&mut self, ctx: &egui::Context) {
        if self.pip_chroma_blocked()
            || self
                .pip_chroma_ui
                .draft
                .as_ref()
                .is_some_and(|draft| !draft.scope.current(self))
        {
            self.pip_chroma_close();
            return;
        }
        let worker = self.pip_chroma_ui.worker.as_ref();
        let Some(draft) = &mut self.pip_chroma_ui.draft else {
            return;
        };
        let hidden = !self
            .cut
            .is_track_enabled(TrackKind::Video, draft.scope.lane);
        let lock = self
            .cut
            .track_locks
            .is_edit_locked(EditLane::Video(draft.scope.lane));
        let width = (ctx.screen_rect().width() - 48.0).clamp(300.0, 554.0);
        let panel = egui::Modal::new(egui::Id::new("kadrs.pip-chroma.v76"))
            .backdrop_color(C::from_black_alpha(155))
            .frame(
                egui::Frame::popup(&ctx.style())
                    .fill(design::PANEL)
                    .stroke(Stroke::new(1.0_f32, design::LINE))
                    .corner_radius(6_u8)
                    .inner_margin(16),
            )
            .show(ctx, |ui| {
                ui.set_width(width);
                key_form(ui, draft, worker, lock, hidden)
            });
        if let Some(action) = panel
            .should_close()
            .then_some(Action::Close)
            .or(panel.inner)
        {
            match action {
                Action::Close => self.pip_chroma_close(),
                Action::Stop => {
                    if let Some(worker) = &self.pip_chroma_ui.worker {
                        worker.cancel.store(true, Ordering::Release);
                    }
                    self.pip_chroma_report("Проверка отменена; монтаж не изменён.", false);
                }
                Action::Verify => self.pip_chroma_verify(ctx),
                Action::Apply => self.pip_chroma_apply(),
                Action::Clear => self.pip_chroma_clear(),
            }
            ctx.request_repaint();
        }
    }

    fn pip_chroma_verify(&mut self, ctx: &egui::Context) {
        if self.pip_chroma_blocked() || self.pip_chroma_busy() {
            return;
        }
        let Some(draft) = self.pip_chroma_ui.draft.as_ref() else {
            return;
        };
        if !draft.scope.current(self) {
            return;
        }
        let scope = draft.scope.clone();
        let Ok(key) = draft.current_key() else {
            return;
        };
        if scope
            .applied_mask
            .is_some_and(|mask| !mask_with_chroma_supported(mask))
        {
            self.pip_chroma_report(
                "Эллипс и инверсия несовместимы с ключом. Измените или снимите маску отдельно.",
                true,
            );
            return;
        }
        if scope.saved == Some(key)
            || entry_refusal(&self.cut, key.clip_id).is_some()
            || !self.cut.is_track_enabled(TrackKind::Video, scope.lane)
        {
            return;
        }
        let tools = match self.tools() {
            Ok(tools) => tools,
            Err(error) => {
                self.pip_chroma_report(format!("Средства проверки недоступны: {error:#}"), true);
                return;
            }
        };
        let input = CheckInput {
            raw: draft.fields.clone(),
            key,
        };
        let mut snapshot = self.cut.clone();
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let task_cancel = cancel.clone();
        let worker_ctx = ctx.clone();
        match thread::Builder::new()
            .name("kadrs-pip-chroma".into())
            .spawn(move || {
                let result = (|| {
                    if task_cancel.load(Ordering::Acquire) {
                        bail!("Проверка цветового ключа отменена.");
                    }
                    snapshot.set_pip_chroma(Some(key))?;
                    prove_pip_chroma_source(&tools, &snapshot, key.clip_id, &task_cancel)
                        .context("Нужен подтверждённый SDR-оригинал для цветового ключа")
                })();
                let _ = tx.send(result);
                worker_ctx.request_repaint();
            }) {
            Ok(_) => {
                if let Some(draft) = &mut self.pip_chroma_ui.draft {
                    draft.notice = None;
                    draft.ready = None;
                }
                self.pip_chroma_ui.worker = Some(Worker {
                    input,
                    scope,
                    cancel,
                    rx,
                    started: Instant::now(),
                });
            }
            Err(error) => {
                self.pip_chroma_report(format!("Не удалось запустить проверку: {error}"), true)
            }
        }
    }

    fn pip_chroma_apply(&mut self) {
        if self.pip_chroma_blocked() || self.pip_chroma_busy() {
            return;
        }
        let Some(draft) = self.pip_chroma_ui.draft.as_ref() else {
            return;
        };
        if !draft.scope.current(self) {
            return;
        }
        let Ok(key) = draft.current_key() else {
            return;
        };
        if draft.scope.saved == Some(key)
            || draft
                .scope
                .applied_mask
                .is_some_and(|mask| !mask_with_chroma_supported(mask))
            || entry_refusal(&self.cut, key.clip_id).is_some()
            || !self
                .cut
                .is_track_enabled(TrackKind::Video, draft.scope.lane)
        {
            return;
        }
        let Some(witness) = draft.ready_for(key) else {
            return;
        };
        if let Err(error) = witness.revalidate() {
            if let Some(draft) = &mut self.pip_chroma_ui.draft {
                draft.ready = None;
            }
            self.pip_chroma_report(
                format!("Оригинал изменился после проверки. Проверьте заново: {error:#}"),
                true,
            );
            return;
        }
        if self.mutate(|cut| cut.set_pip_chroma(Some(key))).is_some() {
            self.pip_chroma_close();
            self.note("Цветовой ключ применён отдельно. Маска не менялась. Проверьте Program.");
        } else {
            self.pip_chroma_report(self.note.0.clone(), true);
        }
    }

    fn pip_chroma_clear(&mut self) {
        if self.pip_chroma_blocked() || self.pip_chroma_busy() {
            return;
        }
        let Some(draft) = &self.pip_chroma_ui.draft else {
            return;
        };
        if !draft.scope.current(self)
            || draft
                .scope
                .saved
                .is_none_or(|key| key.clip_id != draft.scope.overlay.id)
            || self
                .cut
                .track_locks
                .is_edit_locked(EditLane::Video(draft.scope.lane))
        {
            return;
        }
        if self.mutate(|cut| cut.set_pip_chroma(None)).is_some() {
            self.pip_chroma_close();
            self.note("Цветовой ключ снят отдельно. Маска не менялась. Ctrl+Z возвращает ключ.");
        } else {
            self.pip_chroma_report(self.note.0.clone(), true);
        }
    }

    fn pip_chroma_report(&mut self, text: impl Into<String>, error: bool) {
        if let Some(draft) = &mut self.pip_chroma_ui.draft {
            draft.notice = Some((text.into(), error));
        }
    }
}

fn number_field(ui: &mut egui::Ui, value: &mut String, characters: usize) -> bool {
    let size = egui::vec2(104.0, ui.spacing().interact_size.y);
    ui.add_sized(
        size,
        egui::TextEdit::singleline(value)
            .font(egui::TextStyle::Monospace)
            .min_size(size)
            .char_limit(characters),
    )
    .changed()
}

fn key_form(
    ui: &mut egui::Ui,
    draft: &mut DraftKey,
    worker: Option<&Worker>,
    locked: bool,
    hidden: bool,
) -> Option<Action> {
    let mut action = None;
    let before = draft.fields.clone();
    let overlay = &draft.scope.overlay;
    ui.horizontal_wrapped(|ui| {
        ui.label(Rich::new(TITLE).strong().size(22.0).color(design::TEXT));
        ui.label(
            Rich::new("RGB8 / BT.709")
                .small()
                .strong()
                .color(design::MINT),
        );
    });
    ui.label(
        Rich::new(format!(
            "Слой #{} · {}",
            overlay.id,
            name(&overlay.media.path)
        ))
        .strong(),
    )
    .on_hover_text(overlay.media.path.display().to_string());
    ui.weak(format!(
        "Исходник [{}, {}) мс · {} кадр/с · обычный V2+",
        overlay.in_ms, overlay.out_ms, draft.scope.fps
    ));
    ui.weak("Цвет задаётся в RGB8, не пипеткой с Program. Ключ работает до масштабирования слоя.");
    let mask = draft.scope.applied_mask;
    let incompatible_mask = mask.is_some_and(|mask| !mask_with_chroma_supported(mask));
    if mask.is_some() && !incompatible_mask {
        ui.weak("Прямоугольник ограничивает результат ключа. Маска меняется отдельно на вкладке «Анимация».");
    }
    ui.add_space(6.0);
    ui.add_enabled_ui(!locked, |ui| {
        egui::Grid::new("pip-chroma-fields")
            .num_columns(3)
            .spacing([10.0, 6.0])
            .show(ui, |ui| {
                ui.label("Цвет #RRGGBB");
                // Permit a modest malformed paste so strict validation,
                // rather than widget truncation, decides whether to accept it.
                number_field(ui, &mut draft.fields.hex, 16);
                ui.horizontal(|ui| {
                    let parsed = parse_rgb(&draft.fields.hex);
                    if let Some(rgb) = parsed {
                        draft.swatch = rgb;
                    }
                    if ui.color_edit_button_srgb(&mut draft.swatch)
                        .on_hover_text(if parsed.is_some() {
                            "Палитра RGB8 (это не выбор цвета на кадре)."
                        } else {
                            "Показан последний допустимый цвет. Исправьте #RRGGBB или выберите цвет в палитре."
                        }).changed()
                    {
                        draft.fields.hex = color_text(draft.swatch);
                    }
                });
                ui.end_row();
                ui.label("Порог, ‰");
                number_field(ui, &mut draft.fields.threshold, 8);
                ui.weak("10–350 · удаляемый диапазон");
                ui.end_row();
                ui.label("Мягкость, ‰");
                number_field(ui, &mut draft.fields.softness, 8);
                ui.weak("0–350 · 0 — жёсткая граница");
                ui.end_row();
            });
        if ui
            .small_button("Сбросить поля")
            .on_hover_text("Только черновик: зелёный #00FF00, порог 100, мягкость 0.")
            .clicked()
        {
            draft.fields = Fields::initial();
        }
    });
    let edited = draft.fields != before;
    if edited {
        draft.ready = None;
        draft.notice = None;
        if let Some(worker) = worker {
            worker.cancel.store(true, Ordering::Release);
        }
    }
    let key = draft.current_key();
    let changed = key
        .as_ref()
        .is_ok_and(|key| draft.scope.saved != Some(*key));
    let ready = key
        .as_ref()
        .is_ok_and(|key| draft.ready_for(*key).is_some());
    if locked {
        ui.label(Rich::new("Слой защищён от редактирования.").color(C::LIGHT_RED));
    } else if hidden {
        ui.weak(
            "Слой скрыт. Покажите его для проверки и применения; сохранённый ключ можно снять.",
        );
    } else if incompatible_mask {
        ui.label(Rich::new("Эллипс и инверсия несовместимы с ключом. Измените или снимите маску отдельно на вкладке «Анимация».").color(C::LIGHT_RED));
    } else if let Some(worker) = worker {
        ui.horizontal(|ui| {
            ui.spinner();
            if worker.cancel.load(Ordering::Acquire) {
                ui.weak("Останавливаем проверку…");
            } else {
                ui.label(format!(
                    "Проверяем локальный оригинал… {} с",
                    worker.started.elapsed().as_secs()
                ));
            }
        });
    } else if let Err(error) = &key {
        ui.label(Rich::new(format!("{error:#}")).color(C::LIGHT_RED));
    } else if let Some((message, error)) = &draft.notice {
        ui.label(Rich::new(message).color(if *error { C::LIGHT_RED } else { design::MINT }));
    } else if ready {
        ui.label(
            Rich::new(
                "Оригинал проверен: H.264 CFR, BT.709 limited, 8 бит. Применение ещё не выполнено.",
            )
            .color(design::MINT),
        );
    } else if changed {
        ui.weak("Проверьте настоящий оригинал перед применением: локальный MP4/MOV, точная частота проекта, явный BT.709 limited.");
    } else {
        ui.weak("Настройки совпадают с применёнными.");
    }
    ui.separator();
    ui.weak(if mask.is_some() && !incompatible_mask {
        "Program обновится после применения. Ключ с прямоугольной маской: формат v50 или новее. Снятие ключа оставляет маску."
    } else {
        "Program обновится после применения. Ключ не убирает ореолы и не выделяет объекты. Отдельный ключ: формат v49 или новее."
    });
    ui.horizontal_wrapped(|ui| {
        let idle = worker.is_none() && !locked;
        let can_author = idle && !hidden && !incompatible_mask;
        if ui
            .add_enabled(
                can_author && changed && !ready,
                egui::Button::new("Проверить оригинал"),
            )
            .clicked()
        {
            action = Some(Action::Verify);
        }
        let apply = egui::Button::new(Rich::new("Применить").strong().color(design::MINT))
            .fill(design::MINT_DARK)
            .stroke(Stroke::new(1.0_f32, design::MINT.gamma_multiply(0.65)));
        if ui
            .add_enabled(can_author && changed && ready, apply)
            .on_disabled_hover_text("Сначала проверьте оригинал для текущих полей.")
            .clicked()
        {
            action = Some(Action::Apply);
        }
        if draft.scope.saved.is_some()
            && ui
                .add_enabled(idle, egui::Button::new("Снять ключ"))
                .on_hover_text(
                    "Удалить только ключ, сохранив маску слоя. Проверка файла не требуется.",
                )
                .clicked()
        {
            action = Some(Action::Clear);
        }
        if worker.is_some_and(|active| !active.cancel.load(Ordering::Acquire))
            && ui.button("Отменить проверку").clicked()
        {
            action = Some(Action::Stop);
        }
        if ui.button("Отмена").clicked() {
            action = Some(Action::Close);
        }
    });
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_individual_joint_and_hidden_states_are_distinct() {
        let rect = Mask::default();
        assert_eq!(committed_status(false, None, false), None);
        assert_eq!(
            committed_status(false, Some(rect), true),
            Some(("Только маска слоя", true))
        );
        assert_eq!(
            committed_status(true, None, true),
            Some(("Только цветовой ключ", true))
        );
        assert_eq!(
            committed_status(true, Some(rect), true),
            Some(("Ключ + прямоугольная маска", true))
        );
        assert_eq!(
            committed_status(true, Some(rect), false),
            Some(("Ключ + прямоугольная маска", false))
        );
        assert_eq!(
            committed_status(
                true,
                Some(Mask {
                    invert: true,
                    ..rect
                }),
                true
            ),
            Some(("Ключ и маска несовместимы", true))
        );
    }

    #[test]
    fn exact_rgb_and_permille_limits_without_rounding() -> Result<()> {
        let mut fields = Fields::initial();
        assert_eq!(fields.candidate(7)?.rgb, [0, 255, 0]);
        fields.hex = "#02aF09".into();
        fields.threshold = "10".into();
        fields.softness = "350".into();
        let key = fields.candidate(7)?;
        assert_eq!(key.rgb, [2, 175, 9]);
        assert_eq!(key.threshold_milli, 10);
        assert_eq!(key.softness_milli, 350);
        assert_eq!(Fields::from_saved(key).hex, "#02AF09");
        for invalid in [
            "02AF09",
            "#02AF09ff",
            " #02AF09",
            "#00FF0Я",
            "#0F0",
            "#G20001",
        ] {
            assert!(parse_rgb(invalid).is_none(), "{invalid}");
        }
        for bad in ["9", "351", "100.0", "1e2", "-10", " 10"] {
            fields.threshold = bad.into();
            assert!(fields.candidate(7).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn changing_raw_input_retires_a_matching_numeric_receipt() -> Result<()> {
        let current = Fields::initial();
        let input = CheckInput {
            key: current.candidate(7)?,
            raw: current.clone(),
        };
        assert!(input.matches(&current, input.key));
        let changed = Fields {
            hex: "#00ff00".into(),
            ..current
        };
        assert_eq!(changed.candidate(7)?, input.key);
        assert!(!input.matches(&changed, input.key));
        Ok(())
    }
}
