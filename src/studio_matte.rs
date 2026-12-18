//! Scoped desktop editor for the one adjacent-lane luma matte.
use super::*;
use kadrs::timeline::{TrackMatte, TrackMatteMode};

const MAX_STRENGTH: u16 = 1000;
const OTHER_PAIR: &str =
    "В проекте уже есть другая пара. Откройте её цель или донора и сначала сбросьте связь.";

#[derive(Default)]
pub(super) struct MatteUi {
    draft: Option<Draft>,
    probe: Option<Probe>,
}
impl MatteUi {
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
struct ProbeRequest {
    scope: Scope,
    pair: TrackMatte,
}

impl ProbeRequest {
    fn matches(&self, draft: Option<&Draft>) -> bool {
        draft.is_some_and(|draft| {
            self.scope == draft.scope
                && draft.intent(Action::Apply).flatten().as_ref() == Some(&self.pair)
        })
    }

    fn outcome(
        &self,
        draft: Option<&Draft>,
        current: bool,
        canceled: bool,
        verified: bool,
    ) -> ProbeOutcome {
        if !current || !self.matches(draft) {
            ProbeOutcome::Discard
        } else if canceled {
            ProbeOutcome::Canceled
        } else if verified {
            ProbeOutcome::Ready
        } else {
            ProbeOutcome::Failed
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ProbeOutcome {
    Discard,
    Canceled,
    Failed,
    Ready,
}

struct Probe {
    request: ProbeRequest,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<()>>,
    started: Instant,
}
impl Drop for Probe {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

struct Draft {
    scope: Scope,
    donor: Option<u64>,
    mode: TrackMatteMode,
    strength: u16,
    status: Option<String>,
}
#[derive(Clone, PartialEq, Eq)]
struct Scope {
    path: Option<PathBuf>,
    rev: u64,
    target: u64,
    installed: Option<TrackMatte>,
}
impl Scope {
    fn new(app: &Studio, selected: u64) -> Self {
        let installed = app.cut.track_matte.clone();
        let target = installed
            .as_ref()
            .filter(|pair| pair.donor_id == selected)
            .map_or(selected, |pair| pair.target_id);
        Self {
            path: app.file.clone(),
            rev: app.rev,
            target,
            installed,
        }
    }

    fn current(&self, app: &Studio) -> bool {
        self.path == app.file
            && self.rev == app.rev
            && self.installed == app.cut.track_matte
            && app.cut.overlays.iter().any(|clip| clip.id == self.target)
    }

    fn occupied_elsewhere(&self) -> bool {
        self.installed
            .as_ref()
            .is_some_and(|pair| pair.target_id != self.target)
    }

    fn installed_here(&self) -> Option<&TrackMatte> {
        self.installed
            .as_ref()
            .filter(|pair| pair.target_id == self.target)
    }
}

impl Draft {
    fn new(scope: Scope) -> Self {
        let donor = scope.installed_here().map(|pair| pair.donor_id);
        let mode = scope
            .installed_here()
            .map_or(TrackMatteMode::Luma, |pair| pair.mode.clone());
        let strength = scope
            .installed_here()
            .map_or(MAX_STRENGTH, |pair| pair.strength_per_mille);
        Self {
            scope,
            donor,
            mode,
            strength,
            status: None,
        }
    }

    fn request(&self) -> Option<TrackMatte> {
        Some(TrackMatte {
            target_id: self.scope.target,
            donor_id: self.donor?,
            mode: self.mode.clone(),
            strength_per_mille: self.strength,
        })
    }

    fn intent(&self, action: Action) -> Option<Option<TrackMatte>> {
        match action {
            Action::Close | Action::CancelProbe => None,
            Action::Reset => self.scope.installed_here().map(|_| None),
            Action::Apply => {
                if self.scope.occupied_elsewhere() {
                    return None;
                }
                let desired = self.request()?;
                if self.scope.installed_here() == Some(&desired) {
                    None
                } else {
                    Some(Some(desired))
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Action {
    Close,
    CancelProbe,
    Reset,
    Apply,
}

impl Studio {
    pub(super) fn matte_open(&mut self, ctx: &egui::Context) {
        if self.matte47.is_open() {
            return;
        }
        let Some(Selection::Overlay(id)) = self.choice else {
            self.note("Выберите целевой видеоклип на V2 или выше.");
            return;
        };
        let scope = Scope::new(self, id);
        if !scope.current(self) {
            self.err("Выбранный клип не найден. Выберите цель заново.");
            return;
        }
        self.stop();
        self.matte47.draft = Some(Draft::new(scope));
        ctx.request_repaint();
    }

    pub(super) fn matte_preflight_busy(&self) -> bool {
        self.matte47.probe.is_some()
    }

    fn matte_blocked(&self) -> bool {
        self.pending.is_some()
            || self.closing
            || self.exiting
            || self.recovery_blocks_editor()
            || self.progress.is_some()
            || self.branch_busy()
            || self.autocut_write_busy()
    }

    // Call while the editor is fenced or closing as well. This never approves
    // a ready result: approval takes place only after processing modal input.
    pub(super) fn matte_preflight_tick(&mut self, ctx: &egui::Context) {
        let Some(probe) = &self.matte47.probe else {
            return;
        };
        if self.matte_blocked()
            || !probe.request.scope.current(self)
            || !probe.request.matches(self.matte47.draft.as_ref())
        {
            self.matte47.cancel_probe();
        }
        if probe.cancel.load(Ordering::Acquire) {
            self.matte_poll(ctx, false);
        } else {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }

    pub(super) fn matte_window(&mut self, ctx: &egui::Context) {
        self.matte_preflight_tick(ctx);
        let Some(draft) = self.matte47.draft.as_ref() else {
            return;
        };
        if !draft.scope.current(self) || self.pending.is_some() || self.closing || self.exiting {
            self.matte47.cancel_probe();
            self.matte47.draft = None;
            self.note("Монтаж изменился. Черновик яркостной маски закрыт без применения.");
            return;
        }
        let busy = self.matte_blocked();
        let probe = self.matte47.probe.as_ref().map(|job| {
            (
                job.cancel.load(Ordering::Acquire),
                job.started.elapsed().as_secs(),
            )
        });
        let response = egui::Modal::new(egui::Id::new("kadrs.track-matte.v47"))
            .frame(
                egui::Frame::popup(&ctx.style())
                    .fill(design::PANEL)
                    .stroke(Stroke::new(1.0_f32, design::LINE))
                    .corner_radius(6_u8)
                    .inner_margin(16),
            )
            .backdrop_color(C::from_black_alpha(157))
            .show(ctx, |ui| {
                self.matte47
                    .draft
                    .as_mut()
                    .and_then(|draft| panel(ui, &self.cut, draft, busy, probe))
            });
        let close = response.should_close();
        if let Some(action) = close.then_some(Action::Close).or(response.inner) {
            self.matte_action(ctx, action);
        }
        // Escape, backdrop and Cancel win even if the worker has delivered a
        // reply in this same frame. Nothing commits through the idle tick.
        self.matte_poll(ctx, true);
    }

    fn matte_action(&mut self, ctx: &egui::Context, action: Action) {
        match action {
            Action::Close => {
                self.matte47.cancel_probe();
                self.matte47.draft = None;
                return;
            }
            Action::CancelProbe => {
                self.matte47.cancel_probe();
                return;
            }
            Action::Apply | Action::Reset => {}
        }
        let Some(draft) = self.matte47.draft.as_ref() else {
            return;
        };
        if !draft.scope.current(self) || self.matte_blocked() || self.matte_preflight_busy() {
            return;
        }
        let Some(desired) = draft.intent(action) else {
            return;
        };
        let problem = match &desired {
            Some(pair) => attach_problem(&self.cut, &draft.scope, pair),
            None => removal_problem(&self.cut, &draft.scope),
        };
        if let Some(error) = problem {
            self.matte_status(error);
            return;
        }
        if let Some(pair) = desired {
            let request = ProbeRequest {
                scope: draft.scope.clone(),
                pair,
            };
            self.matte_start_probe(ctx, request);
        } else {
            // Removing an installed pair must also work if one of its files
            // now has unsupported metadata or no longer exists.
            self.matte_commit(None);
        }
    }

    fn matte_status(&mut self, message: impl Into<String>) {
        if let Some(draft) = self.matte47.draft.as_mut() {
            draft.status = Some(message.into());
        }
    }

    fn matte_start_probe(&mut self, ctx: &egui::Context, request: ProbeRequest) {
        let tools = match self.tools() {
            Ok(tools) => tools,
            Err(error) => {
                self.matte_status(preflight_error(&error));
                return;
            }
        };
        let mut candidate = self.cut.clone();
        let pair = request.pair.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        let started = Instant::now();
        match thread::Builder::new()
            .name("kadrs-matte-probe".into())
            .spawn(move || {
                // The only tentative mutation is to this detached snapshot.
                let result = candidate
                    .set_track_matte(Some(pair))
                    .and_then(|()| compose::verify_track_matte_sources(&tools, &candidate, &token));
                let _ = tx.send(result);
                wake.request_repaint();
            }) {
            Ok(_) => {
                if let Some(draft) = self.matte47.draft.as_mut() {
                    draft.status = None;
                }
                self.matte47.probe = Some(Probe {
                    request,
                    cancel,
                    rx,
                    started,
                });
                ctx.request_repaint_after(Duration::from_millis(200));
            }
            Err(_) => {
                self.matte_status("Не удалось запустить проверку файлов. Монтаж не изменился.")
            }
        }
    }

    fn matte_poll(&mut self, ctx: &egui::Context, allow_apply: bool) {
        let Some(job) = &self.matte47.probe else {
            return;
        };
        if !allow_apply && !job.cancel.load(Ordering::Acquire) {
            return;
        }
        let result = match job.rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Проверка завершилась без ответа"))
            }
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(200));
                return;
            }
        };
        let job = self.matte47.probe.take().expect("polled matte checker");
        let current = job.request.scope.current(self) && !self.matte_blocked();
        let canceled = job.cancel.load(Ordering::Acquire);
        match job.request.outcome(
            self.matte47.draft.as_ref(),
            current,
            canceled,
            result.is_ok(),
        ) {
            ProbeOutcome::Discard => {}
            ProbeOutcome::Canceled => self.matte_status("Проверка отменена. Монтаж не изменился."),
            ProbeOutcome::Failed => {
                if let Err(error) = result {
                    self.matte_status(preflight_error(&error));
                }
            }
            ProbeOutcome::Ready if allow_apply => {
                if let Some(error) =
                    attach_problem(&self.cut, &job.request.scope, &job.request.pair)
                {
                    self.matte_status(error);
                } else {
                    self.matte_commit(Some(job.request.pair.clone()));
                }
            }
            ProbeOutcome::Ready => {}
        }
        ctx.request_repaint();
    }

    fn matte_commit(&mut self, desired: Option<TrackMatte>) {
        let restoring = desired.is_none();
        if self
            .mutate(|timeline| timeline.set_track_matte(desired))
            .is_some()
        {
            self.matte47.draft = None;
            self.sync_edit();
            self.note(if restoring {
                "Маска снята. Донор снова отображается обычным слоем; Ctrl+Z вернёт связь."
            } else {
                "Яркостная маска применена. Кадр программы пересчитывается; Ctrl+Z отменяет связь."
            });
        } else if let Some(draft) = self.matte47.draft.as_mut() {
            draft.status = Some(self.note.0.clone());
        }
    }
}

fn preflight_error(error: &anyhow::Error) -> String {
    let details = format!("{error:#}");
    let mut chars = details
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c });
    let mut excerpt: String = chars.by_ref().take(200).collect();
    if chars.next().is_some() {
        excerpt.push('…');
    }
    format!("Пара не применена. Не удалось подтвердить формат исходников: {excerpt}")
}

fn overlay(cut: &Timeline, id: u64) -> Option<&Overlay> {
    cut.overlays.iter().find(|clip| clip.id == id)
}

fn higher_lane(cut: &Timeline, target: u64) -> Option<&kadrs::timeline::Track> {
    let own = cut.overlay_track(target);
    let at = cut.video_tracks.iter().position(|lane| lane.id == own)?;
    cut.video_tracks.get(at + 1)
}

fn same_span(a: &Overlay, b: &Overlay) -> bool {
    a.start_ms == b.start_ms && a.duration_ms() == b.duration_ms()
}

fn label_of(cut: &Timeline, clip: &Overlay) -> String {
    let lane = cut.overlay_track(clip.id);
    let track = cut
        .video_tracks
        .iter()
        .find(|track| track.id == lane)
        .map_or("Видеодорожка", |track| track.name.as_str());
    // Keep an authored ID visible even for sources with very long filenames.
    let file = name(&clip.media.path);
    let concise = |value: &str, limit: usize| {
        if value.chars().count() > limit {
            format!("{}…", value.chars().take(limit).collect::<String>())
        } else {
            value.to_owned()
        }
    };
    format!(
        "#{} · {} · {}",
        clip.id,
        concise(track, 18),
        concise(&file, 42)
    )
}

fn lock_problem(cut: &Timeline, pair: &TrackMatte) -> Option<String> {
    for id in [pair.target_id, pair.donor_id] {
        let lane = cut.overlay_track(id);
        if cut.track_locks.is_edit_locked(EditLane::Video(lane)) {
            let name = cut
                .video_tracks
                .iter()
                .find(|track| track.id == lane)
                .map_or("видеодорожки", |track| track.name.as_str());
            return Some(format!(
                "Снимите EDIT LOCK с дорожки «{name}», чтобы изменить связь."
            ));
        }
    }
    None
}

fn removal_problem(cut: &Timeline, scope: &Scope) -> Option<String> {
    scope
        .installed_here()
        .and_then(|pair| lock_problem(cut, pair))
}

fn attach_problem(cut: &Timeline, scope: &Scope, pair: &TrackMatte) -> Option<String> {
    if scope.occupied_elsewhere() {
        return Some(OTHER_PAIR.into());
    }
    if let Some(error) = removal_problem(cut, scope).or_else(|| lock_problem(cut, pair)) {
        return Some(error);
    }
    let Some(target) = overlay(cut, pair.target_id) else {
        return Some("Целевой клип не найден.".into());
    };
    let Some(donor) = overlay(cut, pair.donor_id) else {
        return Some("Клип-донор не найден.".into());
    };
    let Some(lane) = higher_lane(cut, target.id) else {
        return Some("Для цели нужна ещё одна дорожка V2+ прямо над ней.".into());
    };
    if cut.overlay_track(donor.id) != lane.id || target.id == donor.id {
        return Some("Выберите донора с дорожки прямо над целью.".into());
    }
    let target_lane = cut.overlay_track(target.id);
    if !lane.enabled
        || !cut
            .video_tracks
            .iter()
            .any(|track| track.id == target_lane && track.enabled)
    {
        return Some("Включите видимость обеих дорожек.".into());
    }
    for (role, clip) in [("цели", target), ("донора", donor)] {
        if clip.opacity <= 0.0 {
            return Some(format!("Непрозрачность {role} должна быть выше 0%."));
        }
    }
    if !same_span(target, donor) {
        return Some("Выровняйте начало и длительность клипов на таймлайне. Обрезки источников могут различаться.".into());
    }
    cut.validate_track_matte(pair)
        .err()
        .map(|error| format!("Пара недоступна: {error:#}"))
}

fn edit_strength(ui: &mut egui::Ui, value: &mut u16) -> bool {
    let mut next = *value;
    if ui.add(egui::DragValue::new(&mut next).range(1..=MAX_STRENGTH)
        .clamp_existing_to_range(false).speed(1.0))
        .on_hover_text("1000 ‰ = полное влияние. Чтобы отключить маску и вернуть слой донора, используйте «Сбросить».")
        .changed() && (1..=MAX_STRENGTH).contains(&next) && next != *value
    {
        *value = next;
        true
    } else {
        false
    }
}

fn panel(
    ui: &mut egui::Ui,
    cut: &Timeline,
    draft: &mut Draft,
    outside_busy: bool,
    probe: Option<(bool, u64)>,
) -> Option<Action> {
    let busy = outside_busy || probe.is_some();
    ui.set_width((ui.ctx().screen_rect().width() - 66.0).clamp(335.0, 555.0));
    ui.heading("Яркостная маска");
    let target = overlay(cut, draft.scope.target)?;
    ui.horizontal_wrapped(|ui| {
        ui.strong("Цель");
        ui.label(label_of(cut, target));
    });
    let lane = higher_lane(cut, target.id);
    ui.label(format!(
        "Интервал цели: {} — {} · {} мс",
        time(target.start_ms),
        time(target.end_ms()),
        target.duration_ms()
    ));
    if let Some(lane) = lane {
        ui.weak(format!(
            "Донор выбирается только с дорожки «{}» прямо над целью.",
            lane.name
        ));
    } else {
        ui.weak("Над целью нет соседней видеодорожки. Добавьте её и разместите на ней донор.");
    }

    let mut action = None;
    let occupied = draft.scope.occupied_elsewhere();
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        ui.strong("Донор");
        let caption = draft
            .donor
            .and_then(|id| overlay(cut, id))
            .map(|clip| label_of(cut, clip))
            .unwrap_or_else(|| "Выберите клип".to_string());
        ui.add_enabled_ui(lane.is_some() && !busy && !occupied, |ui| {
            egui::ComboBox::from_id_salt("m47.donor")
                .width(230.0)
                .height(230.0)
                .selected_text(caption)
                .show_ui(ui, |ui| {
                    let mut any = false;
                    for clip in cut.overlays.iter().filter(|clip| {
                        lane.is_some_and(|lane| cut.overlay_track(clip.id) == lane.id)
                    }) {
                        any = true;
                        let hint = if same_span(target, clip) {
                            "Интервал на таймлайне совпадает."
                        } else {
                            "Не совпадают начало или длительность; эту пару пока нельзя применить."
                        };
                        if ui
                            .selectable_value(&mut draft.donor, Some(clip.id), label_of(cut, clip))
                            .on_hover_text(format!(
                                "{hint} {} — {}",
                                time(clip.start_ms),
                                time(clip.end_ms())
                            ))
                            .changed()
                        {
                            draft.status = None;
                        }
                    }
                    if !any {
                        ui.weak("Нет клипов на соседней дорожке.");
                    }
                });
        });
    });
    if let Some(donor) = draft.donor.and_then(|id| overlay(cut, id)) {
        ui.weak(format!(
            "Интервал донора: {} — {} · {} мс",
            time(donor.start_ms),
            time(donor.end_ms()),
            donor.duration_ms()
        ));
    }

    ui.add_enabled_ui(!busy && !occupied, |ui| {
        ui.horizontal_wrapped(|ui| {
            let mut invert = matches!(draft.mode, TrackMatteMode::LumaInverted);
            if ui.checkbox(&mut invert, "Инверсия").changed() {
                draft.mode = if invert {
                    TrackMatteMode::LumaInverted
                } else {
                    TrackMatteMode::Luma
                };
                draft.status = None;
            }
            ui.label("Влияние, ‰");
            if edit_strength(ui, &mut draft.strength) {
                draft.status = None;
            }
        });
    });
    ui.weak(if matches!(draft.mode, TrackMatteMode::LumaInverted) {
        "При полном влиянии с инверсией тёмное раскрывает цель, светлое скрывает."
    } else {
        "При полном влиянии светлое раскрывает цель, тёмное скрывает."
    });
    ui.weak("Донор не виден отдельно: его яркость растягивается до цели. Положение, ширина и положительная непрозрачность донора не меняют маску.");
    ui.weak("Одна пара. Обе дорожки видимы, у обоих клипов непрозрачность выше 0%, интервалы равны. Проект v33, холст до 3840 px на сторону и 8 294 400 px.");
    ui.separator();
    let problem = draft
        .request()
        .as_ref()
        .and_then(|pair| attach_problem(cut, &draft.scope, pair));
    if occupied {
        ui.label(Rich::new(OTHER_PAIR).color(C::LIGHT_RED).small());
    } else if let Some(text) = draft.status.as_ref().or(problem.as_ref()) {
        ui.label(Rich::new(text).color(C::LIGHT_RED).small());
    } else if draft.donor.is_none() {
        ui.weak("Выберите донора: никакой клип не подставляется автоматически.");
    }
    if let Some((canceled, seconds)) = probe {
        ui.horizontal_wrapped(|ui| {
            ui.spinner();
            ui.weak(if canceled {
                "Останавливаем проверку…".to_string()
            } else {
                format!("Проверяем формат исходников… {seconds} с")
            });
            if ui
                .add_enabled(!canceled, egui::Button::new("Отменить проверку"))
                .clicked()
            {
                action = Some(Action::CancelProbe);
            }
        });
    } else if outside_busy {
        ui.weak("Дождитесь окончания текущей задачи.");
    }
    ui.horizontal_wrapped(|ui| {
        if ui.button("Закрыть").clicked() {
            action = Some(Action::Close);
        }
        let reset_reason = removal_problem(cut, &draft.scope);
        if ui
            .add_enabled(
                !busy && draft.scope.installed_here().is_some() && reset_reason.is_none(),
                egui::Button::new("Сбросить"),
            )
            .on_hover_text("Удалить сохранённую связь, чтобы донор снова отображался отдельно.")
            .on_disabled_hover_text(
                reset_reason
                    .as_deref()
                    .unwrap_or("На этой цели нет установленной маски."),
            )
            .clicked()
        {
            action = Some(Action::Reset);
        }
        let button = egui::Button::new(Rich::new("Применить").strong().color(design::MINT))
            .fill(design::MINT_DARK);
        if ui
            .add_enabled(
                !busy && problem.is_none() && draft.intent(Action::Apply).is_some(),
                button,
            )
            .clicked()
        {
            action = Some(Action::Apply);
        }
    });
    ui.weak("До применения меняется только черновик. Результат покажет обычный кадр программы.");
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matte_intent_never_replaces_unrelated_pair_and_does_not_renew_saved_value() {
        let installed = TrackMatte {
            target_id: 2,
            donor_id: 3,
            mode: TrackMatteMode::Luma,
            strength_per_mille: 667,
        };
        let mut own = Draft::new(Scope {
            path: None,
            rev: 1,
            target: 2,
            installed: Some(installed.clone()),
        });
        assert!(own.intent(Action::Close).is_none());
        assert!(own.intent(Action::Apply).is_none());
        assert!(matches!(own.intent(Action::Reset), Some(None)));
        own.strength = 500;
        assert!(
            matches!(own.intent(Action::Apply), Some(Some(value)) if value.strength_per_mille == 500 && value.donor_id == 3)
        );
        let mut other = Draft::new(Scope {
            path: None,
            rev: 1,
            target: 8,
            installed: Some(installed),
        });
        assert!(other.donor.is_none());
        assert!(other.intent(Action::Reset).is_none());
        other.donor = Some(9);
        assert!(other.intent(Action::Apply).is_none());
    }
    #[test]
    fn probe_commits_only_success_for_the_same_live_draft() {
        let scope = Scope {
            path: Some("named.kadrs".into()),
            rev: 8,
            target: 2,
            installed: None,
        };
        let mut draft = Draft::new(scope.clone());
        draft.donor = Some(3);
        let request = ProbeRequest {
            scope,
            pair: draft.request().unwrap(),
        };
        assert_eq!(
            request.outcome(Some(&draft), true, false, true),
            ProbeOutcome::Ready
        );
        assert_eq!(
            request.outcome(Some(&draft), true, false, false),
            ProbeOutcome::Failed
        );
        assert_eq!(
            request.outcome(Some(&draft), true, true, true),
            ProbeOutcome::Canceled
        );
        assert_eq!(
            request.outcome(None, true, false, true),
            ProbeOutcome::Discard
        );
        assert_eq!(
            request.outcome(Some(&draft), false, false, true),
            ProbeOutcome::Discard
        );
        draft.strength = 997;
        assert_eq!(
            request.outcome(Some(&draft), true, false, true),
            ProbeOutcome::Discard
        );
        draft.strength = 1000;
        draft.scope.rev += 1;
        assert_eq!(
            request.outcome(Some(&draft), true, false, true),
            ProbeOutcome::Discard
        );
        draft.scope.rev -= 1;
        draft.scope.path = Some("different.kadrs".into());
        assert_eq!(
            request.outcome(Some(&draft), true, false, true),
            ProbeOutcome::Discard
        );
    }

    #[test]
    fn no_input_frame_preserves_integer_matte_strength() {
        let ctx = egui::Context::default();
        let mut exact = 667;
        let mut touched = false;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| touched |= edit_strength(ui, &mut exact));
        });
        assert!(!touched);
        assert_eq!(exact, 667);
    }
}
