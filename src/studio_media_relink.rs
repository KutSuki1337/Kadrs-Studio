//! Explicit byte-identity pin and local missing-original relink for a V1 clip or a complete split group.
use super::*;
use kadrs::{
    media_relink_group_source::prove_relink_group_candidate,
    media_relink_identity::{RelinkGroupPin, RelinkPin},
    media_relink_source::{measure_relink_source, require_missing_original, RelinkWitness},
};
use std::{
    future::Future,
    io::ErrorKind,
    task::{Context as TaskContext, Poll, Wake, Waker},
};

#[derive(Default)]
pub(super) struct RelinkUi {
    draft: Option<Session>,
    worker: Option<Worker>,
    generation: u64,
}

impl RelinkUi {
    pub(super) fn is_open(&self) -> bool {
        self.draft.is_some()
    }

    fn cancel_worker(&self) {
        if let Some(worker) = &self.worker {
            worker.cancel.store(true, Ordering::Release);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Scope {
    generation: u64,
    project: Option<PathBuf>,
    rev: u64,
    id: u64,
    media: Media,
    pin: Option<RelinkPin>,
    saved: bool,
    group: Option<GroupScope>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct GroupScope {
    pin: Option<RelinkGroupPin>,
    ids: Vec<u64>,
    items: Vec<GroupItem>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct GroupItem {
    id: u64,
    program: [u64; 2],
    source: [u64; 2],
}

impl Scope {
    fn current(&self, app: &Studio) -> bool {
        self.project.as_deref().map(Path::as_os_str) == app.file.as_deref().map(Path::as_os_str)
            && self.rev == app.rev
            && app.choice == Some(Selection::Video(self.id))
            && self.pin == app.cut.source_relink_pin
            && self.saved
                == if self.group.is_some() {
                    saved_group_pin_matches(app)
                } else {
                    saved_pin_matches(app)
                }
            && self
                .group
                .as_ref()
                .is_none_or(|group| group.pin == app.cut.source_relink_group_pin)
            && app.cut.base.clips.iter().any(|clip| {
                clip.id == self.id
                    && clip.media == self.media
                    && same_locator(&clip.media.path, &self.media.path)
            })
    }

    fn group_pinned_here(&self) -> Option<&RelinkGroupPin> {
        self.group
            .as_ref()?
            .pin
            .as_ref()
            .filter(|pin| pin.clip_ids.binary_search(&self.id).is_ok())
    }

    fn group_locate_pin(&self) -> Option<&RelinkGroupPin> {
        let group = self.group.as_ref()?;
        let pin = self.group_pinned_here()?;
        (self.saved && pin.clip_ids == group.ids).then_some(pin)
    }

    fn group_targets_current(&self, app: &Studio) -> bool {
        self.group.as_ref().is_none_or(|group| {
            app.cut
                .source_relink_group_targets(self.id)
                .is_ok_and(|(old, ids)| {
                    same_locator(&old, &self.media.path)
                        && ids == group.ids
                        && group.items.len() == ids.len()
                })
        })
    }

    fn pinned_here(&self) -> Option<&RelinkPin> {
        self.pin.as_ref().filter(|pin| pin.clip_id == self.id)
    }

    fn pin_is_elsewhere(&self) -> bool {
        self.pin.as_ref().is_some_and(|pin| pin.clip_id != self.id)
    }
}

fn same_locator(left: &Path, right: &Path) -> bool {
    left.as_os_str() == right.as_os_str()
}

fn saved_pin_matches(app: &Studio) -> bool {
    app.file.is_some()
        && app.cut.source_relink_pin.is_some()
        && app.cut.source_relink_pin == app.saved.source_relink_pin
}

fn saved_group_pin_matches(app: &Studio) -> bool {
    app.file.is_some()
        && app.cut.source_relink_group_pin.is_some()
        && app.cut.source_relink_group_pin == app.saved.source_relink_group_pin
}

#[derive(Default)]
enum Original {
    #[default]
    Unchecked,
    Present,
    Missing,
    Unavailable(String),
}

struct Session {
    scope: Scope,
    eligibility_error: Option<String>,
    original: Original,
    review: Option<Review>,
    notice: Option<(String, bool)>,
}

enum Review {
    Pin(RelinkWitness),
    Locate(RelinkWitness),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Inspect,
    Pin,
    Locate,
}

#[derive(Clone, Copy)]
enum Action {
    Inspect,
    Pin,
    Locate,
    UseReview,
    RejectReview,
    Clear,
    CancelWork,
    Close,
}

impl Session {
    fn permits(&self, action: Action, busy: bool) -> bool {
        if let Some(group) = &self.scope.group {
            return self.permits_group(group, action, busy);
        }
        match action {
            Action::Close => true,
            Action::CancelWork => busy,
            _ if busy => false,
            Action::Inspect => true,
            Action::Pin => {
                self.review.is_none()
                    && self.eligibility_error.is_none()
                    && matches!(self.original, Original::Present)
                    && self.scope.pin.is_none()
            }
            Action::Locate => {
                self.review.is_none()
                    && self.eligibility_error.is_none()
                    && matches!(self.original, Original::Missing)
                    && self.scope.saved
                    && self.scope.pinned_here().is_some()
            }
            Action::UseReview => self.eligibility_error.is_none() && self.review.is_some(),
            Action::RejectReview => self.review.is_some(),
            Action::Clear => self.scope.pinned_here().is_some(),
        }
    }

    fn permits_group(&self, group: &GroupScope, action: Action, busy: bool) -> bool {
        match action {
            Action::Close => true,
            Action::CancelWork => busy,
            _ if busy => false,
            Action::Inspect => true,
            Action::Pin => {
                self.review.is_none()
                    && self.eligibility_error.is_none()
                    && group.ids.len() >= 2
                    && matches!(self.original, Original::Present)
                    && group.pin.is_none()
                    && self.scope.pin.is_none()
            }
            Action::Locate => {
                self.review.is_none()
                    && self.eligibility_error.is_none()
                    && matches!(self.original, Original::Missing)
                    && self.scope.group_locate_pin().is_some()
            }
            Action::UseReview => {
                self.eligibility_error.is_none()
                    && match self.review.as_ref() {
                        Some(Review::Pin(_)) => group.pin.is_none() && self.scope.pin.is_none(),
                        Some(Review::Locate(_)) => self.scope.group_locate_pin().is_some(),
                        None => false,
                    }
            }
            Action::RejectReview => self.review.is_some(),
            Action::Clear => self.scope.group_pinned_here().is_some(),
        }
    }
}

struct Worker {
    scope: Scope,
    kind: Kind,
    cancel: Arc<AtomicBool>,
    choosing: Arc<AtomicBool>,
    started: Instant,
    rx: mpsc::Receiver<Result<Reply>>,
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

enum Reply {
    Inspected(Original),
    Reviewed(Review),
    NoFile,
}

impl Studio {
    pub(super) fn media_relink_open(&mut self, id: u64) {
        self.media_relink_open_mode(id, false);
    }

    pub(super) fn media_relink_group_open(&mut self, id: u64) {
        self.media_relink_open_mode(id, true);
    }

    fn media_relink_open_mode(&mut self, id: u64, group_mode: bool) {
        if self.media_relink.is_open()
            || self.media_relink_busy()
            || self.media_relink_blocked()
            || self.choice != Some(Selection::Video(id))
        {
            return;
        }
        let Some(media) = self
            .cut
            .base
            .clips
            .iter()
            .find(|clip| clip.id == id)
            .map(|clip| clip.media.clone())
        else {
            return;
        };
        let (group, eligibility_error, saved) = if group_mode {
            let listing = (|| {
                let (old, ids) = self.cut.source_relink_group_targets(id)?;
                if !same_locator(&old, &media.path) {
                    bail!("Прежний исходный путь выбранной группы не совпадает с путём клипа.");
                }
                let mut items: Vec<_> = self
                    .cut
                    .video_spans()
                    .into_iter()
                    .filter_map(|span| {
                        let clip = self.cut.base.clips.get(span.index)?;
                        ids.binary_search(&clip.id).is_ok().then_some(GroupItem {
                            id: clip.id,
                            program: [span.start_ms, span.end_ms],
                            source: [clip.in_ms, clip.out_ms],
                        })
                    })
                    .collect();
                items.sort_unstable_by_key(|item| item.id);
                if !items.iter().map(|item| item.id).eq(ids.iter().copied()) {
                    bail!("Не удалось получить диапазоны всех клипов одной группы.");
                }
                Ok((ids, items))
            })();
            let (ids, items, error) = match listing {
                Ok((ids, items)) => (ids, items, None),
                Err(error) => (Vec::new(), Vec::new(), Some(brief(&error))),
            };
            (
                Some(GroupScope {
                    pin: self.cut.source_relink_group_pin.clone(),
                    ids,
                    items,
                }),
                error,
                saved_group_pin_matches(self),
            )
        } else {
            (
                None,
                self.cut
                    .source_relink_target(id)
                    .err()
                    .map(|error| brief(&error)),
                saved_pin_matches(self),
            )
        };
        self.stop();
        self.media_relink.generation = self.media_relink.generation.wrapping_add(1);
        self.media_relink.draft = Some(Session {
            scope: Scope {
                generation: self.media_relink.generation,
                project: self.file.clone(),
                rev: self.rev,
                id,
                media,
                pin: self.cut.source_relink_pin.clone(),
                saved,
                group,
            },
            eligibility_error,
            original: Original::Unchecked,
            review: None,
            notice: None,
        });
    }

    pub(super) fn media_relink_close(&mut self) {
        self.media_relink.cancel_worker();
        self.media_relink.draft = None;
    }

    pub(super) fn media_relink_busy(&self) -> bool {
        self.media_relink.worker.is_some()
    }

    fn media_relink_blocked(&self) -> bool {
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

    pub(super) fn media_relink_tick(&mut self, ctx: &egui::Context) {
        if self.media_relink_blocked() || ctx.input(|input| input.viewport().close_requested()) {
            self.media_relink_close();
        } else if self
            .media_relink
            .draft
            .as_ref()
            .is_some_and(|draft| !draft.scope.current(self))
        {
            self.media_relink_close();
            self.note("Выбор или монтаж изменился. Проверка исходника закрыта без применения.");
        }

        let Some(worker) = self.media_relink.worker.as_ref() else {
            return;
        };
        let result = match worker.rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(125));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Фоновая проверка завершилась без ответа"))
            }
        };
        let worker = self
            .media_relink
            .worker
            .take()
            .expect("pending local relink job");
        if worker.cancel.load(Ordering::Acquire)
            || self.media_relink_blocked()
            || !worker.scope.current(self)
        {
            return;
        }
        if matches!(result, Ok(Reply::Reviewed(_))) && !worker.scope.group_targets_current(self) {
            self.media_relink_close();
            self.note("Группа исходника изменилась. Проверка закрыта без применения.");
            return;
        }
        let Some(draft) = self
            .media_relink
            .draft
            .as_mut()
            .filter(|draft| draft.scope == worker.scope)
        else {
            return;
        };
        match result {
            Ok(Reply::Inspected(state)) => draft.original = state,
            Ok(Reply::Reviewed(review)) => draft.review = Some(review),
            Ok(Reply::NoFile) => {
                draft.notice = Some(("Файл не выбран. Проект не изменён.".into(), false))
            }
            Err(error) if worker.kind == Kind::Inspect => {
                draft.original = Original::Unavailable(brief(&error))
            }
            Err(error) => {
                draft.notice = Some((format!("Проверка не пройдена: {}", brief(&error)), true))
            }
        }
        ctx.request_repaint();
    }

    pub(super) fn media_relink_window(&mut self, ctx: &egui::Context) {
        if self.media_relink_blocked()
            || self
                .media_relink
                .draft
                .as_ref()
                .is_some_and(|draft| !draft.scope.current(self))
        {
            self.media_relink_close();
            return;
        }
        if self
            .media_relink
            .draft
            .as_ref()
            .is_some_and(|draft| matches!(draft.original, Original::Unchecked))
            && !self.media_relink_busy()
        {
            self.media_relink_start(ctx, Kind::Inspect);
        }
        let busy = self.media_relink.worker.as_ref().map(|worker| {
            (
                worker.kind,
                worker.choosing.load(Ordering::Acquire),
                worker.cancel.load(Ordering::Acquire),
                worker.started.elapsed().as_secs(),
            )
        });
        let Some(draft) = &self.media_relink.draft else {
            return;
        };
        let width = (ctx.screen_rect().width() - 48.0).clamp(310.0, 590.0);
        let group = draft.scope.group.as_ref();
        let dialog = if group.is_some() {
            "kadrs.media-relink.group.v67"
        } else {
            "kadrs.media-relink.v66"
        };
        let max_rows = (ctx.screen_rect().height() - 460.0).clamp(102.0, 205.0);
        let response = egui::Modal::new(egui::Id::new(dialog))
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
                if let Some(group) = group {
                    panel_group(ui, draft, group, busy, max_rows)
                } else {
                    panel(ui, draft, busy)
                }
            });
        if let Some(action) = response
            .should_close()
            .then_some(Action::Close)
            .or(response.inner)
        {
            self.media_relink_action(ctx, action);
            ctx.request_repaint();
        }
    }

    fn media_relink_action(&mut self, ctx: &egui::Context, action: Action) {
        let Some(draft) = &self.media_relink.draft else {
            return;
        };
        if !draft.scope.current(self) || self.media_relink_blocked() {
            self.media_relink_close();
            return;
        }
        if !draft.permits(action, self.media_relink_busy()) {
            return;
        }
        if matches!(action, Action::Pin | Action::Locate | Action::UseReview)
            && !draft.scope.group_targets_current(self)
        {
            self.media_relink_close();
            self.note("Группа исходника изменилась. Проверка закрыта без применения.");
            return;
        }
        match action {
            Action::Close => self.media_relink_close(),
            Action::CancelWork => {
                self.media_relink.cancel_worker();
                if let Some(draft) = &mut self.media_relink.draft {
                    // Do not automatically repeat a canceled opener/inspection.
                    if matches!(draft.original, Original::Unchecked) {
                        draft.original = Original::Unavailable("Проверка наличия отменена.".into());
                    }
                    draft.review = None;
                    draft.notice = Some(("Проверка отменена. Проект не изменён.".into(), false));
                }
            }
            Action::Inspect => self.media_relink_start(ctx, Kind::Inspect),
            Action::Pin => self.media_relink_start(ctx, Kind::Pin),
            Action::Locate => self.media_relink_start(ctx, Kind::Locate),
            Action::RejectReview => {
                if let Some(draft) = &mut self.media_relink.draft {
                    draft.review = None;
                    draft.notice = Some(("Проверка отклонена. Проект не изменён.".into(), false));
                }
            }
            Action::Clear => self.media_relink_clear(),
            Action::UseReview => self.media_relink_apply(),
        }
    }

    fn media_relink_start(&mut self, ctx: &egui::Context, kind: Kind) {
        if self.media_relink_busy() {
            return;
        }
        let Some(draft) = &mut self.media_relink.draft else {
            return;
        };
        draft.review = None;
        draft.notice = None;
        let scope = draft.scope.clone();
        let work = scope.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = cancel.clone();
        #[cfg(debug_assertions)]
        let chosen_path = if kind == Kind::Locate && self.qa.is_some() {
            std::env::var_os("KADRS_QA_RELINK_PATH").map(PathBuf::from)
        } else {
            None
        };
        #[cfg(not(debug_assertions))]
        let chosen_path: Option<PathBuf> = None;
        let choosing = Arc::new(AtomicBool::new(
            kind == Kind::Locate && chosen_path.is_none(),
        ));
        let worker_choosing = choosing.clone();
        let wake = ctx.clone();
        let (tx, rx) = mpsc::channel();
        let launched = thread::Builder::new()
            .name("kadrs-local-relink".into())
            .spawn(move || {
                let result = run(kind, &work, &token, chosen_path, &worker_choosing, &wake);
                let _ = tx.send(result);
                wake.request_repaint();
            });
        match launched {
            Ok(_) => {
                self.media_relink.worker = Some(Worker {
                    scope,
                    kind,
                    cancel,
                    choosing,
                    started: Instant::now(),
                    rx,
                });
                ctx.request_repaint_after(Duration::from_millis(125));
            }
            Err(error) => {
                let detail = format!("Не удалось запустить проверку: {error}");
                if kind == Kind::Inspect {
                    draft.original = Original::Unavailable(detail);
                } else {
                    draft.notice = Some((detail, true));
                }
            }
        }
    }

    fn media_relink_clear(&mut self) {
        let group = self
            .media_relink
            .draft
            .as_ref()
            .is_some_and(|draft| draft.scope.group.is_some());
        if self
            .mutate(|cut| {
                if group {
                    cut.set_source_relink_group_pin(None)
                } else {
                    cut.set_source_relink_pin(None)
                }
            })
            .is_some()
        {
            self.media_relink_close();
            self.sync_edit();
            self.note(if group {
                "Отпечаток группы снят. Ctrl+Z отменяет правку."
            } else {
                "Отпечаток исходника снят. Ctrl+Z отменяет правку."
            });
        } else {
            self.media_relink_status(self.note.0.clone(), true);
        }
    }

    fn media_relink_status(&mut self, message: impl Into<String>, error: bool) {
        if let Some(draft) = &mut self.media_relink.draft {
            draft.notice = Some((message.into(), error));
        }
    }

    fn media_relink_apply(&mut self) {
        let Some(draft) = &mut self.media_relink.draft else {
            return;
        };
        let Some(review) = draft.review.take() else {
            return;
        };
        let scope = draft.scope.clone();
        let result = match (scope.group.as_ref(), review) {
            (Some(group), Review::Pin(proof)) => proof.revalidate().and_then(|_| {
                let pin = RelinkGroupPin { clip_ids: group.ids.clone(), fingerprint: proof.fingerprint().clone() };
                self.mutate(move |cut| cut.set_source_relink_group_pin(Some(pin)))
                    .ok_or_else(|| anyhow::anyhow!("{}", self.note.0))
            }).map(|_| "Отпечаток всей группы применён. Сохраните проект в формате v42."),
            (Some(group), Review::Locate(proof)) =>
                self.commit_media_relink_group(&scope.media.path, &group.ids, &proof)
                    .map(|_| "Группа восстановлена целиком. Program обновляется; один Ctrl+Z вернёт все прежние пути."),
            (None, Review::Pin(proof)) => proof.revalidate()
                .and_then(|_| {
                    let pin = RelinkPin { clip_id: scope.id, fingerprint: proof.fingerprint().clone() };
                    self.mutate(move |cut| cut.set_source_relink_pin(Some(pin)))
                        .ok_or_else(|| anyhow::anyhow!("{}", self.note.0))
                })
                .map(|_| "Отпечаток исходника применён. Сохраните проект, чтобы оставить его для будущего восстановления."),
            (None, Review::Locate(proof)) => self.commit_media_relink(scope.id, &scope.media.path, &proof)
                .map(|_| "Исходник восстановлен по точному совпадению. Program обновляется; Ctrl+Z вернёт старый путь."),
        };
        match result {
            Ok(note) => {
                self.media_relink_close();
                self.sync_edit();
                self.note(note);
            }
            Err(error) => {
                self.media_relink_status(format!("Ничего не изменено: {}", brief(&error)), true)
            }
        }
    }
}

fn run(
    kind: Kind,
    scope: &Scope,
    cancel: &AtomicBool,
    chosen_path: Option<PathBuf>,
    choosing: &AtomicBool,
    repaint: &egui::Context,
) -> Result<Reply> {
    check_cancel(cancel)?;
    match kind {
        Kind::Inspect => {
            let state = match std::fs::symlink_metadata(&scope.media.path) {
                Ok(meta) if meta.is_file() => Original::Present,
                Ok(_) => Original::Unavailable(
                    "По старому пути не обычный файл. Ссылка или папка не заменяются.".into(),
                ),
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    require_missing_original(&scope.media.path)?;
                    Original::Missing
                }
                Err(error) => {
                    return Err(error).context("Не удалось проверить доступность исходника")
                }
            };
            check_cancel(cancel)?;
            Ok(Reply::Inspected(state))
        }
        Kind::Pin => {
            let proof = measure_relink_source(&scope.media.path, cancel)?;
            if !same_locator(proof.path(), &scope.media.path) {
                bail!("Прежний путь указывает на другой канонический адрес. Отпечаток для такого локатора не сохраняется.");
            }
            check_cancel(cancel)?;
            Ok(Reply::Reviewed(Review::Pin(proof)))
        }
        Kind::Locate if scope.group.is_some() => {
            let pin = scope
                .group_locate_pin()
                .context("Для полной группы нет подходящего заранее сохранённого отпечатка")?;
            require_missing_original(&scope.media.path)?;
            let path = chosen_path.or_else(|| choose_local(cancel));
            choosing.store(false, Ordering::Release);
            repaint.request_repaint();
            check_cancel(cancel)?;
            let Some(path) = path else {
                return Ok(Reply::NoFile);
            };
            let proof = prove_relink_group_candidate(&scope.media.path, &path, pin, cancel)?;
            check_cancel(cancel)?;
            Ok(Reply::Reviewed(Review::Locate(proof)))
        }
        Kind::Locate => {
            let pin = scope
                .pinned_here()
                .context("Для выбранного клипа нет сохранённого отпечатка")?;
            require_missing_original(&scope.media.path)?;
            let path = chosen_path.or_else(|| choose_local(cancel));
            choosing.store(false, Ordering::Release);
            repaint.request_repaint();
            check_cancel(cancel)?;
            let Some(path) = path else {
                return Ok(Reply::NoFile);
            };
            require_missing_original(&scope.media.path)?;
            let proof = measure_relink_source(&path, cancel)?;
            if proof.fingerprint() != &pin.fingerprint {
                bail!("Полное совпадение SHA-256 и размера не подтверждено. Выберите тот же исходный файл.");
            }
            require_missing_original(&scope.media.path)?;
            proof.revalidate()?;
            check_cancel(cancel)?;
            Ok(Reply::Reviewed(Review::Locate(proof)))
        }
    }
}

struct DialogWake(thread::Thread);
impl Wake for DialogWake {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

fn choose_local(cancel: &AtomicBool) -> Option<PathBuf> {
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    // Run the real system chooser on the same cancellable worker as later
    // measurement. No second parser or alternate file-import route.
    let dialog = rfd::AsyncFileDialog::new()
        .set_title("Найти тот же исходный файл")
        .pick_file();
    let mut dialog = std::pin::pin!(dialog);
    let waker = Waker::from(Arc::new(DialogWake(thread::current())));
    let mut ctx = TaskContext::from_waker(&waker);
    while !cancel.load(Ordering::Acquire) {
        match dialog.as_mut().poll(&mut ctx) {
            Poll::Ready(file) => return file.map(|file| file.path().to_path_buf()),
            Poll::Pending => thread::park_timeout(Duration::from_millis(80)),
        }
    }
    None
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Acquire) {
        bail!("Проверка отменена.");
    }
    Ok(())
}

fn brief(error: &anyhow::Error) -> String {
    let text = format!("{error:#}");
    let mut cleaned = text.chars().map(|c| if c.is_control() { ' ' } else { c });
    let mut short = cleaned.by_ref().take(250).collect::<String>();
    if cleaned.next().is_some() {
        short.push('…');
    }
    short
}

type BusyView = (Kind, bool, bool, u64);

fn panel(ui: &mut egui::Ui, draft: &Session, work: Option<BusyView>) -> Option<Action> {
    let mut action = None;
    let busy = work.is_some();
    ui.horizontal_wrapped(|ui| {
        ui.label(
            Rich::new("Исходный файл V1")
                .strong()
                .size(22.0)
                .color(design::TEXT),
        );
        ui.label(
            Rich::new(format!("КЛИП #{}", draft.scope.id))
                .strong()
                .small()
                .color(design::MINT),
        );
    });
    ui.label(Rich::new(name(&draft.scope.media.path)).strong());
    ui.weak("Ручная замена отсутствующего оригинала. Проверяется весь локальный файл; ничего не копируется.");
    ui.separator();
    match &draft.original {
        Original::Unchecked => {
            ui.weak("Проверяем прежний путь…");
        }
        Original::Present => {
            ui.label(Rich::new("Файл существует по прежнему пути").color(design::MINT));
        }
        Original::Missing => {
            ui.label(Rich::new("Файл отсутствует по прежнему пути").color(design::TITLE));
        }
        Original::Unavailable(detail) => {
            ui.label(Rich::new(detail).small().color(C::LIGHT_RED));
        }
    }
    if let Some(reason) = &draft.eligibility_error {
        ui.label(
            Rich::new(format!(
                "Этот клип нельзя подготовить или восстановить: {reason}"
            ))
            .small()
            .color(C::LIGHT_RED),
        );
    }
    if let Some(pin) = draft.scope.pinned_here() {
        ui.weak(format!(
            "Отпечаток SHA-256 · {} байт · {}",
            pin.fingerprint.bytes,
            if draft.scope.saved {
                "есть в сохранённом проекте"
            } else {
                "ещё не сохранён в проекте"
            }
        ));
        if matches!(draft.original, Original::Missing) && !draft.scope.saved {
            ui.label(
                Rich::new("Сохраните проект с отпечатком прежде, чем искать оригинал.")
                    .color(design::TITLE),
            );
        }
    } else if draft.scope.pin_is_elsewhere() {
        ui.weak("В проекте уже есть отпечаток другого клипа. Сначала снимите его там.");
    } else if matches!(draft.original, Original::Missing) {
        ui.label(
            Rich::new(
                "Отпечаток не был сохранён до исчезновения файла. Подтвердить замену нельзя.",
            )
            .color(design::TITLE),
        );
    } else if matches!(draft.original, Original::Present) {
        ui.weak("Запомните отпечаток сейчас и сохраните проект (формат v41).");
    }

    if let Some((kind, choosing, stopping, seconds)) = work {
        ui.horizontal_wrapped(|ui| {
            ui.spinner();
            ui.label(if stopping {
                "Отменяем проверку…".to_owned()
            } else {
                match kind {
                    Kind::Inspect => "Проверяем прежний путь…".to_owned(),
                    Kind::Locate if choosing => "Открыт выбор локального файла…".to_owned(),
                    Kind::Pin | Kind::Locate => {
                        format!("Читаем весь файл и сверяем SHA-256… {seconds} с")
                    }
                }
            });
        });
    }
    if let Some(review) = &draft.review {
        ui.separator();
        let (title, proof) = match review {
            Review::Pin(proof) => ("Отпечаток рассчитан", proof),
            Review::Locate(proof) => ("Точное совпадение подтверждено", proof),
        };
        ui.label(Rich::new(title).strong().color(design::MINT));
        ui.label(
            Rich::new(format!(
                "{} · {} байт",
                name(proof.path()),
                proof.fingerprint().bytes
            ))
            .strong(),
        );
        ui.add(
            egui::Label::new(
                Rich::new(&proof.fingerprint().sha256)
                    .monospace()
                    .small()
                    .color(design::MUTED),
            )
            .wrap(),
        );
        match review {
            Review::Pin(_) => {
                ui.weak("Путь клипа не меняется. Отпечаток попадёт на диск только после сохранения проекта.");
            }
            Review::Locate(_) => {
                ui.weak("Исходный путь отсутствует. Совпали точный размер и SHA-256 всех байтов. Изменится только путь этого клипа.");
            }
        }
    }
    if let Some((message, error)) = &draft.notice {
        ui.label(Rich::new(message).small().color(if *error {
            C::LIGHT_RED
        } else {
            design::MINT
        }));
    }

    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if let Some(review) = &draft.review {
            let title = match review {
                Review::Pin(_) => "Применить отпечаток",
                Review::Locate(_) => "Применить новый путь",
            };
            if ui.add_enabled(draft.permits(Action::UseReview, busy), mint(title)).clicked() {
                action = Some(Action::UseReview);
            }
            if ui.add_enabled(draft.permits(Action::RejectReview, busy), egui::Button::new("Отклонить проверку")).clicked() {
                action = Some(Action::RejectReview);
            }
        } else {
            if matches!(draft.original, Original::Present) && draft.scope.pin.is_none()
                && ui.add_enabled(draft.permits(Action::Pin, busy), mint("Запомнить исходник…"))
                    .on_hover_text("Рассчитать SHA-256 всего файла, максимум 256 МиБ. Проверка не записывает проект.")
                    .clicked()
            {
                action = Some(Action::Pin);
            }
            if matches!(draft.original, Original::Missing)
                && ui.add_enabled(draft.permits(Action::Locate, busy), mint("Найти тот же файл…"))
                    .on_disabled_hover_text("Нужен заранее сохранённый отпечаток именно этого клипа.")
                    .on_hover_text("Выберите локальную копию. Имя файла может отличаться.")
                    .clicked()
            {
                action = Some(Action::Locate);
            }
            if ui.add_enabled(!busy, egui::Button::new("Проверить наличие")).clicked() {
                action = Some(Action::Inspect);
            }
        }
        if draft.scope.pinned_here().is_some()
            && ui.add_enabled(draft.permits(Action::Clear, busy), egui::Button::new("Снять отпечаток"))
                .on_hover_text("Один шаг Undo. Путь и исходный файл не меняются, но новый поиск без отпечатка недоступен.")
                .clicked()
        {
            action = Some(Action::Clear);
        }
        if work.is_some_and(|(_, _, stopping, _)| !stopping) && ui.button("Отменить проверку").clicked() {
            action = Some(Action::CancelWork);
        }
        if ui.button("Закрыть").clicked() {
            action = Some(Action::Close);
        }
    });
    action
}

fn panel_group(
    ui: &mut egui::Ui,
    draft: &Session,
    group: &GroupScope,
    work: Option<BusyView>,
    max_rows: f32,
) -> Option<Action> {
    let mut action = None;
    let busy = work.is_some();
    ui.horizontal_wrapped(|ui| {
        ui.label(
            Rich::new("Исходник группы V1")
                .strong()
                .size(22.0)
                .color(design::TEXT),
        );
        ui.label(
            Rich::new(format!("ЯКОРЬ #{}", draft.scope.id))
                .strong()
                .small()
                .color(design::MINT),
        );
    });
    ui.label(Rich::new(name(&draft.scope.media.path)).strong());
    ui.weak("Все клипы одного исходного файла после Split. Один SHA-256, одна замена. Файл не копируется.");
    match &draft.original {
        Original::Unchecked => {
            ui.weak("Проверяем прежний путь…");
        }
        Original::Present => {
            ui.label(Rich::new("Файл существует по прежнему пути").color(design::MINT));
        }
        Original::Missing => {
            ui.label(Rich::new("Файл отсутствует по прежнему пути").color(design::TITLE));
        }
        Original::Unavailable(detail) => {
            ui.label(Rich::new(detail).small().color(C::LIGHT_RED));
        }
    }
    if let Some(reason) = &draft.eligibility_error {
        ui.label(
            Rich::new(format!("Группа недоступна: {reason}"))
                .small()
                .color(C::LIGHT_RED),
        );
    }
    if let Some(pin) = draft.scope.group_pinned_here() {
        ui.weak(format!(
            "Отпечаток группы · {} байт · {}",
            pin.fingerprint.bytes,
            if draft.scope.saved {
                "сохранён в проекте"
            } else {
                "ещё не сохранён в проекте"
            }
        ));
        if !draft.scope.saved && matches!(draft.original, Original::Missing) {
            ui.label(
                Rich::new("Перед поиском сохраните проект с отпечатком группы (v42).")
                    .color(design::TITLE),
            );
        }
    } else if draft.scope.pin.is_some() {
        ui.weak("Есть одиночный отпечаток. Сначала снимите его в «Исходный файл…»; он не превращается в группу.");
    } else if group.pin.is_some() {
        ui.weak("Отпечаток относится к другой группе. Сначала снимите его там.");
    } else if matches!(draft.original, Original::Missing) {
        ui.label(
            Rich::new("Нет заранее сохранённого отпечатка группы. Замена недоступна.")
                .color(design::TITLE),
        );
    } else if matches!(draft.original, Original::Present) && !group.ids.is_empty() {
        ui.weak("После применения сохраните проект с отпечатком всей группы (формат v42).");
    }

    if !group.items.is_empty() {
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            ui.label(
                Rich::new(format!("Все клипы группы: {}", group.items.len()))
                    .strong()
                    .color(design::MINT),
            );
            ui.weak("Интервалы в мс, конец не включён.");
        });
        egui::ScrollArea::vertical()
            .id_salt("relink-group-members")
            .max_height(max_rows)
            .min_scrolled_height(max_rows)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for item in &group.items {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(Rich::new(format!("#{}", item.id)).monospace().strong());
                        ui.label(
                            Rich::new(format!(
                                "Program [{}, {})",
                                item.program[0], item.program[1]
                            ))
                            .monospace(),
                        );
                        ui.label(
                            Rich::new(format!("Source [{}, {})", item.source[0], item.source[1]))
                                .monospace()
                                .color(design::MUTED),
                        );
                    });
                }
            });
    }

    if let Some((kind, choosing, stopping, seconds)) = work {
        ui.horizontal_wrapped(|ui| {
            ui.spinner();
            ui.label(if stopping {
                "Отменяем проверку…".to_owned()
            } else {
                match kind {
                    Kind::Inspect => "Проверяем прежний путь…".to_owned(),
                    Kind::Locate if choosing => "Открыт выбор локального файла…".to_owned(),
                    Kind::Pin | Kind::Locate => {
                        format!("Один раз проверяем SHA-256 всего файла… {seconds} с")
                    }
                }
            });
        });
    }
    if let Some(review) = &draft.review {
        ui.separator();
        let (title, proof, hint) = match review {
            Review::Pin(proof) => ("Отпечаток группы рассчитан", proof, "Пути клипов не меняются. Отпечаток попадёт на диск после сохранения."),
            Review::Locate(proof) => ("Точное совпадение группы подтверждено", proof, "Исходный путь отсутствует. Совпали размер и SHA-256 всех байтов. Новый путь получат все и только перечисленные клипы."),
        };
        ui.label(Rich::new(title).strong().color(design::MINT));
        ui.label(
            Rich::new(format!(
                "{} · {} байт",
                name(proof.path()),
                proof.fingerprint().bytes
            ))
            .strong(),
        );
        ui.add(
            egui::Label::new(
                Rich::new(&proof.fingerprint().sha256)
                    .monospace()
                    .small()
                    .color(design::MUTED),
            )
            .wrap(),
        );
        ui.weak(hint);
    }
    if let Some((message, error)) = &draft.notice {
        ui.label(Rich::new(message).small().color(if *error {
            C::LIGHT_RED
        } else {
            design::MINT
        }));
    }

    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if let Some(review) = &draft.review {
            let label = match review {
                Review::Pin(_) => "Применить отпечаток группы",
                Review::Locate(_) => "Применить путь для группы",
            };
            if ui
                .add_enabled(draft.permits(Action::UseReview, busy), mint(label))
                .clicked()
            {
                action = Some(Action::UseReview);
            }
            if ui
                .add_enabled(
                    draft.permits(Action::RejectReview, busy),
                    egui::Button::new("Отклонить проверку"),
                )
                .clicked()
            {
                action = Some(Action::RejectReview);
            }
        } else {
            if matches!(draft.original, Original::Present)
                && group.pin.is_none()
                && ui
                    .add_enabled(draft.permits(Action::Pin, busy), mint("Запомнить группу…"))
                    .on_hover_text(
                        "Один SHA-256 для всех перечисленных V1. До применения проект не меняется.",
                    )
                    .clicked()
            {
                action = Some(Action::Pin);
            }
            if matches!(draft.original, Original::Missing)
                && ui
                    .add_enabled(
                        draft.permits(Action::Locate, busy),
                        mint("Найти файл для группы…"),
                    )
                    .on_disabled_hover_text(
                        "Нужен заранее сохранённый отпечаток именно этой полной группы.",
                    )
                    .clicked()
            {
                action = Some(Action::Locate);
            }
            if ui
                .add_enabled(!busy, egui::Button::new("Проверить наличие"))
                .clicked()
            {
                action = Some(Action::Inspect);
            }
        }
        if draft.scope.group_pinned_here().is_some()
            && ui
                .add_enabled(
                    draft.permits(Action::Clear, busy),
                    egui::Button::new("Снять отпечаток группы"),
                )
                .on_hover_text("Один шаг Undo. Пути и файлы клипов не изменятся.")
                .clicked()
        {
            action = Some(Action::Clear);
        }
        if work.is_some_and(|(_, _, stopping, _)| !stopping)
            && ui.button("Отменить проверку").clicked()
        {
            action = Some(Action::CancelWork);
        }
        if ui.button("Закрыть").clicked() {
            action = Some(Action::Close);
        }
    });
    action
}

fn mint(label: &str) -> egui::Button<'_> {
    egui::Button::new(Rich::new(label).strong().color(design::MINT))
        .fill(design::MINT_DARK)
        .stroke(Stroke::new(1.0_f32, design::MINT.gamma_multiply(0.65)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kadrs::media_relink_identity::RelinkFingerprint;

    fn draft(pin_id: Option<u64>, saved: bool, original: Original) -> Session {
        Session {
            scope: Scope {
                generation: 1,
                project: Some("/project.kadrs".into()),
                rev: 2,
                id: 3,
                media: Media {
                    path: "/original.mov".into(),
                    duration_ms: 4000,
                    has_audio: false,
                },
                saved,
                group: None,
                pin: pin_id.map(|clip_id| RelinkPin {
                    clip_id,
                    fingerprint: RelinkFingerprint {
                        bytes: 4,
                        sha256: "42".repeat(32),
                    },
                }),
            },
            eligibility_error: None,
            original,
            review: None,
            notice: None,
        }
    }

    #[test]
    fn exact_relink_demands_missing_original_and_saved_matching_pin() {
        for (pin, saved, expected) in [
            (None, false, false),
            (Some(3), false, false),
            (Some(17), true, false),
            (Some(3), true, true),
        ] {
            let state = draft(pin, saved, Original::Missing);
            assert_eq!(state.permits(Action::Locate, false), expected);
            assert!(!state.permits(Action::Pin, false));
            assert!(!state.permits(Action::Locate, true));
            assert!(!state.permits(Action::UseReview, false));
        }
        let state = draft(Some(3), true, Original::Present);
        assert!(!state.permits(Action::Locate, false));
        assert!(!state.permits(Action::Pin, false));
        let state = draft(None, false, Original::Present);
        assert!(state.permits(Action::Pin, false));
        assert!(
            !state.permits(Action::UseReview, false),
            "opening or choosing never applies a pin"
        );
    }

    #[test]
    fn group_locate_requires_complete_matching_saved_ids_and_no_legacy_conversion() {
        let mut state = draft(None, true, Original::Missing);
        let fingerprint = RelinkFingerprint {
            bytes: 4,
            sha256: "42".repeat(32),
        };
        state.scope.group = Some(GroupScope {
            pin: Some(RelinkGroupPin {
                clip_ids: vec![3, 8],
                fingerprint: fingerprint.clone(),
            }),
            ids: vec![3, 8],
            items: Vec::new(),
        });
        assert!(state.permits(Action::Locate, false));
        assert!(!state.permits(Action::UseReview, false));
        assert!(!state.permits(Action::Locate, true));
        state.scope.saved = false;
        assert!(!state.permits(Action::Locate, false));
        assert!(state.permits(Action::Clear, false));
        state.scope.saved = true;
        state.scope.group.as_mut().unwrap().ids.push(9);
        assert!(!state.permits(Action::Locate, false));
        state.scope.group.as_mut().unwrap().pin = None;
        state.original = Original::Present;
        assert!(state.permits(Action::Pin, false));
        state.scope.pin = Some(RelinkPin {
            clip_id: 3,
            fingerprint,
        });
        assert!(!state.permits(Action::Pin, false));
        assert!(
            !state.permits(Action::Clear, false),
            "group action may not clear a single pin"
        );
    }

    #[test]
    fn raw_locator_is_not_a_normalized_alias() {
        assert!(same_locator(
            Path::new("/source/original.mov"),
            Path::new("/source/original.mov")
        ));
        assert!(!same_locator(
            Path::new("/source/./original.mov"),
            Path::new("/source/original.mov")
        ));
        assert!(!same_locator(
            Path::new("/source//original.mov"),
            Path::new("/source/original.mov")
        ));
    }

    #[test]
    fn only_own_attachment_can_clear_and_cancel_stays_available_during_work() {
        let mut state = draft(Some(3), true, Original::Missing);
        state.eligibility_error = Some("unsupported for new pin".into());
        assert!(state.permits(Action::Clear, false));
        assert!(!state.permits(Action::Locate, false));
        assert!(!state.permits(Action::Clear, true));
        assert!(state.permits(Action::CancelWork, true));
        assert!(state.permits(Action::Close, true));
        assert!(!draft(Some(17), true, Original::Missing).permits(Action::Clear, false));
    }
}
