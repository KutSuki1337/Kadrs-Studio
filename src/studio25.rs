//! Exact V1 edit proposals. A detached plan is never the live timeline. All
//! original-media proofs finish before the single, explicit undoable commit.
use super::*;
use anyhow::ensure;
use kadrs::{
    foundation::clock::FrameRate,
    native_v1::supports_native_rate,
    precision_clock::grid,
    precision_edit::{plan, plan_native, Operation, PrecisionPlan},
    precision_probe::verify_media_cached,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::sync::atomic::AtomicUsize;
use std::time::SystemTime;

const MODAL: &str = "kadrs.precision.v25";

#[derive(Default)]
pub(super) struct PrecisionUi {
    edit: Option<Session>,
    work: Option<Work>,
}
impl PrecisionUi {
    pub(super) fn is_open(&self) -> bool {
        self.edit.is_some()
    }

    fn cancel(&self) {
        if let Some(work) = &self.work {
            work.cancel.store(true, Ordering::Release);
        }
    }

    fn close(&mut self) {
        self.cancel();
        self.edit = None;
    }
}
impl Drop for PrecisionUi {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct Stamp {
    rev: u64,
    path: Option<PathBuf>,
    cut: Arc<Timeline>,
    id: u64,
}
impl Stamp {
    fn same_context(&self, app: &Studio) -> bool {
        self.rev == app.rev
            && self.path == app.file
            && matches!(app.choice, Some(Selection::Video(id)) if id == self.id)
    }

    fn matches(&self, app: &Studio) -> bool {
        self.same_context(app) && self.cut.as_ref() == &app.cut
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameMode {
    Native,
    Compatible,
}
impl FrameMode {
    fn initial(fps: u32) -> Self {
        if supports_native_rate(fps) {
            Self::Native
        } else {
            Self::Compatible
        }
    }

    fn step(self, compatible: u64) -> u64 {
        match self {
            Self::Native => 1,
            Self::Compatible => compatible,
        }
    }
}

struct Session {
    stamp: Stamp,
    label: String,
    rate: FrameRate,
    fps: u32,
    compatible_step: u64,
    native_active: bool,
    mode: FrameMode,
    accept_native: bool,
    roll_right: Option<(u64, String)>,
    roll_gap: bool,
    op: Operation,
    delta: String,
    prepared: Option<Prepared>,
    status: Option<(String, bool)>,
}
impl Session {
    fn new(app: &Studio, id: u64) -> Result<Self> {
        let clips = &app.cut.base.clips;
        let index = clips
            .iter()
            .position(|clip| clip.id == id)
            .context("Выбранного клипа V1 больше нет")?;
        let clip = &clips[index];
        let right = clips.get(index + 1);
        let fps = app.cut.base.fps;
        let rate = FrameRate::new(fps, 1)?;
        let compatible_step = grid(rate)?.step_frames();
        let native_active = app.cut.native_v1.is_some();
        Ok(Self {
            stamp: Stamp {
                rev: app.rev,
                path: app.file.clone(),
                cut: Arc::new(app.cut.clone()),
                id,
            },
            label: name(&clip.media.path).to_owned(),
            rate,
            fps,
            compatible_step,
            native_active,
            mode: FrameMode::initial(fps),
            accept_native: false,
            roll_right: right.map(|clip| (clip.id, name(&clip.media.path).to_owned())),
            roll_gap: right.is_some_and(|clip| app.cut.gap_before(clip.id) != 0),
            op: Operation::RippleHead,
            delta: "0".into(),
            prepared: None,
            status: None,
        })
    }

    fn step(&self) -> u64 {
        self.mode.step(self.compatible_step)
    }

    fn track_locked(&self) -> bool {
        self.stamp.cut.track_locks.is_edit_locked(EditLane::V1)
    }

    fn roll_unavailable(&self) -> Option<&'static str> {
        roll_refusal(self.mode, self.roll_right.is_some(), self.roll_gap)
    }

    fn request(&self) -> Result<Request> {
        let locked = self.track_locked();
        ensure!(!locked, "Снимите EDIT LOCK с V1 в настройках дорожек.");
        if self.op == Operation::Roll {
            ensure!(
                self.roll_unavailable().is_none(),
                "Roll недоступен для этого стыка или режима."
            );
        }
        ensure!(
            !self.native_active || self.mode == FrameMode::Native,
            "Проект v18 использует только покадровый режим."
        );
        let delta = exact_delta(&self.delta, self.step())?;
        ensure!(delta != 0, "Нулевой сдвиг ничего не меняет.");
        Ok(Request {
            mode: self.mode,
            op: self.op,
            delta,
            locked,
        })
    }

    fn changed(&mut self) {
        self.accept_native = false;
        self.prepared = None;
        self.status = None;
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
struct Request {
    mode: FrameMode,
    op: Operation,
    delta: i64,
    locked: bool,
}

struct Work {
    request: Request,
    result: mpsc::Receiver<Result<Option<Prepared>>>,
    cancel: Arc<AtomicBool>,
    progress: Arc<ProofProgress>,
}
#[derive(Default)]
struct ProofProgress {
    done: AtomicUsize,
    total: AtomicUsize,
}
struct Prepared {
    plan: PrecisionPlan,
    request: Request,
    upgrades_project: bool,
    sources: Vec<SourceWitness>,
}
struct SourceWitness {
    path: PathBuf,
    identity: same_file::Handle,
    len: u64,
    modified: SystemTime,
}
impl SourceWitness {
    fn capture(path: &Path) -> Result<Self> {
        let display = path.display();
        let meta = fs::metadata(path).with_context(|| format!("Исходник недоступен: {display}"))?;
        ensure!(meta.is_file(), "Исходник не является файлом: {display}");
        Ok(Self {
            path: path.to_owned(),
            identity: same_file::Handle::from_path(path)
                .with_context(|| format!("Не удалось подтвердить исходник: {display}"))?,
            len: meta.len(),
            modified: meta
                .modified()
                .with_context(|| format!("Не удалось проверить время изменения: {display}"))?,
        })
    }

    fn check(&self) -> Result<()> {
        let after = Self::capture(&self.path)?;
        ensure!(
            self.identity == after.identity
                && self.len == after.len
                && self.modified == after.modified,
            "Исходник изменился после проверки: {}. Проверьте правку заново.",
            self.path.display()
        );
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Action {
    Close,
    CancelProof,
    Review,
    Apply,
}

impl Studio {
    pub(super) fn precision_open(&mut self, ctx: &egui::Context) {
        if self.precision25.is_open() {
            return;
        }
        let Some(Selection::Video(id)) = self.choice else {
            self.err("Выберите клип на дорожке V1.");
            return;
        };
        if self.precision_busy()
            || self.progress.is_some()
            || self.importing
            || self.branch_busy()
            || self.scene_busy()
            || self.catalog_busy()
            || self.autocut_busy()
            || self.motion_dna_busy()
        {
            self.err("Сначала завершите текущую работу с медиа.");
            return;
        }
        match Session::new(self, id) {
            Ok(session) => {
                self.stop();
                if let Some(cancel) = &self.draft_cancel {
                    cancel.store(true, Ordering::Release);
                }
                self.precision25.edit = Some(session);
                ctx.request_repaint();
            }
            Err(error) => self.err(format!("Точный монтаж недоступен: {error:#}")),
        }
    }

    pub(super) fn precision_close(&mut self) {
        self.precision25.close();
    }

    pub(super) fn precision_reset(&mut self) {
        self.precision_close();
    }

    pub(super) fn precision_busy(&self) -> bool {
        self.precision25.work.is_some()
    }

    pub(super) fn precision_window(&mut self, ctx: &egui::Context) {
        let Some(session) = self.precision25.edit.as_ref() else {
            return;
        };
        if !session.stamp.same_context(self) {
            self.precision_close();
            self.err("Монтаж или выбранный клип изменились. Правка отклонена.");
            return;
        }
        let width = (ctx.screen_rect().width() - 52.0).clamp(290.0, 892.0);
        let height = (ctx.screen_rect().height() - 126.0).clamp(230.0, 620.0);
        let response = egui::Modal::new(egui::Id::new(MODAL))
            .backdrop_color(C::from_black_alpha(154))
            .frame(
                egui::Frame::popup(&ctx.style())
                    .fill(design::PANEL)
                    .stroke(Stroke::new(1.0_f32, design::LINE))
                    .corner_radius(6_u8)
                    .inner_margin(16),
            )
            .show(ctx, |ui| {
                ui.set_width(width);
                precision_form(ui, &mut self.precision25, height)
            });
        let close = response.should_close();
        match response.inner.or_else(|| close.then_some(Action::Close)) {
            Some(Action::Close) => self.precision_close(),
            Some(Action::CancelProof) => self.precision25.cancel(),
            Some(Action::Review) => self.precision_review(ctx),
            Some(Action::Apply) => self.precision_apply(),
            None => return,
        }
        ctx.request_repaint();
    }

    fn precision_review(&mut self, ctx: &egui::Context) {
        if self.precision_busy() {
            return;
        }
        let Some(session) = &self.precision25.edit else {
            return;
        };
        if !session.stamp.matches(self) {
            self.precision_close();
            self.err("Монтаж изменился. Откройте точный монтаж заново.");
            return;
        }
        let request = match session.request() {
            Ok(request) => request,
            Err(error) => {
                self.precision_status(format!("{error:#}"), true);
                return;
            }
        };
        let tools = match self.tools() {
            Ok(tools) => tools,
            Err(error) => {
                self.precision_status(format!("Проверка медиа недоступна: {error:#}"), true);
                return;
            }
        };
        let (cut, id, rate) = (session.stamp.cut.clone(), session.stamp.id, session.rate);
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(ProofProgress::default());
        let c = cancel.clone();
        let p = progress.clone();
        let (send, result) = mpsc::channel();
        let wake = ctx.clone();
        if let Some(session) = &mut self.precision25.edit {
            session.changed();
        }
        match thread::Builder::new()
            .name("kadrs-precision-proof".into())
            .spawn(move || {
                let _ = send.send(prepare(&cut, id, request, rate, &tools, &c, &p));
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.precision25.work = Some(Work {
                    request,
                    result,
                    cancel,
                    progress,
                })
            }
            Err(error) => {
                self.precision_status(format!("Не удалось начать проверку: {error}"), true)
            }
        }
    }

    pub(super) fn precision_poll(&mut self, ctx: &egui::Context) {
        let Some(work) = &self.precision25.work else {
            return;
        };
        let result = match work.result.try_recv() {
            Ok(value) => value,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Проверка завершилась без ответа"))
            }
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(95));
                return;
            }
        };
        let work = self
            .precision25
            .work
            .take()
            .expect("completed precision job");
        let Some(session) = self.precision25.edit.as_ref() else {
            return;
        };
        if !session.stamp.matches(self) {
            self.precision_close();
            self.err("Монтаж или выбранный клип изменились. Правка не применена.");
            return;
        }
        if work.cancel.load(Ordering::Acquire) || session.request().ok() != Some(work.request) {
            self.precision_status("Проверка отменена. Правка не применена.", false);
            return;
        }
        match result {
            Ok(Some(prepared)) => {
                if let Some(session) = &mut self.precision25.edit {
                    session.prepared = Some(prepared);
                    session.status = Some((
                        "Исходники проверены. Сравните кадры до и после.".into(),
                        false,
                    ));
                }
            }
            Ok(None) => self.precision_status("Ничего не меняется. Применять нечего.", false),
            Err(error) => self.precision_status(format!("Правка недоступна: {error:#}"), true),
        }
    }

    fn precision_apply(&mut self) {
        if self.precision_busy() {
            return;
        }
        let Some(session) = &self.precision25.edit else {
            return;
        };
        if !session.stamp.matches(self) {
            self.precision_close();
            self.err("Монтаж или выбранный клип изменились. Правка отклонена.");
            return;
        }
        let Some(ready) = &session.prepared else {
            return;
        };
        let permits = session.request().ok() == Some(ready.request);
        let still_valid = (|| {
            ensure!(permits, "Параметры изменились. Проверьте правку заново.");
            ensure!(
                commit_allowed(permits, ready.upgrades_project, session.accept_native),
                "Подтвердите включение нативного времени V1."
            );
            for source in &ready.sources {
                source.check()?;
            }
            Ok::<_, anyhow::Error>(())
        })();
        if let Err(error) = still_valid {
            if let Some(session) = &mut self.precision25.edit {
                session.changed();
            }
            self.precision_status(format!("Правка не применена: {error:#}"), true);
            return;
        }
        let expected = session.stamp.cut.clone();
        let Some(ready) = self
            .precision25
            .edit
            .as_mut()
            .and_then(|s| s.prepared.take())
        else {
            return;
        };
        let upgrades_project = ready.upgrades_project;
        let target_schema = native_format_version(&ready.plan.timeline);
        let planned = ready.plan.timeline;
        if self
            .mutate(|current| {
                ensure!(
                    &*current == expected.as_ref(),
                    "Монтаж изменился. Откройте точный монтаж заново."
                );
                *current = planned;
                Ok(())
            })
            .is_some()
        {
            self.sync_edit();
            self.precision_close();
            if upgrades_project {
                self.note(format!("Нативное время V1 включено. Формат при сохранении: v{target_schema}. Отменить: Ctrl+Z."));
            } else {
                self.note("Точная правка V1 применена. Отменить: Ctrl+Z.");
            }
        } else {
            self.precision_status("Правка не применена. Причина в строке состояния.", true);
        }
    }

    fn precision_status(&mut self, text: impl Into<String>, warning: bool) {
        if let Some(session) = self.precision25.edit.as_mut() {
            session.status = Some((text.into(), warning));
        }
    }
}

fn prepare(
    timeline: &Timeline,
    id: u64,
    request: Request,
    rate: FrameRate,
    tools: &MediaTools,
    cancel: &AtomicBool,
    progress: &ProofProgress,
) -> Result<Option<Prepared>> {
    ensure!(!cancel.load(Ordering::Acquire), "Проверка отменена");
    let candidate = match request.mode {
        FrameMode::Native => plan_native(timeline, id, request.op, request.delta, request.locked)?,
        FrameMode::Compatible => plan(timeline, id, request.op, request.delta, request.locked)?,
    };
    let Some(plan) = candidate else {
        return Ok(None);
    };
    ensure!(
        plan.timeline.native_v1.is_some() == (request.mode == FrameMode::Native),
        "План использует другой формат кадровой сетки"
    );
    let upgrades_project = timeline.native_v1.is_none() && plan.timeline.native_v1.is_some();
    // The ordinary history helper repairs globally before validating. Do not
    // adopt a proposal if that helper would do anything outside the reviewed edit.
    {
        let mut normalized = plan.timeline.clone();
        normalized.repair_tracks_fx();
        normalized.repair_transitions();
        ensure!(
            normalized == plan.timeline,
            "Этот проект потребовал бы дополнительных правок вне проверенных кадров."
        );
    }
    ensure!(
        !plan.proof_ids.is_empty(),
        "План не указал исходники для проверки"
    );
    let indices: BTreeMap<u64, &Media> = timeline
        .base
        .clips
        .iter()
        .map(|clip| (clip.id, &clip.media))
        .collect();
    let mut ids = BTreeSet::new();
    let mut sources = Vec::new();
    progress
        .total
        .store(plan.proof_ids.len(), Ordering::Release);
    for id in &plan.proof_ids {
        ensure!(!cancel.load(Ordering::Acquire), "Проверка отменена");
        ensure!(
            ids.insert(*id),
            "Повторяющийся клип в списке проверки: #{id}"
        );
        let media = indices
            .get(id)
            .with_context(|| format!("Не найден исходник клипа V1 #{id}"))?;
        let witness = SourceWitness::capture(&media.path)?;
        verify_media_cached(tools, media, rate, cancel)
            .with_context(|| format!("Кадровая сетка клипа V1 #{id} не доказана"))?;
        witness.check()?;
        sources.push(witness);
        progress.done.store(sources.len(), Ordering::Release);
    }
    for source in &sources {
        source.check()?;
    }
    ensure!(!cancel.load(Ordering::Acquire), "Проверка отменена");
    Ok(Some(Prepared {
        plan,
        request,
        upgrades_project,
        sources,
    }))
}

fn roll_refusal(mode: FrameMode, has_right: bool, has_gap: bool) -> Option<&'static str> {
    if mode != FrameMode::Native {
        Some("Roll доступен только на покадровой сетке.")
    } else if !has_right {
        Some("Для Roll выберите левый из двух соседних клипов V1.")
    } else if has_gap {
        Some("Для Roll два клипа V1 должны примыкать без паузы.")
    } else {
        None
    }
}

// Native frame timing composes with the highest feature already present.
fn native_format_version(timeline: &Timeline) -> u32 {
    if timeline.has_manual_scene_rig_rotations() {
        23
    } else if timeline.has_manual_scene_rig_offsets() {
        22
    } else if timeline.has_imported_scene_skins() {
        21
    } else if timeline.has_imported_scene_meshes() {
        20
    } else if timeline.track_locks.is_empty() {
        18
    } else {
        19
    }
}

fn commit_allowed(same_request: bool, upgrades_project: bool, consent: bool) -> bool {
    same_request && (!upgrades_project || consent)
}

/// The inspector never substitutes the rounded compatibility shadow for
/// validated source and programme bounds after native timing is active.
pub(super) fn native_frame_card(ui: &mut egui::Ui, timeline: &Timeline, id: u64) -> bool {
    let Some(native) = &timeline.native_v1 else {
        return false;
    };
    let span = native
        .spans()
        .ok()
        .and_then(|spans| spans.into_iter().find(|span| span.id == id));
    ui.label(
        Rich::new(format!(
            "ТОЧНЫЕ КАДРЫ V1 · v{}",
            native_format_version(timeline)
        ))
        .small()
        .strong()
        .color(design::MINT),
    );
    if let Some(span) = span {
        ui.label(format!("Кадры таймлайна: {}..{}", span.start, span.end));
        ui.label(format!(
            "Кадры исходника: {}..{}",
            span.source_in, span.source_out
        ));
        muted(
            ui,
            format!("{} кадр/с. Конечный кадр не включён.", timeline.base.fps),
        );
    } else {
        ui.colored_label(C::LIGHT_RED, "Точные границы этого клипа недоступны.");
    }
    let open = ui.button("Точный монтаж V1…").clicked();
    muted(ui, "Переходы, разрез, добавление, перетаскивание и старые правки времени V1 отключены. Остальные дорожки редактируются отдельно.");
    open
}

fn exact_delta(text: &str, step: u64) -> Result<i64> {
    let delta = text
        .trim()
        .parse::<i64>()
        .context("Введите целое число кадров, например -3 или +3.")?;
    let step = i64::try_from(step).context("Недопустимый шаг кадровой сетки")?;
    ensure!(step > 0, "Недопустимый нулевой шаг кадровой сетки");
    ensure!(delta % step == 0, "Сдвиг {delta} не хранится точно в миллисекундах. Используйте кратное {step}; округления нет.");
    Ok(delta)
}

fn precision_form(ui: &mut egui::Ui, state: &mut PrecisionUi, height: f32) -> Option<Action> {
    let PrecisionUi { edit, work } = state;
    let session = edit.as_mut()?;
    let busy = work.is_some();
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        ui.label(Rich::new("Точный монтаж V1").size(21.0).strong());
        ui.label(Rich::new("КАДРОВАЯ СЕТКА").small().color(design::MINT));
    });
    if !session.native_active && supports_native_rate(session.fps) {
        let before = session.mode;
        let native_label = if native_format_version(&session.stamp.cut) > 18 {
            "Один кадр"
        } else {
            "Один кадр (v18)"
        };
        ui.add_enabled_ui(!busy, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(&mut session.mode, FrameMode::Native, native_label);
                ui.selectable_value(
                    &mut session.mode,
                    FrameMode::Compatible,
                    "Совместимый шаг (мс)",
                );
            });
        });
        if session.mode != before {
            if session.mode == FrameMode::Compatible && session.op == Operation::Roll {
                session.op = Operation::RippleHead;
            }
            session.changed();
        }
    }
    let step = session.step();
    let about = format!(
        "V1 #{} · {} · {} кадр/с · шаг {} кадр.",
        session.stamp.id, session.label, session.fps, step,
    );
    ui.add(egui::Label::new(Rich::new(&about).color(design::MUTED)).truncate())
        .on_hover_text(about);
    if session.native_active {
        muted(ui, "Нативное время V1: границы хранятся в целых кадрах.");
    } else if session.mode == FrameMode::Native {
        muted(ui, "Первая покадровая правка требует отдельного согласия на нативное время V1. Проверка проект не меняет.");
    } else {
        muted(
            ui,
            "Совместимый режим хранит границы в миллисекундах и не меняет формат проекта.",
        );
    }
    ui.add_space(5.0);
    let locked = session.track_locked();
    if locked {
        ui.colored_label(
            GOLD,
            "EDIT LOCK · V1. Снимите защиту в настройках дорожек, чтобы применить правку.",
        );
    }
    ui.separator();
    let mut edited = false;
    ui.add_enabled_ui(!busy, |ui| {
        let before = session.op;
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut session.op, Operation::RippleHead, "Ripple In");
            ui.selectable_value(&mut session.op, Operation::RippleTail, "Ripple Out");
            ui.selectable_value(&mut session.op, Operation::Slip, "Slip");
            ui.selectable_value(&mut session.op, Operation::Slide, "Slide");
            let refusal = session.roll_unavailable();
            if ui
                .add_enabled(
                    refusal.is_none(),
                    egui::Button::new("Roll").selected(session.op == Operation::Roll),
                )
                .on_disabled_hover_text(refusal.unwrap_or(""))
                .clicked()
            {
                session.op = Operation::Roll;
            }
        });
        edited |= before != session.op;
        muted(ui, description(session.op));
        if session.op == Operation::Roll {
            if let Some((right, label)) = &session.roll_right {
                muted(
                    ui,
                    format!(
                        "Стык V1 #{} / #{} · правый клип: {label}",
                        session.stamp.id, right
                    ),
                );
                if let Some(span) = session
                    .stamp
                    .cut
                    .native_v1
                    .as_ref()
                    .and_then(|native| native.spans().ok())
                    .and_then(|spans| spans.into_iter().find(|span| span.id == session.stamp.id))
                {
                    muted(ui, format!("Текущий стык: кадр {}", span.end));
                }
            }
        }
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("Сдвиг, кадры");
            if ui
                .add(
                    egui::TextEdit::singleline(&mut session.delta)
                        .desired_width(101.0)
                        .char_limit(21),
                )
                .changed()
            {
                edited = true;
            }
            let step_i64 = i64::try_from(step).ok();
            let delta = exact_delta(&session.delta, step).ok();
            let neg = delta.zip(step_i64).and_then(|(d, s)| d.checked_sub(s));
            let pos = delta.zip(step_i64).and_then(|(d, s)| d.checked_add(s));
            if ui
                .add_enabled(neg.is_some(), egui::Button::new(format!("-{step}")))
                .clicked()
            {
                if let Some(value) = neg {
                    session.delta = value.to_string();
                    edited = true;
                }
            }
            if ui
                .add_enabled(pos.is_some(), egui::Button::new(format!("+{step}")))
                .clicked()
            {
                if let Some(value) = pos {
                    session.delta = value.to_string();
                    edited = true;
                }
            }
            if ui
                .add_enabled(session.delta != "0", egui::Button::new("Сбросить"))
                .clicked()
            {
                session.delta = "0".into();
                edited = true;
            }
        });
    });
    if edited {
        session.changed();
    }
    muted(ui, "Значения не округляются. V2+, S1, аудио и текст на других дорожках остаются на своих местах.");
    if let Some(ready) = &session.prepared {
        ui.separator();
        let rolling = ready.request.op == Operation::Roll;
        if rolling {
            if let [left, right] = ready.plan.changes.as_slice() {
                ui.label(
                    Rich::new(format!(
                        "Стык #{} / #{}: кадр {} до, {} после",
                        left.id, right.id, left.before[1], left.after[1]
                    ))
                    .strong()
                    .color(design::MINT),
                );
            }
        }
        let adjustment =
            if ready.upgrades_project { 403.0 } else { 333.0 } + if rolling { 22.0 } else { 0.0 };
        comparison(ui, &ready.plan, (height - adjustment).clamp(99.0, 304.0));
        if ready.upgrades_project {
            ui.add_space(4.0);
            let schema = native_format_version(&ready.plan.timeline);
            let copy = if schema == 18 {
                ui.label(
                    Rich::new("Первое применение: формат проекта v18")
                        .strong()
                        .color(GOLD),
                );
                muted(ui, "Старые версии Kadrs не откроют обновлённый файл. Для резервной копии закройте окно и до применения нажмите «Сохранить как…» в меню «Файл».");
                "Согласен: при сохранении обновить проект до v18"
            } else {
                ui.label(
                    Rich::new(format!(
                        "Нативное время V1 · формат проекта остаётся v{schema}"
                    ))
                    .strong()
                    .color(GOLD),
                );
                "Согласен: включить нативное время V1"
            };
            muted(ui, "До сохранения меняется только текущий монтаж. Ctrl+Z вернёт состояние до первой правки.");
            ui.checkbox(&mut session.accept_native, copy);
        }
    } else {
        ui.add_space(5.0);
        muted(ui, "Проверка читает исходные локальные MP4/MOV с постоянной частотой как в проекте. Пока вы не подтвердите правку, монтаж прежний.");
    }
    if let Some((status, error)) = &session.status {
        ui.label(
            Rich::new(status)
                .small()
                .color(if *error { C::LIGHT_RED } else { design::MINT }),
        );
    }
    if !busy && session.prepared.is_none() {
        if !locked {
            match exact_delta(&session.delta, step) {
                Ok(0) => muted(ui, "Задайте ненулевой сдвиг."),
                Err(error) => {
                    ui.label(Rich::new(format!("{error:#}")).small().color(C::LIGHT_RED));
                }
                Ok(_) => {}
            }
        }
    }
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if let Some(work) = work.as_ref() {
            ui.spinner();
            let done = work.progress.done.load(Ordering::Acquire);
            let total = work.progress.total.load(Ordering::Acquire);
            let cancelled = work.cancel.load(Ordering::Acquire);
            let label = if cancelled {
                "Остановка проверки…".to_owned()
            } else if total == 0 {
                "Построение плана…".to_owned()
            } else {
                format!("Проверка исходников: {done}/{total}")
            };
            muted(ui, label);
            if ui
                .add_enabled(!cancelled, egui::Button::new("Отменить проверку"))
                .clicked()
            {
                action = Some(Action::CancelProof);
            }
        } else if let Some(ready) = &session.prepared {
            let same_request = session.request().ok() == Some(ready.request);
            let permits =
                commit_allowed(same_request, ready.upgrades_project, session.accept_native);
            if ui
                .add_enabled(permits, mint_button("Применить"))
                .on_disabled_hover_text(
                    "Для первой покадровой правки подтвердите нативное время V1.",
                )
                .clicked()
            {
                action = Some(Action::Apply);
            }
        } else if ui
            .add_enabled(session.request().is_ok(), mint_button("Проверить правку"))
            .clicked()
        {
            action = Some(Action::Review);
        }
        if ui.button("Отклонить").clicked() {
            action = Some(Action::Close);
        }
    });
    action
}

fn comparison(ui: &mut egui::Ui, plan: &PrecisionPlan, height: f32) {
    ui.horizontal_wrapped(|ui| {
        ui.label(Rich::new("Сверка в целых кадрах").strong().size(15.0));
        muted(
            ui,
            format!(
                "Клипов: {} · Проверено источников клипов: {}",
                plan.changes.len(),
                plan.proof_ids.len()
            ),
        );
    });
    muted(
        ui,
        "Таймлайн = положение на V1. Источник = границы в исходном видео. Кадр OUT не входит.",
    );
    let widths = |available: f32, spacing: f32| {
        let id = (available * 0.13).clamp(39.0, 100.0);
        let value = ((available - id - spacing * 2.0) / 2.0).max(85.0);
        (id, value)
    };
    ui.horizontal(|ui| {
        let (id, value) = widths(ui.available_width(), ui.spacing().item_spacing.x);
        label_cell(ui, "Клип V1", id, 23.0, design::MUTED);
        label_cell(ui, "До: таймлайн / источник", value, 23.0, design::MUTED);
        label_cell(ui, "После: таймлайн / источник", value, 23.0, design::MINT);
    });
    egui::ScrollArea::vertical()
        .id_salt("kadrs25.affected")
        .max_height(height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            // The edit planner admits at most 32 changed rows.
            for (index, item) in plan.changes.iter().enumerate() {
                egui::Frame::new()
                    .fill(if index % 2 == 0 {
                        design::SURFACE
                    } else {
                        design::BACKGROUND
                    })
                    .corner_radius(3_u8)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (id, value) =
                                widths(ui.available_width(), ui.spacing().item_spacing.x);
                            label_cell(ui, &format!("#{}", item.id), id, 27.0, design::TEXT);
                            label_cell(ui, &coordinates(item.before), value, 27.0, design::TEXT);
                            label_cell(ui, &coordinates(item.after), value, 27.0, design::MINT);
                        });
                    });
            }
        });
}
fn coordinates(frames: [u64; 4]) -> String {
    format!(
        "{}..{}  /  {}..{}",
        frames[0], frames[1], frames[2], frames[3]
    )
}
fn label_cell(ui: &mut egui::Ui, label: &str, width: f32, height: f32, color: C) {
    ui.add_sized(
        egui::vec2(width, height),
        egui::Label::new(Rich::new(label).monospace().color(color)).truncate(),
    )
    .on_hover_text(label);
}

fn description(op: Operation) -> &'static str {
    match op {
        Operation::RippleHead => "Меняет вход в исходнике. Начало клипа на таймлайне сохраняется; следующие клипы V1 сдвигаются.",
        Operation::RippleTail => "Меняет выход из исходника. Следующие клипы V1 сдвигаются, остальные дорожки не тянутся за ними.",
        Operation::Slip => "Сдвигает вход и выход в исходнике. Положение и длина клипа на таймлайне прежние.",
        Operation::Slide => "Сдвигает клип между двумя соседями. Выход левого и вход правого подрезаются; фрагмент выбранного исходника прежний.",
        Operation::Roll => "Сдвигает один стык. Меняются выход левого и вход правого клипа; внешние края пары и длина монтажа сохраняются.",
    }
}
fn muted(ui: &mut egui::Ui, value: impl Into<String>) {
    ui.label(Rich::new(value.into()).small().color(design::MUTED));
}
fn mint_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(Rich::new(text).color(design::MINT).strong())
        .fill(design::SURFACE)
        .stroke(Stroke::new(1.0_f32, design::MINT))
        .corner_radius(4_u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roll_affordance_and_native_format_never_promise_an_invalid_or_downgraded_mode() -> Result<()>
    {
        assert!(roll_refusal(FrameMode::Compatible, true, false).is_some());
        assert!(roll_refusal(FrameMode::Native, false, false).is_some());
        assert!(roll_refusal(FrameMode::Native, true, true).is_some());
        assert!(roll_refusal(FrameMode::Native, true, false).is_none());
        let mut cut = Timeline::default();
        assert_eq!(native_format_version(&cut), 18);
        cut.set_edit_lock(EditLane::V1, true)?;
        assert_eq!(native_format_version(&cut), 19);
        Ok(())
    }

    #[test]
    fn first_native_commit_requires_separate_consent_and_the_same_request() -> Result<()> {
        for fps in [24, 30, 60, 120] {
            let compatible = grid(FrameRate::new(fps, 1)?)?.step_frames();
            assert!(FrameMode::initial(fps) == FrameMode::Native);
            assert_eq!(FrameMode::Native.step(compatible), 1);
            assert!(exact_delta("+1", FrameMode::Compatible.step(compatible)).is_err());
        }
        assert!(FrameMode::initial(25) == FrameMode::Compatible);
        assert!(!commit_allowed(true, true, false));
        assert!(commit_allowed(true, true, true));
        assert!(commit_allowed(true, false, false));
        assert!(!commit_allowed(false, true, true));
        Ok(())
    }

    #[test]
    fn exact_signed_frames_reject_nonrepresentable_and_malformed_deltas() -> Result<()> {
        for (fps, expected_step) in [(25, 1), (50, 1), (24, 3), (60, 3), (120, 3)] {
            let step = grid(FrameRate::new(fps, 1)?)?.step_frames();
            assert_eq!(step, expected_step);
            assert_eq!(exact_delta(&format!(" +{step} "), step)?, step as i64);
            assert_eq!(exact_delta(&format!("-{step}"), step)?, -(step as i64));
            assert_eq!(exact_delta("0", step)?, 0);
            assert!(exact_delta("3.0", step).is_err());
            if step == 3 {
                assert!(exact_delta("+1", step).is_err());
                assert!(exact_delta("-2", step).is_err());
            }
        }
        assert!(exact_delta("9223372036854775808", 1).is_err());
        assert_eq!(exact_delta("-9223372036854775808", 1)?, i64::MIN);
        assert!(exact_delta("1", 0).is_err());
        Ok(())
    }

    #[test]
    fn witness_rejects_replaced_source_and_same_inode_size_change() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("signal.mp4");
        fs::write(&path, b"one")?;
        let witness = SourceWitness::capture(&path)?;
        witness.check()?;
        fs::write(&path, b"longer")?;
        assert!(witness.check().is_err());
        let witness = SourceWitness::capture(&path)?;
        fs::rename(&path, temp.path().join("old.mp4"))?;
        fs::write(&path, b"longer")?;
        assert!(witness.check().is_err());
        Ok(())
    }

    #[test]
    fn frame_comparison_keeps_timeline_fields_before_source_fields() {
        assert_eq!(coordinates([24, 51, 123, 150]), "24..51  /  123..150");
    }
}
