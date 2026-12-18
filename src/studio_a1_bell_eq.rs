//! Exact parameter editor for the independent A1 Bell EQ.
use super::*;
use kadrs::{
    a1_bell_eq::A1BellEq,
    a1_bell_render::{prove_a1_bell_source, A1BellSourceWitness},
};

const PAIRS_PER_MS: u64 = 48;
const INITIAL: FieldsDefault = FieldsDefault {
    center: 1_000,
    q_milli: 1_000,
    gain_cdb: 0,
    enabled: true,
};

#[derive(Default)]
pub(super) struct A1BellEqUi {
    draft: Option<Session>,
    worker: Option<Worker>,
}
impl A1BellEqUi {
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
    saved: Option<A1BellEq>,
}
impl Scope {
    fn current(&self, app: &Studio) -> bool {
        self.path.as_deref().map(Path::as_os_str) == app.file.as_deref().map(Path::as_os_str)
            && app.rev == self.rev
            && app.choice == Some(Selection::Audio(self.clip.id))
            && app.cut.a1_bell_eq == self.saved
            && app.cut.audio.iter().any(|audio| {
                audio == &self.clip
                    && audio.gain.to_bits() == self.clip.gain.to_bits()
                    && audio.path.as_os_str() == self.clip.path.as_os_str()
            })
    }
}

struct FieldsDefault {
    center: u16,
    q_milli: u16,
    gain_cdb: i16,
    enabled: bool,
}

struct Fields {
    center: String,
    q: String,
    gain: String,
    enabled: bool,
}
impl Fields {
    fn from_settings(value: &A1BellEq) -> Self {
        Self {
            center: value.center_hz.to_string(),
            q: format_decimal(i64::from(value.q_milli), 3),
            gain: format_decimal(i64::from(value.gain_cdb), 2),
            enabled: value.enabled,
        }
    }

    fn settings(&self, id: u64, visible_samples: u64) -> Result<A1BellEq> {
        let center_hz = self.center.trim();
        let center_hz = if center_hz.bytes().all(|c| c.is_ascii_digit()) {
            center_hz.parse::<u16>().ok()
        } else {
            None
        }
        .context("Частота: введите целое число от 20 до 18 000 Гц.")?;
        let q_milli = fixed_decimal(&self.q, 3, false)
            .and_then(|value| u16::try_from(value).ok())
            .context("Q: введите число от 0.250 до 8.000 (до трёх знаков после запятой).")?;
        let gain_cdb = fixed_decimal(&self.gain, 2, true)
            .and_then(|value| i16::try_from(value).ok())
            .context(
                "Усиление: введите число от −12.00 до +12.00 дБ (до двух знаков после запятой).",
            )?;
        let value = A1BellEq {
            clip_id: id,
            visible_samples,
            center_hz,
            q_milli,
            gain_cdb,
            enabled: self.enabled,
        };
        value.validate()?;
        Ok(value)
    }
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
    settings: A1BellEq,
    proof: A1BellSourceWitness,
}
impl Session {
    fn current_settings(&self) -> Result<A1BellEq> {
        self.fields
            .settings(self.scope.clip.id, self.visible_samples)
    }

    fn changed(&self, settings: &A1BellEq) -> bool {
        if let Some(saved) = &self.scope.saved {
            saved != settings
        } else {
            settings.center_hz != INITIAL.center
                || settings.q_milli != INITIAL.q_milli
                || settings.gain_cdb != INITIAL.gain_cdb
                || settings.enabled != INITIAL.enabled
        }
    }

    fn can_apply(&self, settings: &A1BellEq) -> bool {
        self.eligibility.is_none()
            && self.changed(settings)
            && (!settings.is_active()
                || self
                    .ready
                    .as_ref()
                    .is_some_and(|ready| ready.settings == *settings))
    }
}

struct Worker {
    settings: A1BellEq,
    scope: Scope,
    cancel: Arc<AtomicBool>,
    reply: mpsc::Receiver<Result<A1BellSourceWitness>>,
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

/// Authored effect states on one selected clip, not a live signal or track meter.
#[derive(Clone, Copy)]
pub(super) struct A1ChainState {
    bell: Option<bool>,
    compressor: Option<bool>,
}

impl A1ChainState {
    pub(super) fn read(cut: &Timeline, id: u64) -> Self {
        Self {
            bell: cut
                .a1_bell_eq
                .as_ref()
                .filter(|eq| eq.clip_id == id)
                .map(A1BellEq::is_active),
            compressor: cut
                .a1_compressor
                .as_ref()
                .filter(|effect| effect.clip_id == id)
                .map(|effect| effect.is_active()),
        }
    }

    pub(super) fn has_bell(self) -> bool {
        self.bell.is_some()
    }
    pub(super) fn has_compressor(self) -> bool {
        self.compressor.is_some()
    }

    pub(super) fn show(self, ui: &mut egui::Ui, in_panel: bool) {
        ui.horizontal_wrapped(|ui| {
            if in_panel {
                ui.weak("В монтаже:");
            }
            ui.label(Rich::new("Bell EQ, затем компрессор").small().strong().color(design::MINT));
            ui.label(Rich::new(format!(
                "Bell EQ: {} · компрессор: {}",
                stage_label(self.bell),
                stage_label(self.compressor),
            )).small());
        }).response.on_hover_text("Фиксированный порядок: Bell EQ, компрессор, громкость клипа, затем микс Program. Показаны настройки этого клипа, а не уровень звука.");
    }

    pub(super) fn show_format(ui: &mut egui::Ui, has_other: bool, single_version: &'static str) {
        ui.weak(if has_other {
            "Если оба эффекта сохранены на одном клипе, нужен формат v47 или новее, даже при обходе."
        } else {
            single_version
        });
    }
}

fn stage_label(state: Option<bool>) -> &'static str {
    match state {
        None => "нет",
        Some(true) => "активен",
        Some(false) => "обход",
    }
}

pub(super) fn a1_numeric_edit(
    ui: &mut egui::Ui,
    text: &mut String,
    limit: usize,
) -> egui::Response {
    // Grid can offer a narrow old column on its sizing pass. Reserve an exact
    // child slot and also set the widget floor; desired_width alone is a hint.
    let size = egui::vec2(108.0, ui.spacing().interact_size.y);
    ui.add_sized(
        size,
        egui::TextEdit::singleline(text)
            .font(egui::TextStyle::Monospace)
            .min_size(size)
            .char_limit(limit),
    )
}

pub(super) fn a1_bell_eq_trigger(ui: &mut egui::Ui, cut: &Timeline, id: u64) -> bool {
    if !cut
        .audio
        .iter()
        .any(|clip| clip.id == id && clip.track == 0)
    {
        return false;
    }
    let own = cut.a1_bell_eq.as_ref().filter(|eq| eq.clip_id == id);
    let other = cut.a1_bell_eq.as_ref().filter(|eq| eq.clip_id != id);
    let mut refusal = if cut.track_locks.is_edit_locked(EditLane::Audio(0))
        || cut.track_locks.is_sync_locked(0)
    {
        Some("A1 защищена. Сначала снимите блокировку редактирования и SYNC.".to_owned())
    } else if cut.detached_audio.contains_key(&id) {
        Some("Нужен независимый клип A1, не отделённый звук V1.".to_owned())
    } else {
        other.map(|eq| format!("Сначала снимите Bell EQ с клипа #{}.", eq.clip_id))
    };
    if own.is_none()
        && !cut
            .audio_tracks
            .iter()
            .any(|track| track.id == 0 && track.enabled)
    {
        refusal
            .get_or_insert_with(|| "A1 выключена; включите дорожку перед настройкой.".to_owned());
    }
    A1ChainState::read(cut, id).show(ui, false);
    ui.add_enabled(refusal.is_none(), egui::Button::new("Bell EQ A1…"))
        .on_hover_text("Одна колоколообразная полоса на выбранном клипе A1.")
        .on_disabled_hover_text(refusal.unwrap_or_default())
        .clicked()
}

impl Studio {
    pub(super) fn a1_bell_eq_open(&mut self, ctx: &egui::Context, id: u64) {
        if self.a1_bell_eq.is_open()
            || self.a1_bell_eq_busy()
            || self.a1_bell_eq_blocked()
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
        let old = self.cut.a1_bell_eq.clone();
        if old.as_ref().is_some_and(|settings| settings.clip_id != id) {
            return;
        }
        let (visible_samples, eligibility) = match self.cut.a1_bell_target_samples(id) {
            Ok(samples) => (samples, None),
            Err(error) => {
                let Some(saved) = old.as_ref() else {
                    self.err(format!("Bell EQ недоступен: {error:#}"));
                    return;
                };
                (saved.visible_samples, Some(format!("{error:#}")))
            }
        };
        let value = old.clone().unwrap_or(A1BellEq {
            clip_id: id,
            visible_samples,
            center_hz: INITIAL.center,
            q_milli: INITIAL.q_milli,
            gain_cdb: INITIAL.gain_cdb,
            enabled: INITIAL.enabled,
        });
        self.stop();
        self.a1_bell_eq.draft = Some(Session {
            scope: Scope {
                path: self.file.clone(),
                rev: self.rev,
                clip,
                saved: old,
            },
            visible_samples,
            fields: Fields::from_settings(&value),
            eligibility,
            ready: None,
            notice: None,
        });
        ctx.request_repaint();
    }

    pub(super) fn a1_bell_eq_busy(&self) -> bool {
        self.a1_bell_eq.worker.is_some()
    }

    pub(super) fn a1_bell_eq_close(&mut self) {
        self.a1_bell_eq.cancel_worker();
        self.a1_bell_eq.draft = None;
    }

    fn a1_bell_eq_blocked(&self) -> bool {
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

    pub(super) fn a1_bell_eq_tick(&mut self, ctx: &egui::Context) {
        if self.a1_bell_eq_blocked() || ctx.input(|input| input.viewport().close_requested()) {
            self.a1_bell_eq_close();
        } else if self
            .a1_bell_eq
            .draft
            .as_ref()
            .is_some_and(|draft| !draft.scope.current(self))
        {
            self.a1_bell_eq_close();
            self.note("Выбор или монтаж изменился. Черновик Bell EQ закрыт без применения.");
        }
        let Some(worker) = &self.a1_bell_eq.worker else {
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
            .a1_bell_eq
            .worker
            .take()
            .expect("pending Bell EQ proof");
        if worker.cancel.load(Ordering::Acquire)
            || self.a1_bell_eq_blocked()
            || !worker.scope.current(self)
        {
            return;
        }
        let Some(draft) = self.a1_bell_eq.draft.as_mut() else {
            return;
        };
        if !draft
            .current_settings()
            .is_ok_and(|now| now == worker.settings)
        {
            return;
        }
        match result {
            Ok(proof) => {
                draft.ready = Some(Ready {
                    settings: worker.settings.clone(),
                    proof,
                });
                draft.notice = None;
            }
            Err(error) => draft.notice = Some((format!("Bell EQ не проверен: {error:#}"), true)),
        }
        ctx.request_repaint();
    }

    pub(super) fn a1_bell_eq_window(&mut self, ctx: &egui::Context) {
        if self.a1_bell_eq_blocked()
            || self
                .a1_bell_eq
                .draft
                .as_ref()
                .is_some_and(|draft| !draft.scope.current(self))
        {
            self.a1_bell_eq_close();
            return;
        }
        let clear_locked = self.cut.track_locks.is_edit_locked(EditLane::Audio(0))
            || self.cut.track_locks.is_sync_locked(0);
        let busy = self.a1_bell_eq.worker.as_ref().map(|work| {
            (
                work.cancel.load(Ordering::Acquire),
                work.started.elapsed().as_secs(),
            )
        });
        let Some(draft) = &mut self.a1_bell_eq.draft else {
            return;
        };
        let chain = A1ChainState::read(&self.cut, draft.scope.clip.id);
        let width = (ctx.screen_rect().width() - 48.0).clamp(300.0, 555.0);
        let response = egui::Modal::new(egui::Id::new("kadrs.a1.bell.eq.v68"))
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
                panel(ui, draft, busy, clear_locked, chain)
            });
        if let Some(action) = response
            .should_close()
            .then_some(Action::Close)
            .or(response.inner)
        {
            match action {
                Action::Close => self.a1_bell_eq_close(),
                Action::Cancel => {
                    self.a1_bell_eq.cancel_worker();
                    self.a1_bell_eq_status("Проверка отменена. Проект не изменён.", false);
                }
                Action::Check => self.a1_bell_eq_check(ctx),
                Action::Apply => self.a1_bell_eq_apply(),
                Action::Clear => self.a1_bell_eq_clear(),
            }
            ctx.request_repaint();
        }
    }

    fn a1_bell_eq_status(&mut self, message: impl Into<String>, error: bool) {
        if let Some(draft) = &mut self.a1_bell_eq.draft {
            draft.notice = Some((message.into(), error));
        }
    }

    fn a1_bell_eq_check(&mut self, ctx: &egui::Context) {
        if self.a1_bell_eq_busy() || self.a1_bell_eq_blocked() {
            return;
        }
        let Some(draft) = &self.a1_bell_eq.draft else {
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
        let work = (|| {
            let samples = self.cut.a1_bell_target_samples(settings.clip_id)?;
            if samples != settings.visible_samples {
                bail!("Диапазон клипа изменился. Откройте Bell EQ заново.");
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
                self.a1_bell_eq_status(format!("{error:#}"), true);
                return;
            }
        };
        let path = scope.clip.path.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = cancel.clone();
        let wake = ctx.clone();
        let (tx, reply) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("kadrs-a1-bell-wav".into())
            .spawn(move || {
                let result = (|| {
                    let proof = prove_a1_bell_source(&tools, &path, &token)?;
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
                if let Some(draft) = &mut self.a1_bell_eq.draft {
                    draft.ready = None;
                    draft.notice = None;
                }
                self.a1_bell_eq.worker = Some(Worker {
                    settings,
                    scope,
                    cancel,
                    reply,
                    started: Instant::now(),
                });
            }
            Err(error) => {
                self.a1_bell_eq_status(format!("Не удалось начать проверку WAV: {error}"), true)
            }
        }
    }

    fn a1_bell_eq_apply(&mut self) {
        if self.a1_bell_eq_busy() || self.a1_bell_eq_blocked() {
            return;
        }
        let Some(draft) = &self.a1_bell_eq.draft else {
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
                if let Some(draft) = &mut self.a1_bell_eq.draft {
                    draft.ready = None;
                }
                self.a1_bell_eq_status(format!("Bell EQ не применён: {error:#}"), true);
                return;
            }
        }
        let active = settings.is_active();
        if self
            .mutate(move |cut| cut.set_a1_bell_eq(settings))
            .is_some()
        {
            self.a1_bell_eq_close();
            self.sync_edit();
            self.note(if active {
                "Bell EQ применён. После обновления Program эффект слышен при воспроизведении."
            } else {
                "Параметры Bell EQ сохранены в обходе. Звук не обработан."
            });
        } else {
            self.a1_bell_eq_status(self.note.0.clone(), true);
        }
    }

    fn a1_bell_eq_clear(&mut self) {
        if self.a1_bell_eq_busy() || self.a1_bell_eq_blocked() {
            return;
        }
        let Some(draft) = &self.a1_bell_eq.draft else {
            return;
        };
        if !draft.scope.current(self) || draft.scope.saved.is_none() {
            return;
        }
        let id = draft.scope.clip.id;
        if self.mutate(|cut| cut.clear_a1_bell_eq(id)).is_some() {
            self.a1_bell_eq_close();
            self.sync_edit();
            self.note("Bell EQ снят. Ctrl+Z отменяет действие.");
        } else {
            self.a1_bell_eq_status(self.note.0.clone(), true);
        }
    }
}

fn panel(
    ui: &mut egui::Ui,
    draft: &mut Session,
    work: Option<(bool, u64)>,
    clear_locked: bool,
    chain: A1ChainState,
) -> Option<Action> {
    let mut action = None;
    let busy = work.is_some();
    ui.horizontal_wrapped(|ui| {
        ui.label(
            Rich::new("Bell EQ A1")
                .strong()
                .size(22.0)
                .color(design::TEXT),
        );
        ui.label(
            Rich::new("ОДНА ПОЛОСА")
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
    ui.weak("Одна колоколообразная полоса для обоих каналов. Стоит перед компрессором; длительность и другие дорожки не меняются.");
    ui.add_space(6.0);
    let mut edited = false;
    ui.add_enabled_ui(!busy && draft.eligibility.is_none(), |ui| {
        edited |= ui
            .checkbox(&mut draft.fields.enabled, "Включить Bell EQ")
            .changed();
        egui::Grid::new("kadrs.a1.bell.settings")
            .num_columns(3)
            .striped(true)
            .spacing([12.0, 5.0])
            .show(ui, |ui| {
                ui.label("Частота, Гц");
                edited |= a1_numeric_edit(ui, &mut draft.fields.center, 5).changed();
                ui.weak("20–18 000 Гц");
                ui.end_row();

                ui.label("Q");
                edited |= a1_numeric_edit(ui, &mut draft.fields.q, 6).changed();
                ui.weak("0.250–8.000");
                ui.end_row();

                ui.label("Усиление, дБ");
                edited |= a1_numeric_edit(ui, &mut draft.fields.gain, 7).changed();
                ui.weak("−12.00…+12.00 дБ");
                ui.end_row();
            });
    });
    if edited {
        draft.ready = None;
        draft.notice = None;
    }
    let settings = draft.current_settings();
    ui.weak(
        "Меньше Q — шире полоса. Положительное усиление может повысить пики; ограничителя нет.",
    );

    if let Some(reason) = &draft.eligibility {
        ui.label(
            Rich::new(format!("Настройка недоступна: {reason}"))
                .small()
                .color(C::LIGHT_RED),
        );
    } else if let Some((stopping, seconds)) = work {
        ui.horizontal(|ui| {
            ui.spinner();
            if stopping {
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
        ui.label(
            Rich::new("Обход: при 0 дБ или выключенной полосе звук не обрабатывается.")
                .small()
                .color(design::MINT),
        );
    } else if let Some(ready) = &draft.ready {
        ui.label(
            Rich::new(format!(
                "WAV проверен: PCM16, 48 кГц, стерео · {} пар в исходнике. Обрезка помещается.",
                ready.proof.samples()
            ))
            .small()
            .color(design::MINT),
        );
    } else {
        ui.weak("Для активной полосы проверьте исходный WAV. Для обхода и снятия отдельная проверка WAV не нужна.");
    }

    ui.separator();
    ui.weak("Изменение параметров, не спектр. Прослушайте обновлённый Program после применения.");
    A1ChainState::show_format(
        ui,
        chain.has_compressor(),
        "Отдельная сохранённая полоса: формат v43 или новее.",
    );
    ui.horizontal_wrapped(|ui| {
        let can_check = !busy && draft.eligibility.is_none() && settings.as_ref().is_ok_and(|settings|
            settings.is_active() && draft.changed(settings) && !draft.can_apply(settings));
        if ui.add_enabled(can_check, egui::Button::new("Проверить WAV"))
            .on_hover_text("Подтвердить реальный PCM16/48 кГц/стерео и точную длину. Это ещё не меняет монтаж.")
            .clicked()
        {
            action = Some(Action::Check);
        }
        if ui.add_enabled(
            !busy && settings.as_ref().is_ok_and(|settings| draft.can_apply(settings)),
            egui::Button::new(Rich::new("Применить").strong().color(design::MINT))
                .fill(design::MINT_DARK).stroke(Stroke::new(1.0_f32, design::MINT.gamma_multiply(0.65))),
        ).clicked() {
            action = Some(Action::Apply);
        }
        if draft.scope.saved.is_some() && ui.add_enabled(!busy && !clear_locked, egui::Button::new("Снять Bell EQ"))
            .on_hover_text("Удалить сохранённые параметры. Если WAV недоступен, снятие всё равно возможно.")
            .on_disabled_hover_text("Сначала снимите блокировки A1 и дождитесь окончания проверки.")
            .clicked()
        {
            action = Some(Action::Clear);
        }
        if work.is_some_and(|(stopping, _)| !stopping) && ui.button("Отменить проверку").clicked() {
            action = Some(Action::Cancel);
        }
        if ui.button("Отмена").clicked() { action = Some(Action::Close); }
    });
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_grid_keeps_full_exact_values_inside_sized_fields_and_clip() {
        let ctx = egui::Context::default();
        let mut first = true;
        for focused in [false, true, false] {
            let mut fields = ["−60.00", "20.000:1", "−12.00", "18000", "8.000"].map(str::to_owned);
            let mut rects = Vec::new();
            let full = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1536.0, 864.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::Area::new(egui::Id::new("a1 numeric width test"))
                        .fixed_pos(egui::pos2(500.0, 300.0))
                        .show(ctx, |ui| {
                            ui.set_width(300.0);
                            egui::Grid::new("exact A1 controls")
                                .num_columns(3)
                                .spacing([12.0, 5.0])
                                .show(ui, |ui| {
                                    for (n, field) in fields.iter_mut().enumerate() {
                                        ui.label("Значение");
                                        let response = a1_numeric_edit(ui, field, 10);
                                        if n == 1 {
                                            if focused {
                                                response.request_focus();
                                            } else {
                                                response.surrender_focus();
                                            }
                                        }
                                        rects.push(response.rect);
                                        ui.weak("Точно");
                                        ui.end_row();
                                    }
                                });
                        });
                },
            );
            // Response is the inner edit rect: 108 pt minus 8 pt horizontal frame margins.
            assert!(
                rects.iter().all(|rect| rect.width() >= 99.99),
                "real cell geometry: {rects:?}"
            );
            if std::mem::take(&mut first) {
                // egui sizes a fresh Area in a hidden pass before painting.
                continue;
            }
            for (field, control_rect) in fields.iter().zip(rects) {
                let (drawn, clip) = full
                    .shapes
                    .iter()
                    .find_map(|item| match &item.shape {
                        egui::Shape::Text(glyphs) if glyphs.galley.text() == field => {
                            Some((glyphs.visual_bounding_rect(), item.clip_rect))
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("no painted text for {field}"));
                assert!(
                    control_rect.contains_rect(drawn),
                    "{field} falls outside its input"
                );
                assert!(
                    clip.contains_rect(drawn),
                    "{field} clipped: {clip:?} versus {drawn:?}"
                );
            }
        }
    }

    #[test]
    fn decimal_input_is_exact_with_russian_or_english_separator() {
        assert_eq!(fixed_decimal("1,375", 3, false), Some(1375));
        assert_eq!(fixed_decimal(".250", 3, false), Some(250));
        assert_eq!(fixed_decimal("−12.00", 2, true), Some(-1200));
        assert_eq!(fixed_decimal("+7,09", 2, true), Some(709));
        assert_eq!(fixed_decimal("0", 2, true), Some(0));
        assert_eq!(format_decimal(-7, 2), "-0.07");
        assert_eq!(format_decimal(250, 3), "0.250");
        for invalid in ["-", "", ".", "1.", "01,23.4", "2e1", "1.5001", " 12;00 "] {
            assert_eq!(fixed_decimal(invalid, 3, true), None, "{invalid}");
        }
        assert_eq!(fixed_decimal("-1.000", 3, false), None);
        assert_eq!(fixed_decimal("9223372036854776", 3, false), None);
    }

    #[test]
    fn untouched_defaults_and_active_unverified_draft_cannot_apply() {
        let clip = AudioClip {
            id: 42,
            path: "/source.wav".into(),
            in_ms: 20,
            out_ms: 120,
            start_ms: 10,
            source_duration_ms: 160,
            gain: 1.0,
            track: 0,
        };
        let seed = A1BellEq {
            clip_id: 42,
            visible_samples: 4800,
            center_hz: INITIAL.center,
            q_milli: INITIAL.q_milli,
            gain_cdb: INITIAL.gain_cdb,
            enabled: INITIAL.enabled,
        };
        let mut draft = Session {
            scope: Scope {
                path: None,
                rev: 1,
                clip,
                saved: None,
            },
            visible_samples: 4800,
            fields: Fields::from_settings(&seed),
            eligibility: None,
            ready: None,
            notice: None,
        };
        assert!(!draft.can_apply(&draft.current_settings().unwrap()));
        draft.fields.center = "18000".into();
        let bypass = draft.current_settings().unwrap();
        assert_eq!(bypass.center_hz, 18000);
        assert!(draft.can_apply(&bypass));
        draft.fields.gain = "12".into();
        assert!(
            !draft.can_apply(&draft.current_settings().unwrap()),
            "active draft needs WAV evidence"
        );
        draft.fields.enabled = false;
        assert!(
            draft.can_apply(&draft.current_settings().unwrap()),
            "bypass does not require media proof"
        );
        draft.fields.gain = "12.01".into();
        assert!(
            draft.current_settings().is_err(),
            "do not clamp or round author input"
        );
    }
}
