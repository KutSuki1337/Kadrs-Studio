use super::*;
use kadrs::recovery::{
    RecoveryAnchor, RecoveryCandidate, RecoverySource, RecoveryStaleAnchor, RecoveryStore,
};

const INTERVAL: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(250);
const MAX_ATTEMPTS: u8 = 3;

#[derive(Clone, PartialEq, Eq)]
struct Scope {
    epoch: u64,
    path: PathBuf,
    rev: u64,
    anchor: Option<RecoveryAnchor>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Auto,
    Manual,
    Check,
    Snapshot,
}
enum Work {
    Discover(bool),
    Check(Arc<RecoveryCandidate>),
    Snapshot(Timeline),
}
impl Work {
    fn kind(&self) -> Kind {
        match self {
            Self::Discover(false) => Kind::Auto,
            Self::Discover(true) => Kind::Manual,
            Self::Check(_) => Kind::Check,
            Self::Snapshot(_) => Kind::Snapshot,
        }
    }
}

enum Finished {
    Discovered(Option<RecoveryCandidate>),
    Checked(Arc<RecoveryCandidate>, bool),
    Written,
}
#[derive(Clone, Copy)]
enum Problem {
    Stale,
    Unreadable,
}
struct Running {
    scope: Scope,
    kind: Kind,
    receiver: mpsc::Receiver<std::result::Result<Finished, Problem>>,
}
struct Review {
    scope: Scope,
    candidate: Arc<RecoveryCandidate>,
    checking: bool,
}

#[derive(Default)]
pub(super) struct RecoveryUi {
    epoch: u64,
    path: Option<PathBuf>,
    anchor: Option<RecoveryAnchor>,
    discovery: Option<(Scope, bool)>,
    running: Option<Running>,
    review: Option<Review>,
    debounce: Debounce,
}

#[derive(Default)]
struct Debounce {
    due: Option<Instant>,
    completed: Option<u64>,
    suppressed: Option<u64>,
    attempt: Option<(u64, u8)>,
    stale_base: bool,
}
impl Debounce {
    fn due(&mut self, rev: u64, now: Instant) -> Option<Instant> {
        if self.stale_base || self.completed == Some(rev) || self.suppressed == Some(rev) {
            return None;
        }
        Some(*self.due.get_or_insert(now + INTERVAL))
    }

    fn started(&mut self, rev: u64) {
        let n = self
            .attempt
            .filter(|(old, _)| *old == rev)
            .map_or(0, |(_, n)| n);
        self.attempt = Some((rev, n.saturating_add(1)));
        self.due = None;
    }

    fn failed(&mut self, rev: u64, now: Instant, why: Problem) -> bool {
        if matches!(why, Problem::Stale) {
            self.stale_base = true;
            self.due = None;
            return false;
        }
        let n = self
            .attempt
            .filter(|(request, _)| *request == rev)
            .map_or(1, |(_, n)| n);
        if n >= MAX_ATTEMPTS {
            self.completed = Some(rev);
            self.due = None;
            false
        } else {
            // Bounded 30 s, then 60 s retry delay. A fresh edit restores the
            // attempt budget, never bypasses the anchor or immediately retries.
            self.due = Some(now + INTERVAL * u32::from(n));
            true
        }
    }

    fn decline(&mut self, rev: u64) {
        self.suppressed = Some(rev);
        self.due = None;
    }
}

fn check_base(store: &RecoveryStore, scope: &Scope) -> std::result::Result<(), Problem> {
    if let Some(expected) = &scope.anchor {
        let actual = store.anchor().map_err(|_| Problem::Unreadable)?;
        if &actual != expected {
            return Err(Problem::Stale);
        }
    }
    Ok(())
}

fn execute(scope: &Scope, work: Work) -> std::result::Result<Finished, Problem> {
    let store = RecoveryStore::for_project(&scope.path).map_err(|_| Problem::Unreadable)?;
    match work {
        Work::Snapshot(timeline) => {
            let anchor = scope.anchor.as_ref().ok_or(Problem::Stale)?;
            store.snapshot_anchored(anchor, &timeline).map_err(|err| {
                if err.is::<RecoveryStaleAnchor>() {
                    Problem::Stale
                } else {
                    Problem::Unreadable
                }
            })?;
            Ok(Finished::Written)
        }
        Work::Discover(allow_legacy) => {
            if !allow_legacy && scope.anchor.is_none() {
                return Err(Problem::Stale);
            }
            check_base(&store, scope)?;
            let candidate = store
                .review(allow_legacy)
                .map_err(|_| Problem::Unreadable)?;
            check_base(&store, scope)?;
            // Without a verified session anchor, only the explicitly requested
            // legacy path can ever be a candidate, and it's marked as such.
            Ok(Finished::Discovered(candidate.filter(|found| {
                if found.source == RecoverySource::Legacy {
                    allow_legacy
                } else {
                    scope.anchor.is_some()
                }
            })))
        }
        Work::Check(candidate) => {
            if scope.anchor.is_none() && candidate.source != RecoverySource::Legacy {
                return Err(Problem::Stale);
            }
            check_base(&store, scope)?;
            let accepted = store.recheck(&candidate).map_err(|_| Problem::Unreadable)?;
            check_base(&store, scope)?;
            Ok(Finished::Checked(candidate, accepted))
        }
    }
}

impl Studio {
    // Open/Save supplies the exact source-byte identity. It is never learned
    // from whatever happens to be on disk when an autosave thread wakes up.
    pub(super) fn recovery_set_anchor(&mut self, anchor: Option<RecoveryAnchor>, opened: bool) {
        let state = &mut self.recovery15;
        state.epoch = state.epoch.wrapping_add(1);
        state.path = self.file.clone();
        state.anchor = anchor;
        state.discovery = None;
        state.review = None;
        state.debounce = Debounce::default();
        // Keep a previous in-flight worker fenced until its reply is polled.
        if opened && self.recovery15.anchor.is_some() {
            if let Some(scope) = self.recovery_scope() {
                self.recovery15.discovery = Some((scope, false));
            }
        }
    }

    pub(super) fn recovery_busy(&self) -> bool {
        self.recovery15.running.is_some()
    }

    pub(super) fn recovery_blocks_editor(&self) -> bool {
        self.recovery15.review.is_some()
    }

    fn recovery_scope(&self) -> Option<Scope> {
        let state = &self.recovery15;
        let path = state.path.as_ref()?;
        (self.file.as_ref() == Some(path)).then(|| Scope {
            epoch: state.epoch,
            path: path.clone(),
            rev: self.rev,
            anchor: state.anchor.clone(),
        })
    }

    fn recovery_is_session(&self, scope: &Scope) -> bool {
        let state = &self.recovery15;
        !self.closing
            && !self.exiting
            && self.file.as_ref() == Some(&scope.path)
            && state.path.as_ref() == Some(&scope.path)
            && state.epoch == scope.epoch
            && state.anchor == scope.anchor
    }

    fn recovery_is_current(&self, scope: &Scope) -> bool {
        self.recovery_is_session(scope) && self.rev == scope.rev && self.pending.is_none()
    }

    fn recovery_spawn(
        &mut self,
        ctx: &egui::Context,
        scope: Scope,
        work: Work,
    ) -> std::result::Result<(), Problem> {
        debug_assert!(!self.recovery_busy());
        let kind = work.kind();
        let (sender, receiver) = mpsc::channel();
        let worker_scope = scope.clone();
        let wake = ctx.clone();
        thread::Builder::new()
            .name("kadrs-recovery".into())
            .spawn(move || {
                let _ = sender.send(execute(&worker_scope, work));
                wake.request_repaint();
            })
            .map_err(|_| Problem::Unreadable)?;
        self.recovery15.running = Some(Running {
            scope,
            kind,
            receiver,
        });
        ctx.request_repaint_after(POLL);
        Ok(())
    }

    pub(super) fn recovery_tick(&mut self, ctx: &egui::Context) {
        // Called even during Quit so completed workers always release busy.
        self.recovery_poll(ctx);
        if self.closing
            || self.exiting
            || self.pending.is_some()
            || self.recovery15.review.is_some()
            || self.recovery15.discovery.is_some()
        {
            return;
        }
        let Some(scope) = self
            .recovery_scope()
            .filter(|s| s.anchor.is_some() && self.dirty())
        else {
            self.recovery15.debounce.due = None;
            return;
        };
        let now = Instant::now();
        let Some(due) = self.recovery15.debounce.due(scope.rev, now) else {
            return;
        };
        if now < due {
            ctx.request_repaint_after(due - now);
            return;
        }
        if self.recovery_busy() {
            ctx.request_repaint_after(POLL);
            return;
        }
        self.recovery15.debounce.started(scope.rev);
        let rev = scope.rev;
        if let Err(why) = self.recovery_spawn(ctx, scope, Work::Snapshot(self.cut.clone())) {
            self.recovery_snapshot_problem(ctx, rev, why);
        }
    }

    pub(super) fn recover_from_autosave(&mut self) {
        if self.recovery15.review.is_some() || self.pending.is_some() {
            return;
        }
        let Some(scope) = self.recovery_scope() else {
            self.note("Сначала откройте именованный проект.");
            return;
        };
        self.recovery15.discovery = Some((scope, true));
        self.note("Проверяем автосохранение…");
    }

    fn recovery_snapshot_problem(&mut self, ctx: &egui::Context, rev: u64, why: Problem) {
        let retry = self.recovery15.debounce.failed(rev, Instant::now(), why);
        self.err(match (why, retry) {
            (Problem::Stale, _) => "Автосохранение остановлено: файл проекта изменился. Откройте сохранённую версию заново или явно сохраните текущую.",
            (_, true) => "Автосохранение не записано. Попробуем ещё раз; основной файл не менялся.",
            _ => "Автосохранение не записано. Основной файл не менялся; проверьте доступ и место на диске.",
        });
        if let Some(due) = self.recovery15.debounce.due {
            ctx.request_repaint_after(due.saturating_duration_since(Instant::now()));
        }
    }

    fn recovery_poll(&mut self, ctx: &egui::Context) {
        let Some(running) = self.recovery15.running.as_ref() else {
            return;
        };
        let result = match running.receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Disconnected) => Err(Problem::Unreadable),
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(POLL);
                return;
            }
        };
        let Running { scope, kind, .. } = self
            .recovery15
            .running
            .take()
            .expect("waited for recovery worker");
        if !self.recovery_is_session(&scope) {
            return;
        }
        if kind == Kind::Snapshot {
            match result {
                Ok(Finished::Written) => self.recovery15.debounce.completed = Some(scope.rev),
                Err(why) => self.recovery_snapshot_problem(ctx, scope.rev, why),
                _ => {}
            }
            return;
        }
        if !self.recovery_is_current(&scope) {
            return;
        }
        match result {
            Ok(Finished::Discovered(Some(candidate))) if candidate.timeline != self.cut => {
                // A manual request queued behind startup may ask to widen the
                // search to legacy, but an already discovered valid v2 wins.
                self.recovery15.discovery = None;
                self.recovery15.review = Some(Review {
                    scope,
                    candidate: Arc::new(candidate),
                    checking: false,
                });
            }
            Ok(Finished::Discovered(_)) if kind == Kind::Manual => {
                self.note("Нет другого проверенного автосохранения для этого проекта.");
            }
            Ok(Finished::Checked(candidate, accepted)) => {
                let still_offered = self.recovery15.review.as_ref().is_some_and(|offer| {
                    offer.checking
                        && scope == offer.scope
                        && Arc::ptr_eq(&offer.candidate, &candidate)
                });
                if !still_offered {
                    return;
                }
                self.recovery15.review = None;
                if accepted {
                    self.recovery_apply(&candidate.timeline);
                } else {
                    self.err("Сохранённый проект или снимок изменился. Восстановление не применено; проверьте автосохранение заново.");
                }
            }
            Err(why)
                if kind != Kind::Check
                    || self
                        .recovery15
                        .review
                        .as_ref()
                        .is_some_and(|offer| offer.checking && scope == offer.scope) =>
            {
                if kind == Kind::Check {
                    self.recovery15.review = None;
                }
                self.err(match why {
                    Problem::Stale => "Файл проекта изменился. Восстановление не применено.",
                    Problem::Unreadable => "Не удалось проверить автосохранение. Текущий монтаж и основной файл не затронуты.",
                });
            }
            _ => {}
        }
    }

    fn recovery_apply(&mut self, timeline: &Timeline) {
        if timeline == &self.cut {
            self.note("Этот снимок уже открыт.");
            return;
        }
        let timeline = timeline.clone();
        if self
            .mutate(move |cut| {
                *cut = timeline;
                Ok(())
            })
            .is_none()
        {
            return;
        }
        let assets = self
            .cut
            .base
            .clips
            .iter()
            .map(|clip| Asset::Video(clip.media.clone()))
            .chain(
                self.cut
                    .overlays
                    .iter()
                    .map(|clip| Asset::Video(clip.media.clone())),
            )
            .chain(
                self.cut
                    .audio
                    .iter()
                    .map(|clip| Asset::Audio(clip.path.clone(), clip.source_duration_ms)),
            )
            .collect::<Vec<_>>();
        self.choice = None;
        self.sync_edit();
        for asset in assets {
            self.remember(asset);
        }
        self.note("Снимок открыт в редакторе. Основной проект не изменён. Ctrl+Z отменяет восстановление.");
    }

    pub(super) fn recovery_review_ui(&mut self, ctx: &egui::Context) {
        if self
            .recovery15
            .review
            .as_ref()
            .is_some_and(|offer| !self.recovery_is_current(&offer.scope))
        {
            self.recovery15.review = None;
        }
        if !self.recovery_busy() && self.recovery15.review.is_none() {
            if let Some((scope, allow_legacy)) = self.recovery15.discovery.take() {
                if self.recovery_is_current(&scope)
                    && self
                        .recovery_spawn(ctx, scope, Work::Discover(allow_legacy))
                        .is_err()
                {
                    self.err("Не удалось запустить проверку автосохранения. Проект не изменён.");
                }
            }
        }
        let Some(offer) = self.recovery15.review.as_ref() else {
            return;
        };
        let available = !self.recovery_busy()
            && self.progress.is_none()
            && !self.branch_busy()
            && !self.autocut_write_busy()
            && !self.auto_caption_busy();
        let response = egui::Modal::new(egui::Id::new("kadrs.recovery.review"))
            .frame(
                egui::Frame::popup(&ctx.style())
                    .fill(design::PANEL)
                    .stroke(Stroke::new(1.0_f32, design::LINE))
                    .corner_radius(6_u8)
                    .inner_margin(16),
            )
            .backdrop_color(C::from_black_alpha(157))
            .show(ctx, |ui| recovery_panel(ui, offer, &self.cut, available));
        let close = response.should_close();
        match response.inner.or_else(|| close.then_some(Answer::Decline)) {
            Some(Answer::Decline) => {
                self.recovery15.review = None;
                self.recovery15.discovery = None;
                self.recovery15.debounce.decline(self.rev);
                self.note("Монтаж оставлен без изменений. Файлы автосохранения не удалены.");
            }
            Some(Answer::Apply) if available => {
                let candidate = offer.candidate.clone();
                let scope = offer.scope.clone();
                if self
                    .recovery_spawn(ctx, scope, Work::Check(candidate))
                    .is_ok()
                {
                    if let Some(offer) = self.recovery15.review.as_mut() {
                        offer.checking = true;
                    }
                } else {
                    self.err("Не удалось запустить повторную проверку. Снимок не применён.");
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
enum Answer {
    Decline,
    Apply,
}

fn recovery_panel(
    ui: &mut egui::Ui,
    offer: &Review,
    active: &Timeline,
    available: bool,
) -> Option<Answer> {
    let width = (ui.ctx().screen_rect().width() - 70.0).clamp(335.0, 545.0);
    ui.set_width(width);
    ui.heading("Найдены несохранённые правки");
    ui.label(Rich::new(name(&offer.scope.path)).strong());
    match offer.candidate.source {
        RecoverySource::Journal => {
            ui.weak(format!("Поколение {}", offer.candidate.generation));
        }
        RecoverySource::Prior => {
            ui.label(
                Rich::new(format!(
                    "Запасной снимок · поколение {}. Актуальный слот не прошёл проверку.",
                    offer.candidate.generation
                ))
                .color(GOLD),
            );
        }
        RecoverySource::Legacy => {
            ui.label(Rich::new("Старое автосохранение v1: нет контрольной суммы снимка и связи с точной старой копией проекта.").color(GOLD));
        }
    }
    ui.separator();
    let snapshot = &offer.candidate.timeline;
    egui::Grid::new("kadrs.recovery.counts")
        .striped(true)
        .num_columns(3)
        .spacing([12.0, 3.0])
        .show(ui, |ui| {
            ui.weak("Состав");
            ui.strong("Сейчас в редакторе");
            ui.strong("Снимок");
            ui.end_row();
            ui.label("Длительность");
            ui.monospace(time(active.duration_ms()));
            ui.monospace(time(snapshot.duration_ms()));
            ui.end_row();
            for (label, before, after) in [
                (
                    "Клипы V1",
                    active.base.clips.len(),
                    snapshot.base.clips.len(),
                ),
                ("Слои видео", active.overlays.len(), snapshot.overlays.len()),
                ("Аудиоклипы", active.audio.len(), snapshot.audio.len()),
                (
                    "Титры / субтитры",
                    active.titles.len() + active.captions.len(),
                    snapshot.titles.len() + snapshot.captions.len(),
                ),
                (
                    "3D-клипы",
                    active.scene_clips.len(),
                    snapshot.scene_clips.len(),
                ),
                (
                    "Бит-метки / Impact",
                    active.beat_markers.len() + active.impact_pulses.len(),
                    snapshot.beat_markers.len() + snapshot.impact_pulses.len(),
                ),
            ] {
                ui.label(label);
                ui.monospace(before.to_string());
                ui.monospace(after.to_string());
                ui.end_row();
            }
        });
    ui.separator();
    ui.weak("Это проверка состава, не предпросмотр видео. Восстановление заменит текущий монтаж в памяти одним шагом с возможностью отмены. Проект, исходники и ветки не записываются.");
    let mut answer = None;
    ui.horizontal_wrapped(|ui| {
        if ui
            .button("Оставить сохранённое")
            .on_hover_text("Не применять снимок и ничего не удалять.")
            .clicked()
        {
            answer = Some(Answer::Decline);
        }
        let apply = egui::Button::new(
            Rich::new("Восстановить в редактор")
                .strong()
                .color(design::MINT),
        )
        .fill(design::MINT_DARK);
        if ui
            .add_enabled(available && !offer.checking, apply)
            .clicked()
        {
            answer = Some(Answer::Apply);
        }
        if offer.checking {
            ui.spinner();
            ui.weak("Повторно проверяем снимок…");
        }
    });
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autosave_coalesces_dirty_revisions_and_retries_with_a_bound() {
        let now = Instant::now();
        let mut schedule = Debounce::default();
        assert_eq!(schedule.due(3, now), Some(now + INTERVAL));
        assert_eq!(
            schedule.due(4, now + Duration::from_secs(10)),
            Some(now + INTERVAL)
        );
        schedule.started(4);
        assert!(schedule.failed(4, now + INTERVAL, Problem::Unreadable));
        assert_eq!(schedule.due(4, now + INTERVAL), Some(now + INTERVAL * 2));
        schedule.started(4);
        assert!(schedule.failed(4, now + INTERVAL * 2, Problem::Unreadable));
        assert_eq!(
            schedule.due(4, now + INTERVAL * 2),
            Some(now + INTERVAL * 4)
        );
        schedule.started(4);
        assert!(!schedule.failed(4, now + INTERVAL * 4, Problem::Unreadable));
        assert!(schedule.due(4, now + INTERVAL * 10).is_none());
        assert_eq!(
            schedule.due(5, now + INTERVAL * 10),
            Some(now + INTERVAL * 11)
        );
        schedule.started(5);
        assert!(!schedule.failed(5, now + INTERVAL * 11, Problem::Stale));
        assert!(schedule.due(6, now + INTERVAL * 20).is_none());
    }

    #[test]
    fn worker_reviews_published_bytes_only_and_refuses_a_changed_base() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("named.kadrs");
        let mut current = Timeline::default();
        current.titles.push(Title {
            id: 1,
            start_ms: 0,
            end_ms: 1000,
            x: 0.1,
            y: 0.2,
            size: 0.1,
            text: "BASE-A".into(),
            color: [255; 3],
        });
        current.save(&path)?;
        let bytes = std::fs::read(&path)?;
        let scope = Scope {
            epoch: 1,
            rev: 5,
            anchor: Some(RecoveryStore::for_project(&path)?.anchor()?),
            path: path.clone(),
        };
        assert!(matches!(
            execute(&scope, Work::Discover(false)),
            Ok(Finished::Discovered(None))
        ));
        let mut candidate = current.clone();
        candidate.titles[0].text = "UNSAVED".into();
        assert!(matches!(
            execute(&scope, Work::Snapshot(candidate.clone())),
            Ok(Finished::Written)
        ));
        let Ok(Finished::Discovered(Some(review))) = execute(&scope, Work::Discover(false)) else {
            panic!("automatic review should offer the journal");
        };
        assert_eq!(review.timeline, candidate);
        let review = Arc::new(review);
        assert!(matches!(
            execute(&scope, Work::Check(review.clone())),
            Ok(Finished::Checked(_, true))
        ));
        assert_eq!(std::fs::read(&path)?, bytes);
        current.titles[0].text = "BASE-B".into();
        current.save(&path)?;
        assert_eq!(std::fs::metadata(&path)?.len(), bytes.len() as u64);
        assert!(matches!(
            execute(&scope, Work::Check(review)),
            Err(Problem::Stale)
        ));
        assert!(matches!(
            execute(&scope, Work::Snapshot(candidate)),
            Err(Problem::Stale)
        ));
        Ok(())
    }

    #[test]
    fn declining_suppresses_writes_until_the_next_edit() {
        let now = Instant::now();
        let mut schedule = Debounce::default();
        assert!(schedule.due(10, now).is_some());
        schedule.decline(10);
        assert!(schedule.due(10, now + INTERVAL * 5).is_none());
        assert_eq!(
            schedule.due(11, now + INTERVAL * 5),
            Some(now + INTERVAL * 6)
        );
    }
}
