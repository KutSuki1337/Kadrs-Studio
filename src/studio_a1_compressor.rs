//! Exact parameter editor for one independent stereo A1 compressor.
use super::studio_a1_bell_eq::{a1_numeric_edit, A1ChainState};
use super::*;
use kadrs::{
    a1_compressor::A1Compressor,
    a1_compressor_render::{prove_a1_compressor_source, A1CompressorSourceWitness},
};

const PAIRS_PER_MS: u64 = 48;
fn defaults(clip_id: u64, visible_samples: u64) -> A1Compressor {
    A1Compressor {
        clip_id,
        visible_samples,
        threshold_cdb: -1800,
        ratio_milli: 4000,
        attack_ms: 10,
        release_ms: 100,
        enabled: true,
    }
}

#[derive(Default)]
pub(super) struct A1CompressorUi {
    draft: Option<Session>,
    worker: Option<Worker>,
}
impl A1CompressorUi {
    pub(super) fn is_open(&self) -> bool {
        self.draft.is_some()
    }
    fn cancel_worker(&self) {
        if let Some(worker) = &self.worker {
            worker.cancel.store(true, Ordering::Release);
        }
    }
}

#[derive(Clone)]
struct Scope {
    path: Option<PathBuf>,
    rev: u64,
    clip: AudioClip,
    saved: Option<A1Compressor>,
    disk_settings: Option<A1Compressor>,
    dirty: bool,
}
impl Scope {
    fn current(&self, app: &Studio) -> bool {
        self.path.as_deref().map(Path::as_os_str) == app.file.as_deref().map(Path::as_os_str)
            && app.rev == self.rev
            && app.choice == Some(Selection::Audio(self.clip.id))
            && app.cut.a1_compressor == self.saved
            && app.saved.a1_compressor == self.disk_settings
            && app.dirty() == self.dirty
            && app.cut.audio.iter().any(|audio| {
                audio == &self.clip
                    && audio.gain.to_bits() == self.clip.gain.to_bits()
                    && audio.path.as_os_str() == self.clip.path.as_os_str()
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Fields {
    threshold: String,
    ratio: String,
    attack: String,
    release: String,
    enabled: bool,
}
impl Fields {
    fn from_settings(value: &A1Compressor) -> Self {
        Self {
            threshold: format_decimal(i64::from(value.threshold_cdb), 2),
            ratio: format_decimal(i64::from(value.ratio_milli), 3),
            attack: value.attack_ms.to_string(),
            release: value.release_ms.to_string(),
            enabled: value.enabled,
        }
    }

    fn settings(&self, id: u64, visible_samples: u64) -> Result<A1Compressor> {
        let threshold_cdb = fixed_decimal(&self.threshold, 2, true)
            .and_then(|value| i16::try_from(value).ok())
            .context("Порог: число от −60.00 до 0.00 дБFS, до двух знаков после запятой.")?;
        let ratio = self.ratio.trim();
        let ratio = ratio.strip_suffix(":1").unwrap_or(ratio);
        let ratio_milli = fixed_decimal(ratio, 3, false)
            .and_then(|value| u16::try_from(value).ok())
            .context("Коэффициент: число 1.000–20.000, например 4 или 4:1.")?;
        let attack_ms = whole(&self.attack).context("Атака: целое число 1–250 мс.")?;
        let release_ms = whole(&self.release).context("Восстановление: целое число 10–2000 мс.")?;
        let value = A1Compressor {
            clip_id: id,
            visible_samples,
            threshold_cdb,
            ratio_milli,
            attack_ms,
            release_ms,
            enabled: self.enabled,
        };
        value.validate()?;
        Ok(value)
    }
}

fn whole(text: &str) -> Option<u16> {
    let text = text.trim();
    if text.is_empty() || !text.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn format_decimal(value: i64, precision: u32) -> String {
    let scale = 10_u64.pow(precision);
    let abs = value.unsigned_abs();
    format!(
        "{}{}.{:0width$}",
        if value < 0 { "-" } else { "" },
        abs / scale,
        abs % scale,
        width = precision as usize
    )
}

fn fixed_decimal(text: &str, precision: u32, signed: bool) -> Option<i64> {
    let mut text = text.trim();
    let mut negative = false;
    if signed {
        if let Some(rest) = text.strip_prefix('-').or_else(|| text.strip_prefix('−')) {
            text = rest;
            negative = true;
        } else if let Some(rest) = text.strip_prefix('+') {
            text = rest;
        }
    }
    if text.is_empty() || text.len() > 16 {
        return None;
    }
    let separator = text.find(['.', ',']);
    let (whole, frac) = if let Some(pos) = separator {
        let (whole, rest) = text.split_at(pos);
        let frac = &rest[1..];
        if frac.is_empty() || frac.len() > precision as usize {
            return None;
        }
        (whole, frac)
    } else {
        (text, "")
    };
    if (whole.is_empty() && frac.is_empty())
        || !whole
            .bytes()
            .chain(frac.bytes())
            .all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let head = if whole.is_empty() {
        0
    } else {
        whole.parse::<i64>().ok()?
    };
    let tail = if frac.is_empty() {
        0
    } else {
        frac.parse::<i64>().ok()?
    };
    let value = head
        .checked_mul(10_i64.checked_pow(precision)?)?
        .checked_add(tail.checked_mul(10_i64.checked_pow(precision - frac.len() as u32)?)?)?;
    if negative {
        value.checked_neg()
    } else {
        Some(value)
    }
}

struct Session {
    scope: Scope,
    visible_samples: u64,
    fields: Fields,
    eligibility: Option<String>,
    ready: Option<Ready>,
    notice: Option<(String, bool)>,
}
struct Ready {
    fields: Fields,
    settings: A1Compressor,
    proof: A1CompressorSourceWitness,
}
impl Session {
    fn current_settings(&self) -> Result<A1Compressor> {
        self.fields
            .settings(self.scope.clip.id, self.visible_samples)
    }

    fn changed(&self, settings: &A1Compressor) -> bool {
        self.scope.saved.as_ref() != Some(settings)
    }

    fn can_apply(&self, settings: &A1Compressor) -> bool {
        self.eligibility.is_none()
            && self.changed(settings)
            && (!settings.is_active()
                || self.ready.as_ref().is_some_and(|ready| {
                    ready.settings == *settings && ready.fields == self.fields
                }))
    }
}

struct Worker {
    fields: Fields,
    settings: A1Compressor,
    scope: Scope,
    cancel: Arc<AtomicBool>,
    reply: mpsc::Receiver<Result<A1CompressorSourceWitness>>,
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
    Cancel,
    Check,
    Apply,
    Clear,
}

pub(super) fn a1_compressor_trigger(ui: &mut egui::Ui, cut: &Timeline, id: u64) -> bool {
    if !cut
        .audio
        .iter()
        .any(|clip| clip.id == id && clip.track == 0)
    {
        return false;
    }
    let own = cut
        .a1_compressor
        .as_ref()
        .filter(|processor| processor.clip_id == id);
    let other = cut
        .a1_compressor
        .as_ref()
        .filter(|processor| processor.clip_id != id);
    let mut refusal = if cut.track_locks.is_edit_locked(EditLane::Audio(0))
        || cut.track_locks.is_sync_locked(0)
    {
        Some("A1 защищена. Сначала снимите блокировку редактирования и SYNC.".to_owned())
    } else if cut.detached_audio.contains_key(&id) {
        Some("Нужен независимый клип A1, не отделённый звук V1.".to_owned())
    } else {
        other.map(|processor| format!("Сначала снимите компрессор с клипа #{}.", processor.clip_id))
    };
    if own.is_none() {
        if !cut
            .audio_tracks
            .iter()
            .any(|track| track.id == 0 && track.enabled)
        {
            refusal
                .get_or_insert_with(|| "A1 выключена. Включите дорожку перед настройкой.".into());
        } else if cut
            .a1_gain_envelope
            .as_ref()
            .is_some_and(|gain| gain.clip_id == id)
        {
            refusal
                .get_or_insert_with(|| "Сначала снимите огибающую усиления с этого клипа.".into());
        }
    }
    ui.add_enabled(refusal.is_none(), egui::Button::new("Компрессор A1…"))
        .on_hover_text("Один стереосвязанный компрессор на выбранном независимом клипе A1.")
        .on_disabled_hover_text(refusal.unwrap_or_default())
        .clicked()
}

impl Studio {
    pub(super) fn a1_compressor_open(&mut self, ctx: &egui::Context, id: u64) {
        if self.a1_compressor.is_open()
            || self.a1_compressor_busy()
            || self.a1_compressor_blocked()
            || self.choice != Some(Selection::Audio(id))
        {
            return;
        }
        let Some(clip) = self
            .cut
            .audio
            .iter()
            .find(|clip| clip.id == id && clip.track == 0)
            .cloned()
        else {
            return;
        };
        let old = self.cut.a1_compressor.clone();
        if old.as_ref().is_some_and(|settings| settings.clip_id != id) {
            return;
        }
        let (visible_samples, eligibility) = match self.cut.a1_compressor_target_samples(id) {
            Ok(samples) => (samples, None),
            Err(error) => {
                let Some(saved) = old.as_ref() else {
                    self.err(format!("Компрессор недоступен: {error:#}"));
                    return;
                };
                (saved.visible_samples, Some(format!("{error:#}")))
            }
        };
        let value = old.unwrap_or_else(|| defaults(id, visible_samples));
        self.stop();
        self.a1_compressor.draft = Some(Session {
            scope: Scope {
                path: self.file.clone(),
                rev: self.rev,
                clip,
                saved: old,
                disk_settings: self.saved.a1_compressor,
                dirty: self.dirty(),
            },
            visible_samples,
            fields: Fields::from_settings(&value),
            eligibility,
            ready: None,
            notice: None,
        });
        ctx.request_repaint();
    }

    pub(super) fn a1_compressor_busy(&self) -> bool {
        self.a1_compressor.worker.is_some()
    }

    pub(super) fn a1_compressor_close(&mut self) {
        self.a1_compressor.cancel_worker();
        self.a1_compressor.draft = None;
    }

    fn a1_compressor_blocked(&self) -> bool {
        self.pending.is_some()
            || self.media_proof_switch.is_some()
            || self.closing
            || self.exiting
            || self.recovery_blocks_editor()
            || self.progress.is_some()
            || self.importing
            || self.branch_busy()
            || self.autocut_write_busy()
    }

    pub(super) fn a1_compressor_tick(&mut self, ctx: &egui::Context) {
        if self.a1_compressor_blocked() || ctx.input(|input| input.viewport().close_requested()) {
            self.a1_compressor_close();
        } else if self
            .a1_compressor
            .draft
            .as_ref()
            .is_some_and(|draft| !draft.scope.current(self))
        {
            self.a1_compressor_close();
            self.note("Выбор или монтаж изменился. Черновик Компрессор закрыт без применения.");
        }
        let Some(worker) = &self.a1_compressor.worker else {
            return;
        };
        let result = match worker.reply.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(120));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Проверка WAV завершилась без ответа"))
            }
        };
        let worker = self
            .a1_compressor
            .worker
            .take()
            .expect("pending Компрессор proof");
        if worker.cancel.load(Ordering::Acquire)
            || self.a1_compressor_blocked()
            || !worker.scope.current(self)
        {
            return;
        }
        let Some(draft) = self.a1_compressor.draft.as_mut() else {
            return;
        };
        if draft.fields != worker.fields
            || !draft
                .current_settings()
                .is_ok_and(|now| now == worker.settings)
        {
            return;
        }
        match result {
            Ok(proof) => {
                draft.ready = Some(Ready {
                    fields: worker.fields.clone(),
                    settings: worker.settings,
                    proof,
                });
                draft.notice = None;
            }
            Err(error) => draft.notice = Some((format!("Компрессор не проверен: {error:#}"), true)),
        }
        ctx.request_repaint();
    }

    pub(super) fn a1_compressor_window(&mut self, ctx: &egui::Context) {
        if self.a1_compressor_blocked()
            || self
                .a1_compressor
                .draft
                .as_ref()
                .is_some_and(|draft| !draft.scope.current(self))
        {
            self.a1_compressor_close();
            return;
        }
        let clear_locked = self.cut.track_locks.is_edit_locked(EditLane::Audio(0))
            || self.cut.track_locks.is_sync_locked(0);
        let busy = self.a1_compressor.worker.as_ref().map(|work| {
            (
                work.cancel.load(Ordering::Acquire),
                work.started.elapsed().as_secs(),
            )
        });
        let cancel = self
            .a1_compressor
            .worker
            .as_ref()
            .map(|work| work.cancel.clone());
        let Some(draft) = &mut self.a1_compressor.draft else {
            return;
        };
        let chain = A1ChainState::read(&self.cut, draft.scope.clip.id);
        let width = (ctx.screen_rect().width() - 48.0).clamp(300.0, 555.0);
        let response = egui::Modal::new(egui::Id::new("kadrs.a1.compressor.v71"))
            .frame(
                egui::Frame::popup(&ctx.style())
                    .fill(design::PANEL)
                    .stroke(Stroke::new(1.0_f32, design::LINE))
                    .corner_radius(6_u8)
                    .inner_margin(16),
            )
            .backdrop_color(C::from_black_alpha(157))
            .show(ctx, |ui| {
                ui.set_width(width);
                panel(ui, draft, busy, clear_locked, cancel.as_deref(), chain)
            });
        if let Some(action) = response
            .should_close()
            .then_some(Action::Close)
            .or(response.inner)
        {
            match action {
                Action::Close => self.a1_compressor_close(),
                Action::Cancel => {
                    self.a1_compressor.cancel_worker();
                    self.a1_compressor_status("Проверка отменена. Проект не изменён.", false);
                }
                Action::Check => self.a1_compressor_check(ctx),
                Action::Apply => self.a1_compressor_apply(),
                Action::Clear => self.a1_compressor_clear(),
            }
            ctx.request_repaint();
        }
    }

    fn a1_compressor_status(&mut self, message: impl Into<String>, error: bool) {
        if let Some(draft) = &mut self.a1_compressor.draft {
            draft.notice = Some((message.into(), error));
        }
    }

    fn a1_compressor_check(&mut self, ctx: &egui::Context) {
        if self.a1_compressor_busy() || self.a1_compressor_blocked() {
            return;
        }
        let Some(draft) = &self.a1_compressor.draft else {
            return;
        };
        if !draft.scope.current(self) || draft.eligibility.is_some() {
            return;
        }
        let Ok(settings) = draft.current_settings() else {
            return;
        };
        if !settings.is_active() || !draft.changed(&settings) {
            return;
        }
        let scope = draft.scope.clone();
        let fields = draft.fields.clone();
        let work = (|| {
            let samples = self.cut.a1_compressor_target_samples(settings.clip_id)?;
            if samples != settings.visible_samples {
                bail!("Диапазон клипа изменился. Откройте Компрессор заново.");
            }
            let source_out = scope
                .clip
                .out_ms
                .checked_mul(PAIRS_PER_MS)
                .context("Переполнение Source OUT")?;
            Ok((self.tools()?, source_out))
        })();
        let (tools, source_out) = match work {
            Ok(result) => result,
            Err(error) => {
                self.a1_compressor_status(format!("{error:#}"), true);
                return;
            }
        };
        let path = scope.clip.path.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = cancel.clone();
        let wake = ctx.clone();
        let (tx, reply) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("kadrs-a1-compressor-wav".into())
            .spawn(move || {
                let result = (|| {
                    let proof = prove_a1_compressor_source(&tools, &path, &token)?;
                    if source_out > proof.samples() {
                        bail!(
                            "Source OUT {source_out} после конца проверенного WAV: {} пар сэмплов.",
                            proof.samples()
                        );
                    }
                    Ok(proof)
                })();
                let _ = tx.send(result);
                wake.request_repaint();
            });
        match spawned {
            Ok(_) => {
                if let Some(draft) = &mut self.a1_compressor.draft {
                    draft.ready = None;
                    draft.notice = None;
                }
                self.a1_compressor.worker = Some(Worker {
                    fields,
                    settings,
                    scope,
                    cancel,
                    reply,
                    started: Instant::now(),
                });
            }
            Err(error) => {
                self.a1_compressor_status(format!("Не удалось начать проверку WAV: {error}"), true)
            }
        }
    }

    fn a1_compressor_apply(&mut self) {
        if self.a1_compressor_busy() || self.a1_compressor_blocked() {
            return;
        }
        let Some(draft) = &self.a1_compressor.draft else {
            return;
        };
        if !draft.scope.current(self) {
            return;
        }
        let Ok(settings) = draft.current_settings() else {
            return;
        };
        if !draft.can_apply(&settings) {
            return;
        }
        if settings.is_active() {
            let Some(ready) = &draft.ready else {
                return;
            };
            if let Err(error) = ready.proof.revalidate() {
                if let Some(draft) = &mut self.a1_compressor.draft {
                    draft.ready = None;
                }
                self.a1_compressor_status(format!("Компрессор не применён: {error:#}"), true);
                return;
            }
        }
        let active = settings.is_active();
        if self
            .mutate(move |cut| cut.set_a1_compressor(settings))
            .is_some()
        {
            self.a1_compressor_close();
            self.sync_edit();
            self.note(if active {
                "Компрессор применён. После обновления Program эффект слышен при воспроизведении."
            } else {
                "Параметры компрессора сохранены в обходе. Звук не обработан."
            });
        } else {
            self.a1_compressor_status(self.note.0.clone(), true);
        }
    }

    fn a1_compressor_clear(&mut self) {
        if self.a1_compressor_busy() || self.a1_compressor_blocked() {
            return;
        }
        let Some(draft) = &self.a1_compressor.draft else {
            return;
        };
        if !draft.scope.current(self) || draft.scope.saved.is_none() {
            return;
        }
        let id = draft.scope.clip.id;
        if self.mutate(|cut| cut.clear_a1_compressor(id)).is_some() {
            self.a1_compressor_close();
            self.sync_edit();
            self.note("Компрессор снят. Ctrl+Z отменяет действие.");
        } else {
            self.a1_compressor_status(self.note.0.clone(), true);
        }
    }
}

fn panel(
    ui: &mut egui::Ui,
    draft: &mut Session,
    work: Option<(bool, u64)>,
    clear_locked: bool,
    pending_cancel: Option<&AtomicBool>,
    chain: A1ChainState,
) -> Option<Action> {
    let mut action = None;
    let busy = work.is_some();
    ui.horizontal_wrapped(|ui| {
        ui.label(
            Rich::new("Компрессор A1")
                .strong()
                .size(22.0)
                .color(design::TEXT),
        );
        ui.label(
            Rich::new("СТЕРЕОСВЯЗЬ")
                .small()
                .strong()
                .color(design::MINT),
        );
    });
    ui.horizontal_wrapped(|ui| {
        ui.strong(format!(
            "Клип #{} · {}",
            draft.scope.clip.id,
            name(&draft.scope.clip.path)
        ));
        ui.weak(format!("{} пар сэмплов · 48 кГц", draft.visible_samples));
    });
    chain.show(ui, true);
    ui.weak("После Bell EQ: больший из пиков L/R задаёт общее ослабление обоих каналов. Выше порога действует заданный коэффициент (жёсткое колено), до громкости клипа.");
    ui.add_space(6.0);
    let mut edited = false;
    // Edits remain usable during a WAV probe. Even a differently spelled
    // equivalent number invalidates the old receipt for this draft.
    ui.add_enabled_ui(draft.eligibility.is_none(), |ui| {
        edited |= ui
            .checkbox(&mut draft.fields.enabled, "Включить компрессор")
            .changed();
        egui::Grid::new("kadrs.a1.compressor.settings")
            .num_columns(3)
            .striped(true)
            .spacing([12.0, 5.0])
            .show(ui, |ui| {
                for (label, field, range, limit) in [
                    ("Порог, дБFS", &mut draft.fields.threshold, "−60.00…0.00", 8),
                    ("Коэффициент", &mut draft.fields.ratio, "1:1…20:1", 10),
                    ("Атака, мс", &mut draft.fields.attack, "1–250", 4),
                    (
                        "Восстановление, мс",
                        &mut draft.fields.release,
                        "10–2000",
                        5,
                    ),
                ] {
                    ui.label(label);
                    edited |= a1_numeric_edit(ui, field, limit).changed();
                    ui.weak(range);
                    ui.end_row();
                }
            });
    });
    if edited {
        draft.ready = None;
        draft.notice = None;
        if let Some(cancel) = pending_cancel {
            cancel.store(true, Ordering::Release);
        }
    }

    ui.weak("Атака и восстановление — постоянные времени: за один такой интервал изменение приближается к цели примерно на 63%; до цели остаётся 1/e исходной разницы. Не лимитер, не измеритель уровня.");
    let settings = draft.current_settings();
    let ready_now = settings.as_ref().ok().and_then(|settings| {
        draft
            .ready
            .as_ref()
            .filter(|ready| ready.settings == *settings && ready.fields == draft.fields)
    });
    if let Some(reason) = &draft.eligibility {
        ui.label(
            Rich::new(format!("Настройка недоступна: {reason}"))
                .small()
                .color(C::LIGHT_RED),
        );
    } else if let Some((stopping, seconds)) = work {
        ui.horizontal(|ui| {
            ui.spinner();
            if stopping || edited {
                ui.weak("Останавливаем проверку…");
            } else {
                ui.label(format!("Проверяем PCM16 WAV и его границы… {seconds} с"));
            }
        });
    } else if let Err(error) = &settings {
        ui.label(Rich::new(format!("{error:#}")).small().color(C::LIGHT_RED));
    } else if let Some((notice, error)) = &draft.notice {
        ui.label(
            Rich::new(notice)
                .small()
                .color(if *error { C::LIGHT_RED } else { design::MINT }),
        );
    } else if settings
        .as_ref()
        .is_ok_and(|settings| !settings.is_active())
    {
        ui.weak("Обход: при 1:1 или выключенном компрессоре сигнал не обрабатывается. Проверка WAV не нужна.");
    } else if let Some(ready) = ready_now {
        ui.label(
            Rich::new(format!(
                "WAV проверен: PCM16, 48 кГц, стерео · {} пар в исходнике. Обрезка помещается.",
                ready.proof.samples()
            ))
            .small()
            .color(design::MINT),
        );
    } else {
        ui.weak("Активный компрессор требует проверки исходного WAV.");
    }

    ui.separator();
    ui.weak("Прослушайте Program после применения. Нет упреждения, компенсации громкости или ограничения конечных пиков.");
    A1ChainState::show_format(
        ui,
        chain.has_bell(),
        "Отдельный сохранённый компрессор: формат v46 или новее.",
    );
    ui.horizontal_wrapped(|ui| {
        let can_check = !busy
            && draft.eligibility.is_none()
            && settings.as_ref().is_ok_and(|settings| {
                settings.is_active() && draft.changed(settings) && ready_now.is_none()
            });
        if ui
            .add_enabled(can_check, egui::Button::new("Проверить WAV"))
            .on_hover_text(
                "Подтвердить настоящий PCM16/48 кГц/стерео и границы. Монтаж ещё не меняется.",
            )
            .clicked()
        {
            action = Some(Action::Check);
        }
        if ui
            .add_enabled(
                !busy
                    && settings
                        .as_ref()
                        .is_ok_and(|settings| draft.can_apply(settings)),
                egui::Button::new(Rich::new("Применить").strong().color(design::MINT))
                    .fill(design::MINT_DARK)
                    .stroke(Stroke::new(1.0_f32, design::MINT.gamma_multiply(0.65))),
            )
            .clicked()
        {
            action = Some(Action::Apply);
        }
        if draft.scope.saved.is_some()
            && ui
                .add_enabled(
                    !busy && !clear_locked,
                    egui::Button::new("Снять компрессор"),
                )
                .on_hover_text(
                    "Удалить настройки компрессора одним шагом Undo. Проверка WAV не нужна.",
                )
                .on_disabled_hover_text("Снимите блокировки A1 и дождитесь окончания проверки.")
                .clicked()
        {
            action = Some(Action::Clear);
        }
        if work.is_some_and(|(stopping, _)| !stopping)
            && !edited
            && ui.button("Отменить проверку").clicked()
        {
            action = Some(Action::Cancel);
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
    fn controls_parse_exact_quantized_settings_and_reject_ambiguous_units() {
        let mut fields = Fields::from_settings(&defaults(1, 400));
        assert_eq!(
            (
                fields.threshold.as_str(),
                fields.ratio.as_str(),
                fields.attack.as_str(),
                fields.release.as_str()
            ),
            ("-18.00", "4.000", "10", "100")
        );
        fields.threshold = "−24,25".into();
        fields.ratio = "2,375:1".into();
        fields.attack = "1".into();
        fields.release = "2000".into();
        let exact = fields.settings(1, 400).unwrap();
        assert_eq!(
            (
                exact.threshold_cdb,
                exact.ratio_milli,
                exact.attack_ms,
                exact.release_ms
            ),
            (-2425, 2375, 1, 2000)
        );
        for bad in [
            "1:2", "NaN", "4,5.0", "1e1", "4.0001", "4.0:1:1", "0.999", "20.001",
        ] {
            fields.ratio = bad.into();
            assert!(fields.settings(1, 400).is_err(), "{bad}");
        }
        fields.ratio = "4".into();
        fields.threshold = "-60.01".into();
        assert!(fields.settings(1, 400).is_err());
        assert_eq!(whole("10.0"), None);
        assert_eq!(whole("12e1"), None);
    }

    #[test]
    fn current_raw_spelling_is_distinct_and_bypass_does_not_require_wav() {
        let defaults = defaults(1, 4800);
        let clip = AudioClip {
            id: 1,
            path: "/source.wav".into(),
            source_duration_ms: 200,
            in_ms: 10,
            out_ms: 110,
            start_ms: 40,
            gain: 1.0,
            track: 0,
        };
        let raw = Fields::from_settings(&defaults);
        let mut draft = Session {
            scope: Scope {
                path: None,
                rev: 1,
                clip,
                saved: None,
                disk_settings: None,
                dirty: false,
            },
            visible_samples: 4800,
            fields: raw.clone(),
            eligibility: None,
            ready: None,
            notice: None,
        };
        assert!(
            draft.changed(&defaults),
            "a new default active compressor is an explicit candidate"
        );
        assert!(!draft.can_apply(&defaults), "active requires proof");
        draft.fields.ratio = "4,0:1".into();
        assert_eq!(draft.current_settings().unwrap(), defaults);
        assert_ne!(raw, draft.fields);
        draft.fields.ratio = "1,000:1".into();
        let bypass = draft.current_settings().unwrap();
        assert!(draft.can_apply(&bypass));
        draft.scope.saved = Some(bypass);
        assert!(!draft.can_apply(&bypass), "no duplicate history step");
        draft.fields.ratio = "4".into();
        draft.fields.enabled = false;
        assert!(draft.can_apply(&draft.current_settings().unwrap()));
    }
}
