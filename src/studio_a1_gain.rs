//! Local point editor for the one independent A1 gain envelope.
use super::*;
use kadrs::{
    a1_gain_envelope::{
        A1GainEnvelope, A1GainKey, A1_GAIN_UNITY_PERMILLE, MAX_A1_GAIN_KEYS, MAX_A1_GAIN_PERMILLE,
    },
    a1_gain_render::{prove_a1_gain_source, A1GainSourceWitness},
};

const SAMPLES_PER_MS: u64 = 48;

#[derive(Default)]
pub(super) struct A1GainUi {
    draft: Option<EnvelopeDraft>,
    probe: Option<Probe>,
}
impl A1GainUi {
    pub(super) fn is_open(&self) -> bool {
        self.draft.is_some()
    }

    fn cancel_probe(&self) {
        if let Some(probe) = &self.probe {
            probe.cancel.store(true, Ordering::Release);
        }
    }
}

#[derive(Clone)]
struct Scope {
    file: Option<PathBuf>,
    rev: u64,
    clip: AudioClip,
    installed: Option<A1GainEnvelope>,
}
impl Scope {
    fn capture(app: &Studio, clip: AudioClip) -> Self {
        Self {
            file: app.file.clone(),
            rev: app.rev,
            clip,
            installed: app.cut.a1_gain_envelope.clone(),
        }
    }

    fn current(&self, app: &Studio) -> bool {
        app.file == self.file
            && app.rev == self.rev
            && app.choice == Some(Selection::Audio(self.clip.id))
            && app.cut.a1_gain_envelope == self.installed
            && app
                .cut
                .audio
                .iter()
                .any(|clip| clip == &self.clip && clip.gain.to_bits() == self.clip.gain.to_bits())
    }
}

struct Probe {
    scope: Scope,
    envelope: A1GainEnvelope,
    started: Instant,
    cancel: Arc<AtomicBool>,
    reply: mpsc::Receiver<Result<A1GainSourceWitness>>,
}
impl Drop for Probe {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

struct Row {
    ui_id: u64,
    sample: String,
    gain: String,
}
impl Row {
    fn new(ui_id: u64, key: A1GainKey) -> Self {
        Self {
            ui_id,
            sample: key.sample.to_string(),
            gain: key.gain_permille.to_string(),
        }
    }
}

struct EnvelopeDraft {
    scope: Scope,
    visible_samples: u64,
    rows: Vec<Row>,
    next_ui_id: u64,
    status: Option<(String, bool)>,
}

impl EnvelopeDraft {
    fn new(scope: Scope, visible_samples: u64) -> Self {
        let rows: Vec<_> = if let Some(saved) = &scope.installed {
            saved
                .keys
                .iter()
                .enumerate()
                .map(|(i, key)| {
                    Row::new(
                        i as u64,
                        A1GainKey {
                            sample: key.sample,
                            gain_permille: key.gain_permille,
                        },
                    )
                })
                .collect()
        } else {
            [0, visible_samples - 1]
                .into_iter()
                .enumerate()
                .map(|(i, sample)| {
                    Row::new(
                        i as u64,
                        A1GainKey {
                            sample,
                            gain_permille: A1_GAIN_UNITY_PERMILLE,
                        },
                    )
                })
                .collect()
        };
        Self {
            next_ui_id: rows.len() as u64,
            rows,
            scope,
            visible_samples,
            status: None,
        }
    }

    fn envelope(&self) -> Result<A1GainEnvelope> {
        parse_rows(self.scope.clip.id, self.visible_samples, &self.rows)
    }

    fn dirty(&self, desired: &A1GainEnvelope) -> bool {
        self.scope.installed.as_ref() != Some(desired)
    }

    fn add_key(&mut self) {
        let Ok(curve) = self.envelope() else {
            return;
        };
        let Some((i, key)) = midpoint_key(&curve) else {
            return;
        };
        self.rows.insert(i, Row::new(self.next_ui_id, key));
        self.next_ui_id = self.next_ui_id.saturating_add(1);
        self.status = None;
    }

    fn unchanged_request(&self, probe: &Probe) -> bool {
        self.envelope().is_ok_and(|want| want == probe.envelope)
    }
}

fn parse_rows(id: u64, visible: u64, rows: &[Row]) -> Result<A1GainEnvelope> {
    if !(2..=MAX_A1_GAIN_KEYS).contains(&rows.len()) {
        bail!("Нужно от 2 до {MAX_A1_GAIN_KEYS} ключей");
    }
    let mut keys = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let sample = parse_decimal(&row.sample)
            .with_context(|| format!("Ключ {}: введите целый номер сэмпла", i + 1))?;
        let gain_permille = parse_decimal(&row.gain)
            .filter(|value| *value <= u64::from(MAX_A1_GAIN_PERMILLE))
            .with_context(|| format!("Ключ {}: усиление должно быть целым числом 0–2000", i + 1))?
            as u16;
        keys.push(A1GainKey {
            sample,
            gain_permille,
        });
    }
    let curve = A1GainEnvelope {
        clip_id: id,
        visible_samples: visible,
        keys,
    };
    curve.validate()?;
    Ok(curve)
}

fn parse_decimal(value: &str) -> Option<u64> {
    (value.len() <= 20 && !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
        .then(|| value.parse().ok())
        .flatten()
}

fn midpoint_key(curve: &A1GainEnvelope) -> Option<(usize, A1GainKey)> {
    if curve.keys.len() >= MAX_A1_GAIN_KEYS {
        return None;
    }
    // Choose the largest interval; ties use the earlier one.
    let (i, bounds, gap) = curve
        .keys
        .windows(2)
        .enumerate()
        .filter_map(|(i, bounds)| {
            let gap = bounds[1].sample.checked_sub(bounds[0].sample)?;
            (gap >= 2).then_some((i, bounds, gap))
        })
        .max_by_key(|(i, _, gap)| (*gap, std::cmp::Reverse(*i)))?;
    let sample = bounds[0].sample + gap / 2;
    Some((
        i + 1,
        A1GainKey {
            sample,
            gain_permille: (curve.gain_at(sample)? * f64::from(A1_GAIN_UNITY_PERMILLE)).round()
                as u16,
        },
    ))
}

#[derive(Clone, Copy)]
enum Action {
    Close,
    CancelProbe,
    Clear,
    Apply,
}

pub(super) fn a1_gain_trigger(ui: &mut egui::Ui, cut: &Timeline, id: u64) -> bool {
    if !cut
        .audio
        .iter()
        .any(|clip| clip.id == id && clip.track == 0)
    {
        return false;
    }
    let other = cut
        .a1_gain_envelope
        .as_ref()
        .filter(|env| env.clip_id != id);
    let refusal = if cut.track_locks.is_edit_locked(EditLane::Audio(0)) {
        Some("A1 защищена: сначала снимите запрет редактирования.".to_owned())
    } else if cut.detached_audio.contains_key(&id) {
        Some("Огибающая доступна только для независимого аудиоклипа A1.".to_owned())
    } else {
        other.map(|env| format!("Сначала снимите огибающую с клипа #{}.", env.clip_id))
    };
    let installed = cut
        .a1_gain_envelope
        .as_ref()
        .is_some_and(|env| env.clip_id == id);
    if installed {
        ui.label(
            Rich::new("Огибающая A1 сохранена")
                .color(design::MINT)
                .small(),
        );
    }
    ui.add_enabled(refusal.is_none(), egui::Button::new("Огибающая A1…"))
        .on_hover_text(
            "Точные ключи усиления выбранного A1. Правка в проекте только после «Применить».",
        )
        .on_disabled_hover_text(refusal.unwrap_or_default())
        .clicked()
}

impl Studio {
    pub(super) fn a1_gain_open(&mut self, ctx: &egui::Context, id: u64) {
        if self.a1_gain.is_open()
            || self.a1_gain_busy()
            || self.a1_gain_blocked()
            || self.choice != Some(Selection::Audio(id))
        {
            return;
        }
        if self.cut.track_locks.is_edit_locked(EditLane::Audio(0)) {
            self.err("A1 защищена от редактирования.");
            return;
        }
        if let Some(other) = self
            .cut
            .a1_gain_envelope
            .as_ref()
            .filter(|env| env.clip_id != id)
        {
            self.err(format!(
                "Сначала снимите огибающую с клипа #{}.",
                other.clip_id
            ));
            return;
        }
        let Some(clip) = self.cut.audio.iter().find(|clip| clip.id == id).cloned() else {
            return;
        };
        let length = match self.cut.a1_gain_target_samples(id) {
            Ok(length) => length,
            Err(error) => {
                // Clear must be reachable for a saved attachment even when
                // a fresh application could no longer be admitted.
                let Some(saved) = self
                    .cut
                    .a1_gain_envelope
                    .as_ref()
                    .filter(|env| env.clip_id == id)
                else {
                    self.err(format!("Огибающая недоступна: {error:#}"));
                    return;
                };
                saved.visible_samples
            }
        };
        self.stop();
        self.a1_gain.draft = Some(EnvelopeDraft::new(Scope::capture(self, clip), length));
        ctx.request_repaint();
    }

    pub(super) fn a1_gain_busy(&self) -> bool {
        self.a1_gain.probe.is_some()
    }

    pub(super) fn a1_gain_close(&mut self) {
        self.a1_gain.cancel_probe();
        self.a1_gain.draft = None;
    }

    fn a1_gain_blocked(&self) -> bool {
        self.closing
            || self.exiting
            || self.pending.is_some()
            || self.importing
            || self.recovery_blocks_editor()
            || self.progress.is_some()
            || self.branch_busy()
            || self.autocut_write_busy()
    }

    pub(super) fn a1_gain_tick(&mut self, ctx: &egui::Context) {
        let close_requested = ctx.input(|input| input.viewport().close_requested());
        if close_requested || self.a1_gain_blocked() {
            self.a1_gain_close();
        } else if self
            .a1_gain
            .draft
            .as_ref()
            .is_some_and(|draft| !draft.scope.current(self))
        {
            self.a1_gain_close();
            self.note("Выбор или монтаж изменился. Черновик огибающей закрыт без применения.");
        }
        if let Some(probe) = &self.a1_gain.probe {
            if probe.cancel.load(Ordering::Acquire) {
                self.a1_gain_poll(false);
            }
            if self.a1_gain_busy() {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
    }

    pub(super) fn a1_gain_window(&mut self, ctx: &egui::Context) {
        if self.a1_gain_blocked() {
            self.a1_gain_close();
            return;
        }
        if self
            .a1_gain
            .draft
            .as_ref()
            .is_some_and(|draft| !draft.scope.current(self))
        {
            self.a1_gain_close();
            return;
        }
        let busy = self.a1_gain.probe.as_ref().map(|probe| {
            (
                probe.cancel.load(Ordering::Acquire),
                probe.started.elapsed().as_secs(),
            )
        });
        let Some(draft) = self.a1_gain.draft.as_mut() else {
            return;
        };
        let width = (ctx.screen_rect().width() - 48.0).clamp(304.0, 596.0);
        let chart_h = if ctx.screen_rect().height() >= 720.0 {
            102.0
        } else {
            66.0
        };
        let response = egui::Modal::new(egui::Id::new("kadrs.a1-gain.v63"))
            .backdrop_color(C::from_black_alpha(157))
            .frame(
                egui::Frame::popup(&ctx.style())
                    .fill(design::PANEL)
                    .stroke(Stroke::new(1.0_f32, design::LINE))
                    .corner_radius(6_u8)
                    .inner_margin(16),
            )
            .show(ctx, |ui| {
                ui.set_width(width);
                envelope_panel(ui, draft, busy, chart_h)
            });
        // Native Close/Esc, the modal backdrop and Cancel win if the WAV
        // worker happens to reply in the same frame.
        if let Some(action) = response
            .should_close()
            .then_some(Action::Close)
            .or(response.inner)
        {
            match action {
                Action::Close => self.a1_gain_close(),
                Action::CancelProbe => {
                    self.a1_gain.cancel_probe();
                    self.a1_gain_status("Проверка отменена. Проект не изменён.", false);
                }
                Action::Clear => self.a1_gain_clear(),
                Action::Apply => self.a1_gain_start(ctx),
            }
            ctx.request_repaint();
        }
        self.a1_gain_poll(true);
    }

    fn a1_gain_status(&mut self, message: impl Into<String>, error: bool) {
        if let Some(draft) = &mut self.a1_gain.draft {
            draft.status = Some((message.into(), error));
        }
    }

    fn a1_gain_clear(&mut self) {
        if self.a1_gain_busy() || self.a1_gain_blocked() {
            return;
        }
        let Some(draft) = &self.a1_gain.draft else {
            return;
        };
        if !draft.scope.current(self) || draft.scope.installed.is_none() {
            return;
        }
        let id = draft.scope.clip.id;
        if self.mutate(|cut| cut.clear_a1_gain_envelope(id)).is_some() {
            self.a1_gain_close();
            self.sync_edit();
            self.note("Огибающая A1 снята. Ctrl+Z отменяет это действие.");
        } else {
            self.a1_gain_status(self.note.0.clone(), true);
        }
    }

    fn a1_gain_start(&mut self, ctx: &egui::Context) {
        if self.a1_gain_busy() || self.a1_gain_blocked() {
            return;
        }
        let Some(draft) = &self.a1_gain.draft else {
            return;
        };
        if !draft.scope.current(self) {
            self.a1_gain_close();
            return;
        }
        let envelope = match draft.envelope() {
            Ok(envelope) if draft.dirty(&envelope) => envelope,
            Ok(_) => return,
            Err(error) => {
                self.a1_gain_status(format!("{error:#}"), true);
                return;
            }
        };
        let scope = draft.scope.clone();
        let result = (|| {
            let length = self.cut.a1_gain_target_samples(scope.clip.id)?;
            if length != envelope.visible_samples {
                bail!("Точная длина клипа изменилась; откройте огибающую заново");
            }
            if self.cut.track_locks.is_edit_locked(EditLane::Audio(0)) {
                bail!("A1 защищена от редактирования");
            }
            let needed = scope
                .clip
                .out_ms
                .checked_mul(SAMPLES_PER_MS)
                .context("Граница Source OUT выходит за пределы счётчика сэмплов")?;
            Ok((self.tools()?, needed))
        })();
        let (tools, needed) = match result {
            Ok(value) => value,
            Err(error) => {
                self.a1_gain_status(format!("Огибающая не применена: {error:#}"), true);
                return;
            }
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let work_cancel = cancel.clone();
        let path = scope.clip.path.clone();
        let (send, reply) = mpsc::channel();
        let repaint = ctx.clone();
        match thread::Builder::new().name("kadrs-a1-gain-proof".into()).spawn(move || {
            let result = (|| {
                let witness = prove_a1_gain_source(&tools, &path, &work_cancel)?;
                if needed > witness.samples() {
                    bail!("Граница Source OUT ({needed} сэмплов) после конца проверенного WAV ({} сэмплов)", witness.samples());
                }
                Ok(witness)
            })();
            let _ = send.send(result);
            repaint.request_repaint();
        }) {
            Ok(_) => {
                self.a1_gain_status("", false);
                self.a1_gain.probe = Some(Probe { scope, envelope, started: Instant::now(), cancel, reply });
            }
            Err(error) => self.a1_gain_status(format!("Не удалось запустить проверку WAV: {error}"), true),
        }
    }

    fn a1_gain_poll(&mut self, may_apply: bool) {
        let Some(probe) = self.a1_gain.probe.as_ref() else {
            return;
        };
        let result = match probe.reply.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Проверка WAV завершилась без ответа"))
            }
        };
        let probe = self
            .a1_gain
            .probe
            .take()
            .expect("pending A1 WAV verification");
        if !may_apply
            || probe.cancel.load(Ordering::Acquire)
            || self.a1_gain_blocked()
            || !probe.scope.current(self)
            || !self
                .a1_gain
                .draft
                .as_ref()
                .is_some_and(|draft| draft.unchanged_request(&probe))
        {
            return;
        }
        let result = result.and_then(|witness| witness.revalidate());
        if let Err(error) = result {
            self.a1_gain_status(format!("Огибающая не применена: {error:#}"), true);
            return;
        }
        let target = probe.envelope.clone();
        if self
            .mutate(move |cut| cut.set_a1_gain_envelope(target))
            .is_some()
        {
            self.a1_gain_close();
            self.sync_edit();
            self.note("Огибающая A1 применена. Program обновляется; Ctrl+Z отменяет правку.");
        } else {
            self.a1_gain_status(self.note.0.clone(), true);
        }
    }
}

fn envelope_panel(
    ui: &mut egui::Ui,
    draft: &mut EnvelopeDraft,
    busy: Option<(bool, u64)>,
    chart_h: f32,
) -> Option<Action> {
    let mut action = None;
    let clip = &draft.scope.clip;
    ui.horizontal_wrapped(|ui| {
        ui.label(
            Rich::new("Огибающая A1")
                .strong()
                .size(22.0)
                .color(design::TEXT),
        );
        ui.label(
            Rich::new("48 000 СЭМПЛОВ/С")
                .small()
                .strong()
                .color(design::MINT),
        );
    });
    ui.horizontal_wrapped(|ui| {
        ui.strong(format!("Клип #{} · {}", clip.id, name(&clip.path)));
        ui.weak(format!(
            "{} сэмпл. · с {} мс в Program",
            draft.visible_samples, clip.start_ms
        ));
    });
    ui.label(Rich::new(
        "Ключи от начала обрезанного клипа. 1000‰ = ×1, 0‰ = тишина, 2000‰ = ×2. Один множитель для L/R, между ключами линейно.",
    ).small().color(design::MUTED));
    ui.add_space(5.0);
    let curve = draft.envelope().ok();
    let plot = curve.as_ref();
    draw_curve(ui, plot, draft.visible_samples, chart_h);
    ui.add_space(3.0);

    let count = draft.rows.len();
    let mut remove = None;
    let mut changed = false;
    let mut add = false;
    ui.add_enabled_ui(busy.is_none(), |ui| {
        egui::Grid::new("kadrs.a1.gain.keys")
            .num_columns(4)
            .striped(true)
            .spacing([10.0, 3.0])
            .show(ui, |ui| {
                ui.weak("Ключ");
                ui.strong("Сэмпл");
                ui.strong("Усиление, ‰");
                ui.label("");
                ui.end_row();
                for (i, row) in draft.rows.iter_mut().enumerate() {
                    {
                        let fixed = i == 0 || i + 1 == count;
                        ui.label(
                            Rich::new(format!("{:02}", i + 1)).monospace().color(design::MUTED),
                        );
                        if fixed {
                            ui.add_sized([95.0, 20.0], egui::Label::new(Rich::new(&row.sample).monospace()))
                                .on_hover_text(if i == 0 { "Первый ключ закреплён на сэмпле 0." } else { "Последний ключ закреплён на последнем видимом сэмпле." });
                        } else {
                            changed |= ui.add(egui::TextEdit::singleline(&mut row.sample)
                                .id(ui.make_persistent_id(("a1-key-sample", row.ui_id)))
                                .font(egui::TextStyle::Monospace)
                                .desired_width(95.0).char_limit(20)).changed();
                        }
                        changed |= ui.add(egui::TextEdit::singleline(&mut row.gain)
                            .id(ui.make_persistent_id(("a1-key-gain", row.ui_id)))
                            .font(egui::TextStyle::Monospace)
                            .desired_width(86.0).char_limit(4)).changed();
                        if fixed {
                            ui.weak("граница");
                        } else if ui.small_button("Удалить").on_hover_text(format!("Удалить ключ {}", i + 1)).clicked() {
                            remove = Some(i);
                        }
                    }
                    ui.end_row();
                }
            });
        ui.horizontal_wrapped(|ui| {
            add = ui.add_enabled(
                plot.and_then(midpoint_key).is_some(),
                egui::Button::new("Добавить ключ"),
            ).on_disabled_hover_text("До 8 ключей. Для добавления нужен свободный целый сэмпл между корректными ключами.").clicked();
            ui.weak(format!("{}/{} ключей", count, MAX_A1_GAIN_KEYS));
        });
    });
    if let Some(index) = remove {
        draft.rows.remove(index);
        changed = true;
    }
    if add {
        draft.add_key();
        changed = true;
    }
    if changed {
        draft.status = None;
    }
    let curve = draft.envelope();
    if let Some((canceling, seconds)) = busy {
        ui.horizontal(|ui| {
            ui.spinner();
            if canceling {
                ui.weak("Останавливаем проверку WAV…");
            } else {
                ui.label(format!(
                    "Проверяем WAV PCM16 · 48 кГц · stereo… {seconds} с"
                ));
            }
        });
    } else if let Err(error) = &curve {
        ui.label(Rich::new(format!("{error:#}")).small().color(C::LIGHT_RED));
    } else if let Some((status, error)) = &draft.status {
        ui.label(
            Rich::new(status)
                .small()
                .color(if *error { C::LIGHT_RED } else { design::MINT }),
        );
    } else if curve.as_ref().is_ok_and(|env| env.is_unity()) {
        ui.weak("Все ключи ×1: звук не меняется.");
    }
    ui.separator();
    ui.label(Rich::new(
        "Применение сначала проверяет реальный WAV и его обрезку. Результат слышен в обычном Program; здесь показана только кривая.",
    ).small().color(design::MUTED));
    ui.label(Rich::new(
        "Один независимый A1, PCM16/48 кГц/стерео, 24/60/120 FPS. Сохранённая огибающая требует формат проекта v38.",
    ).small().color(design::MUTED));
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                busy.is_none() && curve.as_ref().is_ok_and(|curve| draft.dirty(curve)),
                egui::Button::new(Rich::new("Применить").strong().color(design::MINT))
                    .fill(design::MINT_DARK)
                    .stroke(Stroke::new(1.0_f32, design::MINT.gamma_multiply(0.65))),
            )
            .clicked()
        {
            action = Some(Action::Apply);
        }
        if draft.scope.installed.is_some()
            && ui
                .add_enabled(busy.is_none(), egui::Button::new("Снять огибающую"))
                .on_hover_text(
                    "Сбросить сохранённую огибающую одним шагом. WAV для сброса не нужен.",
                )
                .clicked()
        {
            action = Some(Action::Clear);
        }
        if busy.is_some_and(|(canceling, _)| !canceling) && ui.button("Отменить проверку").clicked()
        {
            action = Some(Action::CancelProbe);
        }
        if ui.button("Отмена").clicked() {
            action = Some(Action::Close);
        }
    });
    action
}

fn plot_point(rect: Rect, sample: u64, gain: u16, last: u64) -> egui::Pos2 {
    let x = (sample as f64 / last.max(1) as f64).clamp(0.0, 1.0) as f32;
    let y = (f32::from(gain) / f32::from(MAX_A1_GAIN_PERMILLE)).clamp(0.0, 1.0);
    egui::pos2(
        rect.left() + x * rect.width(),
        rect.bottom() - y * rect.height(),
    )
}

fn draw_curve(ui: &mut egui::Ui, curve: Option<&A1GainEnvelope>, length: u64, chart_h: f32) {
    let (whole, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), chart_h + 19.0),
        Sense::hover(),
    );
    let chart = Rect::from_min_max(
        whole.left_top() + egui::vec2(43.0, 3.0),
        whole.right_bottom() - egui::vec2(8.0, 16.0),
    );
    let color = design::MUTED;
    let font = FontId::monospace(10.0);
    let p = ui.painter();
    p.rect_filled(chart, 2_u8, design::BACKGROUND);
    p.rect_stroke(
        chart,
        2_u8,
        Stroke::new(1.0_f32, design::LINE),
        egui::StrokeKind::Inside,
    );
    let last = length.saturating_sub(1);
    for gain in [0, A1_GAIN_UNITY_PERMILLE, MAX_A1_GAIN_PERMILLE] {
        let at = plot_point(chart, 0, gain, last);
        if gain == A1_GAIN_UNITY_PERMILLE {
            p.line_segment(
                [at, egui::pos2(chart.right(), at.y)],
                Stroke::new(1.0_f32, design::LINE),
            );
        }
        p.text(
            at - egui::vec2(5.0, 0.0),
            Align2::RIGHT_CENTER,
            gain.to_string(),
            font.clone(),
            color,
        );
    }
    p.text(
        chart.left_bottom() + egui::vec2(0.0, 4.0),
        Align2::LEFT_TOP,
        "0",
        font.clone(),
        color,
    );
    p.text(
        chart.right_bottom() + egui::vec2(0.0, 4.0),
        Align2::RIGHT_TOP,
        last.to_string(),
        font,
        color,
    );
    if let Some(curve) = curve {
        let points = curve
            .keys
            .iter()
            .map(|key| plot_point(chart, key.sample, key.gain_permille, last))
            .collect::<Vec<_>>();
        for pair in points.windows(2) {
            p.line_segment([pair[0], pair[1]], Stroke::new(1.5_f32, design::MINT));
        }
        for point in points {
            p.circle_filled(point, 2.8, design::MINT);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(sample: &str, gain: &str) -> Row {
        Row {
            ui_id: 0,
            sample: sample.into(),
            gain: gain.into(),
        }
    }

    #[test]
    fn exact_a1_rows_reject_duplicates_reordering_and_non_integer_gain() {
        let exact = [
            row("0", "0000"),
            row("108622", "1001"),
            row("108623", "2000"),
        ];
        let curve = parse_rows(3, 108624, &exact).unwrap();
        assert_eq!(curve.keys[1].sample, 108622);
        assert_eq!(curve.keys[1].gain_permille, 1001);
        for invalid in [
            [row("0", "0"), row("0", "2000"), row("108623", "1000")],
            [row("0", "0"), row("108624", "2000"), row("108623", "1000")],
            [row("0", "0"), row("20", "1.5"), row("108623", "1000")],
            [row("0", "0"), row("20", "2001"), row("108623", "1000")],
            [row("1", "0"), row("20", "2000"), row("108623", "1000")],
        ] {
            assert!(parse_rows(3, 108624, &invalid).is_err());
        }
    }

    #[test]
    fn add_key_splits_earliest_largest_interval_at_integer_sample() {
        let curve =
            parse_rows(2, 11, &[row("0", "0"), row("5", "1000"), row("10", "2000")]).unwrap();
        let (index, key) = midpoint_key(&curve).unwrap();
        assert_eq!(index, 1);
        assert_eq!((key.sample, key.gain_permille), (2, 400));
        let unity = parse_rows(2, 108624, &[row("0", "1000"), row("108623", "1000")]).unwrap();
        let (index, key) = midpoint_key(&unity).unwrap();
        assert_eq!((index, key.sample, key.gain_permille), (1, 54311, 1000));
        let gapless = parse_rows(2, 2, &[row("0", "1000"), row("1", "1000")]).unwrap();
        assert!(midpoint_key(&gapless).is_none());
    }

    #[test]
    fn graph_has_exact_zero_last_sample_and_unit_row() {
        let rect = Rect::from_min_max(egui::pos2(4.0, 1.0), egui::pos2(21.0, 11.0));
        assert_eq!(plot_point(rect, 0, 0, 108623), rect.left_bottom());
        assert_eq!(plot_point(rect, 108623, 2000, 108623), rect.right_top());
        assert_eq!(plot_point(rect, 1, 1000, 2).y, rect.center().y);
    }
}
