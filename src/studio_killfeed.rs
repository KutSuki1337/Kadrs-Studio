//! Local, session-only review of one hand-picked visual cue in an imported clip.
use super::*;
use kadrs::{
    cue_draft::{
        read_draft, stage_draft, DraftDocument, DraftRow, DraftSetup, PreparedDraft, SourceSeal,
    },
    cue_draft_source::verify_draft_source,
    cue_placement::{PlacementPlan, VerifiedPlacement},
    killfeed_cue::{analyze_cue, CueConfig, CueResult, Roi},
    killfeed_source::{
        inspect_frame, SourceFrame, SourceWitness, Stamp, HEIGHT, MAX_FRAMES, WIDTH,
    },
};

const POLL: Duration = Duration::from_millis(180);
const RESEAL: Duration = Duration::from_millis(500);
const MAX_ROWS: usize = 128;
const MAX_HISTORY: usize = 32;

#[derive(Default)]
pub(super) struct KillfeedUi {
    view: Option<View>,
    worker: Option<Worker>,
    session: u64,
}
impl KillfeedUi {
    fn cancel(&self) {
        if let Some(worker) = &self.worker {
            worker.canceled.store(true, Ordering::Release);
        }
    }

    fn close(&mut self) {
        // Retain the canceled worker until its reply, across reopen/reset.
        self.cancel();
        self.view = None;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Scope {
    session: u64,
    file: Option<PathBuf>,
    revision: u64,
    selection: Option<usize>,
    media: PathBuf,
}
impl Scope {
    fn current(&self, app: &Studio) -> bool {
        self.file == app.file && self.revision == app.rev && self.selection == app.bin_selection
            && self.selection.is_none_or(|i|
                matches!(app.assets.get(i), Some(Asset::Video(media)) if media.path == self.media))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct BoxPx {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}
impl BoxPx {
    fn valid(self) -> bool {
        (8..=192).contains(&self.width)
            && (8..=80).contains(&self.height)
            && self.x.saturating_add(self.width) <= WIDTH
            && self.y.saturating_add(self.height) <= HEIGHT
    }
    fn roi(self) -> Roi {
        Roi {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Setup {
    roi: Option<BoxPx>,
    absent: Option<Stamp>,
    present: Option<Stamp>,
    begin: u32,
    end: u32,
}
impl Default for Setup {
    fn default() -> Self {
        Self {
            roi: None,
            absent: None,
            present: None,
            begin: 0,
            end: 120,
        }
    }
}
impl Setup {
    fn config(self) -> std::result::Result<CueConfig, &'static str> {
        let roi = self
            .roi
            .filter(|roi| roi.valid())
            .ok_or("Нужна область 8×8…192×80 внутри кадра 480×270.")?;
        let absent = self
            .absent
            .ok_or("Выберите кадр, на котором сигнала нет.")?;
        let present = self
            .present
            .ok_or("Выберите кадр, на котором сигнал есть.")?;
        if absent.ordinal == present.ordinal
            || absent.ordinal >= MAX_FRAMES
            || present.ordinal >= MAX_FRAMES
        {
            return Err("Для двух примеров нужны разные существующие кадры.");
        }
        if self.begin >= self.end || self.end > MAX_FRAMES {
            return Err("Укажите начало раньше конца; верхняя граница не больше 3600.");
        }
        Ok(CueConfig {
            roi: roi.roi(),
            absent: absent.ordinal,
            present: present.ordinal,
            begin: self.begin,
            end: self.end,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Search {
    ticket: u64,
    setup: Setup,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Goal {
    Frame(u32),
    Search(Search),
    File(FileTicket),
    Placement(u64),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FileKind {
    Open,
    Save,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct FileTicket {
    kind: FileKind,
    ticket: u64,
}

#[derive(Clone, Copy)]
struct Picker {
    kind: FileKind,
    qa: bool,
}

#[derive(Clone)]
struct FilePlan {
    ticket: FileTicket,
    path: PathBuf,
    previous: Option<SavedRows>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SavedRows {
    source: Option<SourceSeal>,
    setup: DraftSetup,
    examined: u32,
    uncertain: u32,
    rows: Vec<DraftRow>,
}
impl SavedRows {
    fn document(self, seal: SourceSeal) -> DraftDocument {
        DraftDocument {
            source: seal,
            setup: self.setup,
            examined: self.examined,
            uncertain: self.uncertain,
            rows: self.rows,
        }
    }

    fn prefix(&self) -> u32 {
        self.setup
            .end
            .max(self.setup.absent.ordinal + 1)
            .max(self.setup.present.ordinal + 1)
    }
}

fn previous_matches(previous: Option<&SavedRows>, view: Option<&Review>) -> bool {
    match (previous, view) {
        (None, None) => true,
        (Some(old), Some(current)) => current.saved_rows().is_ok_and(|new| new == *old),
        _ => false,
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct Request {
    scope: Scope,
    goal: Goal,
}

#[derive(Clone)]
struct PlacementRequest {
    ticket: u64,
    target: u64,
    review_epoch: u64,
    plan: PlacementPlan,
}
impl PlacementRequest {
    fn still_selected(&self, review: Option<&Review>, target: Option<u64>) -> bool {
        target == Some(self.target)
            && review.is_some_and(|review| review.placement_epoch == self.review_epoch)
    }
}
struct ReadyPlacement {
    request: PlacementRequest,
    verified: VerifiedPlacement,
}

#[derive(Clone, Copy)]
enum PlacementAction {
    Preview,
    Apply,
    Reject,
}

struct View {
    scope: Scope,
    media: Media,
    witness: Option<SourceWitness>,
    check_at: Instant,
    wanted: u32,
    still: Option<Still>,
    paused_frame: bool,
    drag: Option<[egui::Pos2; 2]>,
    setup: Setup,
    search: Option<Search>,
    next_ticket: u64,
    review: Option<Review>,
    file_task: Option<FilePlan>,
    picker: Option<Picker>,
    confirm_open: Option<Picker>,
    place_request: Option<PlacementRequest>,
    place_ready: Option<ReadyPlacement>,
    place_action: Option<PlacementAction>,
    place_message: Option<(String, bool)>,
    message: Option<(String, bool)>,
}
impl View {
    fn goal(&self) -> Option<Goal> {
        if let Some(plan) = &self.file_task {
            return Some(Goal::File(plan.ticket));
        }
        if let Some(place) = &self.place_request {
            return Some(Goal::Placement(place.ticket));
        }
        if let Some(search) = self.search {
            return Some(Goal::Search(search));
        }
        (!self.paused_frame && self.wanted < MAX_FRAMES && self.shown().is_none())
            .then_some(Goal::Frame(self.wanted))
    }

    fn shown(&self) -> Option<&Still> {
        self.still.as_ref().filter(|still| {
            job_current(&still.request, &self.scope, Some(Goal::Frame(self.wanted)))
        })
    }

    fn choose_frame(&mut self, next: u32) -> bool {
        if self.wanted == next {
            return false;
        }
        self.wanted = next;
        self.still = None;
        self.drag = None;
        self.paused_frame = false;
        true
    }

    fn clear_placement(&mut self) {
        self.place_request = None;
        self.place_ready = None;
        self.place_action = None;
    }

    fn forget_stale_source(&mut self) {
        self.witness = None;
        self.still = None;
        self.search = None;
        self.file_task = None;
        self.picker = None;
        self.confirm_open = None;
        self.clear_placement();
        self.review = None;
        self.setup.absent = None;
        self.setup.present = None;
        self.paused_frame = true;
        self.message = Some((
            "Исходник изменился или исчез. Откройте свежий файл в медиатеке.".into(),
            true,
        ));
    }
}

struct Still {
    request: Request,
    stamp: Stamp,
    texture: egui::TextureHandle,
}
struct Worker {
    request: Request,
    canceled: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<(SourceWitness, Reply)>>,
    started: Instant,
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.canceled.store(true, Ordering::Release);
    }
}
enum Reply {
    Frame(SourceFrame),
    Search(CueResult),
    Opened(Review),
    Staged(PreparedDraft, SourceSeal),
    Placed(VerifiedPlacement),
}

fn job_current(request: &Request, scope: &Scope, goal: Option<Goal>) -> bool {
    request.scope == *scope && goal == Some(request.goal)
}

fn stamp_readout(stamp: Stamp) -> String {
    format!(
        "#{} · PTS {} · {}/{} с",
        stamp.ordinal, stamp.pts, stamp.num, stamp.den
    )
}

impl Studio {
    pub(super) fn killfeed_open(&mut self, media: Media, ctx: &egui::Context) {
        if self
            .killfeed
            .view
            .as_ref()
            .is_some_and(|view| view.scope.current(self) && view.media.path == media.path)
        {
            ctx.request_repaint();
            return;
        }
        self.killfeed_close();
        self.killfeed.session = self.killfeed.session.wrapping_add(1);
        let scope = Scope {
            session: self.killfeed.session,
            file: self.file.clone(),
            revision: self.rev,
            selection: self.bin_selection,
            media: media.path.clone(),
        };
        self.killfeed.view = Some(View {
            scope,
            media,
            witness: None,
            check_at: Instant::now(),
            wanted: 0,
            still: None,
            paused_frame: false,
            setup: Setup::default(),
            drag: None,
            search: None,
            next_ticket: 0,
            review: None,
            file_task: None,
            picker: None,
            confirm_open: None,
            place_request: None,
            place_ready: None,
            place_action: None,
            place_message: None,
            message: None,
        });
        ctx.request_repaint();
    }

    pub(super) fn killfeed_close(&mut self) {
        self.killfeed.close();
    }
    pub(super) fn killfeed_is_open(&self) -> bool {
        self.killfeed.view.is_some()
    }
    pub(super) fn killfeed_busy(&self) -> bool {
        self.killfeed.worker.is_some()
    }

    fn killfeed_sync(&mut self, ctx: &egui::Context) {
        if self.pending.is_some()
            || self.closing
            || self.exiting
            || self
                .killfeed
                .view
                .as_ref()
                .is_some_and(|view| !view.scope.current(self))
        {
            self.killfeed_close();
            return;
        }
        self.killfeed_sync_placement();
        let Some(view) = self.killfeed.view.as_mut() else {
            return;
        };
        let Some(stamp) = view.witness.as_ref() else {
            return;
        };
        let now = Instant::now();
        if now >= view.check_at {
            view.check_at = now + RESEAL;
            if stamp.revalidate(&view.media).is_err() {
                view.forget_stale_source();
                self.killfeed.cancel();
                return;
            }
        }
        ctx.request_repaint_after(view.check_at.saturating_duration_since(now));
    }

    pub(super) fn killfeed_tick(&mut self, ctx: &egui::Context) {
        self.killfeed_sync(ctx);
        self.killfeed_poll(ctx, false);
        if self.killfeed_busy() {
            return;
        }
        let Some(view) = self.killfeed.view.as_ref() else {
            return;
        };
        let Some(goal) = view.goal() else {
            return;
        };
        let request = Request {
            scope: view.scope.clone(),
            goal,
        };
        let media = view.media.clone();
        let witness = view.witness.clone();
        let file_task = view.file_task.clone();
        let placement = view.place_request.clone();
        let tools = match self.tools() {
            Ok(tools) => tools,
            Err(error) => {
                self.killfeed_failure(goal, brief(&error));
                return;
            }
        };
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        let canceled = Arc::new(AtomicBool::new(false));
        let token = canceled.clone();
        let started = Instant::now();
        match thread::Builder::new()
            .name("kadrs-local-event-cue".into())
            .spawn(move || {
                let result = (|| {
                    let proof = match witness {
                        Some(witness) => {
                            witness.revalidate(&media)?;
                            witness
                        }
                        None => SourceWitness::capture(&media)?,
                    };
                    anyhow::ensure!(!token.load(Ordering::Acquire), "Операция отменена");
                    let reply = match goal {
                        Goal::Frame(frame) => {
                            Reply::Frame(inspect_frame(&tools, &media, frame, &token)?)
                        }
                        Goal::Search(search) => {
                            let cfg = search
                                .setup
                                .config()
                                .map_err(|why| anyhow::anyhow!("{why}"))?;
                            Reply::Search(analyze_cue(&tools, &media, cfg, &token)?)
                        }
                        Goal::File(ticket) => {
                            let plan = file_task
                                .filter(|plan| plan.ticket == ticket)
                                .context("Запрос файла черновика изменился")?;
                            execute_file(&tools, &media, &proof, plan, &token)?
                        }
                        Goal::Placement(ticket) => {
                            let request = placement
                                .filter(|p| p.ticket == ticket)
                                .context("Выбор наблюдений изменился")?;
                            Reply::Placed(request.plan.verify(&tools, &token)?)
                        }
                    };
                    proof.revalidate(&media)?;
                    anyhow::ensure!(!token.load(Ordering::Acquire), "Операция отменена");
                    Ok((proof, reply))
                })();
                let _ = tx.send(result);
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.killfeed.worker = Some(Worker {
                    request,
                    canceled,
                    rx,
                    started,
                })
            }
            Err(_) => self.killfeed_failure(goal, "Не удалось запустить чтение исходника.".into()),
        }
        ctx.request_repaint_after(POLL);
    }

    fn killfeed_poll(&mut self, ctx: &egui::Context, allow_file_finish: bool) {
        let Some(worker) = self.killfeed.worker.as_ref() else {
            return;
        };
        let wanted = self
            .killfeed
            .view
            .as_ref()
            .is_some_and(|view| job_current(&worker.request, &view.scope, view.goal()));
        if !wanted {
            worker.canceled.store(true, Ordering::Release);
        }
        // A ready file reply waits for this frame's close/cancel controls.
        // On a hidden or stale window we may drain/drop, never publish.
        if !allow_file_finish
            && wanted
            && matches!(worker.request.goal, Goal::File(_) | Goal::Placement(_))
            && !worker.canceled.load(Ordering::Acquire)
        {
            ctx.request_repaint_after(POLL);
            return;
        }
        let result = match worker.rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Поток исходника завершился без результата"))
            }
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(POLL);
                return;
            }
        };
        let worker = self.killfeed.worker.take().expect("drained source worker");
        if !wanted || worker.canceled.load(Ordering::Acquire) {
            return;
        }
        let (witness, reply) = match result {
            Ok(result) => result,
            Err(error) => {
                self.killfeed_failure(worker.request.goal, brief(&error));
                return;
            }
        };
        let Some(view) = self.killfeed.view.as_mut() else {
            return;
        };
        if witness.revalidate(&view.media).is_err()
            || view.witness.as_ref().is_some_and(|known| *known != witness)
        {
            view.forget_stale_source();
            return;
        }
        view.witness = Some(witness);
        view.check_at = Instant::now() + RESEAL;
        match (worker.request.goal, reply) {
            (Goal::Frame(requested), Reply::Frame(frame))
                if frame.stamp.ordinal == requested
                    && frame.gray.len() == WIDTH as usize * HEIGHT as usize =>
            {
                view.still = Some(Still {
                    request: worker.request.clone(),
                    stamp: frame.stamp,
                    texture: ctx.load_texture(
                        "killfeed-source",
                        egui::ColorImage::from_gray([WIDTH as usize, HEIGHT as usize], &frame.gray),
                        egui::TextureOptions::LINEAR,
                    ),
                });
            }
            (Goal::Search(search), Reply::Search(result)) => {
                view.search = None;
                match Review::new(search.setup, result) {
                    Ok(review) => {
                        view.clear_placement();
                        view.review = Some(review);
                        view.message = None;
                    }
                    Err(error) => view.message = Some((brief(&error), true)),
                }
            }
            (Goal::File(ticket), Reply::Opened(review)) if ticket.kind == FileKind::Open => {
                let plan = view.file_task.take();
                if allow_file_finish
                    && plan.as_ref().is_some_and(|p| {
                        p.ticket == ticket
                            && previous_matches(p.previous.as_ref(), view.review.as_ref())
                    })
                {
                    view.clear_placement();
                    view.setup = review.setup;
                    view.review = Some(review);
                    view.message = Some(("Черновик открыт. Монтаж не изменился.".into(), false));
                } else {
                    view.message = Some(("Черновик изменился. Открытие отменено.".into(), true));
                }
            }
            (Goal::File(ticket), Reply::Staged(prepared, seal))
                if ticket.kind == FileKind::Save =>
            {
                let plan = view.file_task.take();
                if allow_file_finish
                    && plan.as_ref().is_some_and(|p| {
                        p.ticket == ticket
                            && previous_matches(p.previous.as_ref(), view.review.as_ref())
                    })
                {
                    // The actual source witness was just rechecked above.
                    // Consuming this ticket here is the only publishing path.
                    match prepared.publish() {
                        Ok(()) => {
                            if let Some(review) = view.review.as_mut() {
                                review.source = Some(seal);
                            }
                            view.message = Some((
                                "Новый .kevents сохранён отдельно от проекта.".into(),
                                false,
                            ));
                        }
                        Err(error) => view.message = Some((brief(&error), true)),
                    }
                } else {
                    view.message = Some((
                        "Черновик изменился. Новый файл не опубликован.".into(),
                        true,
                    ));
                }
            }
            (Goal::Placement(ticket), Reply::Placed(verified)) => {
                if let Some(request) = view
                    .place_request
                    .take()
                    .filter(|request| request.ticket == ticket)
                {
                    if allow_file_finish
                        && view.witness.as_ref() == Some(&verified.witness)
                        && verified.witness.revalidate(&view.media).is_ok()
                    {
                        view.place_ready = Some(ReadyPlacement { request, verified });
                        view.place_message = None;
                    } else {
                        view.place_message =
                            Some(("Исходник изменился. Наблюдения не добавлены.".into(), true));
                    }
                }
            }
            (goal, _) => {
                self.killfeed_failure(goal, "Декодер вернул другой или неполный кадр.".into())
            }
        }
        ctx.request_repaint();
    }

    fn killfeed_failure(&mut self, goal: Goal, error: String) {
        let Some(view) = self.killfeed.view.as_mut() else {
            return;
        };
        match goal {
            Goal::Frame(_) => {
                view.still = None;
                view.paused_frame = true;
            }
            Goal::Search(_) => view.search = None,
            Goal::File(_) => view.file_task = None,
            Goal::Placement(_) => {
                view.clear_placement();
                view.place_message = Some((error, true));
                return;
            }
        }
        view.message = Some((error, true));
    }

    pub(super) fn killfeed_window(&mut self, ctx: &egui::Context) {
        self.killfeed_sync(ctx);
        let Some(view) = self.killfeed.view.as_ref() else {
            return;
        };
        let before = view.goal();
        let target = self.killfeed_target().and_then(|id| {
            self.cut
                .base
                .clips
                .iter()
                .find(|clip| clip.id == id)
                .map(|clip| TargetLabel {
                    id,
                    name: name(&clip.media.path),
                    input: clip.in_ms,
                    output: clip.out_ms,
                    fps: self.cut.base.fps,
                })
        });
        let placement_blocked =
            self.progress.is_some() || self.branch_busy() || self.autocut_write_busy();
        let status = self.killfeed.worker.as_ref().map(|worker| {
            (
                worker.request.goal,
                worker.canceled.load(Ordering::Acquire),
                worker.started.elapsed().as_secs(),
            )
        });
        let screen = ctx.screen_rect();
        let qa_files = cfg!(debug_assertions) && self.qa.is_some();
        let body_limit = (screen.height() - 114.0).max(265.0);
        let mut open = true;
        let reply = egui::Window::new("Черновик событий")
            .id(egui::Id::new("kadrs.killfeed-cue"))
            .open(&mut open)
            .default_pos(egui::pos2(
                (screen.right() - 831.0).max(screen.left() + 10.0),
                screen.top() + 54.0,
            ))
            .default_width(790.0)
            .default_height(body_limit.min(560.0))
            .min_width(400.0)
            // Keep the frame, examples and search controls above the fold;
            // the variable-height review beneath them remains scrollable.
            .min_height(body_limit.min(492.0))
            .max_height(body_limit)
            .vscroll(true)
            .show(ctx, |ui| {
                self.killfeed.view.as_mut().is_some_and(|view| {
                    panel(
                        ui,
                        view,
                        status,
                        qa_files,
                        target.as_ref(),
                        placement_blocked,
                    )
                })
            });
        if !open || reply.and_then(|result| result.inner).unwrap_or(false) {
            self.killfeed_close();
            return;
        }
        if let Some(picker) = self
            .killfeed
            .view
            .as_mut()
            .and_then(|view| view.picker.take())
        {
            self.killfeed_file_picker(ctx, picker);
        }
        let placement_action = self
            .killfeed
            .view
            .as_mut()
            .and_then(|view| view.place_action.take());
        self.killfeed_sync_placement();
        if let Some(action) = placement_action {
            self.killfeed_place_action(ctx, action);
        }
        if self.killfeed.view.as_ref().and_then(View::goal) != before {
            self.killfeed.cancel();
            ctx.request_repaint();
        }
        self.killfeed_poll(ctx, true);
    }

    fn killfeed_file_picker(&mut self, ctx: &egui::Context, picker: Picker) {
        if self.killfeed_busy() {
            return;
        }
        let selected = if picker.qa && cfg!(debug_assertions) {
            self.qa.as_ref().map(|dir| {
                dir.join(match picker.kind {
                    FileKind::Save => "gui-v52-new.kevents",
                    FileKind::Open => "gui-v52-open.kevents",
                })
            })
        } else if picker.qa {
            None
        } else {
            let dialog = rfd::FileDialog::new().add_filter("Kadrs events", &["kevents"]);
            match picker.kind {
                FileKind::Open => dialog.set_title("Открыть .kevents").pick_file(),
                FileKind::Save => dialog
                    .set_title("Сохранить новый .kevents")
                    .set_file_name("Черновик событий.kevents")
                    .save_file()
                    .map(|path| ext(path, "kevents")),
            }
        };
        let Some(path) = selected else {
            return;
        };
        let Some(view) = self.killfeed.view.as_mut() else {
            return;
        };
        let path = match std::path::absolute(path) {
            Ok(path) => path,
            Err(error) => {
                view.message = Some((brief(&anyhow::Error::from(error)), true));
                return;
            }
        };
        let previous = match view.review.as_ref().map(Review::saved_rows).transpose() {
            Ok(value) => value,
            Err(error) => {
                view.message = Some((brief(&error), true));
                return;
            }
        };
        if picker.kind == FileKind::Save && previous.is_none() {
            return;
        }
        view.clear_placement();
        view.next_ticket = view.next_ticket.wrapping_add(1);
        view.file_task = Some(FilePlan {
            ticket: FileTicket {
                kind: picker.kind,
                ticket: view.next_ticket,
            },
            path,
            previous,
        });
        view.message = None;
        ctx.request_repaint();
    }

    fn killfeed_target(&self) -> Option<u64> {
        match self.choice {
            Some(Selection::Video(id)) => Some(id),
            _ => None,
        }
    }

    fn killfeed_sync_placement(&mut self) {
        let target = self.killfeed_target();
        let Some(view) = self.killfeed.view.as_mut() else {
            return;
        };
        let current =
            |request: &PlacementRequest| request.still_selected(view.review.as_ref(), target);
        let invalid = view
            .place_request
            .as_ref()
            .is_some_and(|request| !current(request))
            || view
                .place_ready
                .as_ref()
                .is_some_and(|ready| !current(&ready.request));
        if invalid {
            view.clear_placement();
            view.place_message = Some((
                "Выбор изменился. Проверьте размещение заново.".into(),
                false,
            ));
        }
    }

    fn killfeed_fresh_placement(&self, target: u64) -> Result<PlacementPlan> {
        let view = self.killfeed.view.as_ref().context("Черновик закрыт")?;
        anyhow::ensure!(
            view.scope.current(self) && self.killfeed_target() == Some(target),
            "Выбранный клип или проект изменился"
        );
        let review = view.review.as_ref().context("Нет проверенного черновика")?;
        let source = review
            .source
            .as_ref()
            .context("Сначала сохраните или откройте .kevents")?;
        let stamps = review
            .rows
            .iter()
            .filter(|row| review.checked.contains(&row.id))
            .map(|row| row.stamp)
            .collect::<Vec<_>>();
        let witness = view
            .witness
            .as_ref()
            .context("Нет проверенного исходника")?;
        witness.revalidate(&view.media)?;
        PlacementPlan::new(&self.cut, target, &view.media, source, &stamps)
    }

    fn killfeed_place_note(&mut self, message: impl Into<String>) {
        if let Some(view) = self.killfeed.view.as_mut() {
            view.place_message = Some((message.into(), true));
        }
    }

    fn killfeed_place_action(&mut self, ctx: &egui::Context, action: PlacementAction) {
        if matches!(action, PlacementAction::Reject) {
            if let Some(view) = self.killfeed.view.as_mut() {
                view.clear_placement();
                view.place_message =
                    Some(("Размещение отклонено. Монтаж не изменился.".into(), false));
            }
            return;
        }
        if self.killfeed_busy()
            || self.pending.is_some()
            || self.closing
            || self.exiting
            || self.progress.is_some()
            || self.branch_busy()
            || self.autocut_write_busy()
        {
            return;
        }
        let Some(target) = self.killfeed_target() else {
            self.killfeed_place_note("Выберите конкретный клип на дорожке V1.");
            return;
        };
        let fresh = match self.killfeed_fresh_placement(target) {
            Ok(plan) => plan,
            Err(error) => {
                if let Some(view) = self.killfeed.view.as_mut() {
                    view.clear_placement();
                }
                self.killfeed_place_note(brief(&error));
                return;
            }
        };
        if matches!(action, PlacementAction::Preview) {
            let Some(view) = self.killfeed.view.as_mut() else {
                return;
            };
            let Some(review) = view.review.as_ref() else {
                return;
            };
            view.next_ticket = view.next_ticket.wrapping_add(1);
            view.place_ready = None;
            view.place_request = Some(PlacementRequest {
                ticket: view.next_ticket,
                target,
                review_epoch: review.placement_epoch,
                plan: fresh,
            });
            view.place_message = None;
            ctx.request_repaint();
            return;
        }
        let Some(view) = self.killfeed.view.as_mut() else {
            return;
        };
        let Some(ready) = view.place_ready.take() else {
            return;
        };
        if !ready
            .request
            .still_selected(view.review.as_ref(), Some(target))
            || ready.request.plan != fresh
            || view.witness.as_ref() != Some(&ready.verified.witness)
            || ready.verified.witness.revalidate(&view.media).is_err()
        {
            self.killfeed_place_note("План или исходник изменился. Наблюдения не добавлены.");
            return;
        }
        let count = ready.verified.markers.len();
        if self
            .mutate(|timeline| timeline.insert_event_markers(&ready.verified.markers))
            .is_some()
        {
            self.killfeed_close();
            self.note(format!("Добавлено наблюдений: {count}. Это метки таймлайна, не правки медиа. Ctrl+Z отменяет добавление."));
        } else {
            self.killfeed_place_note(self.note.0.clone());
        }
    }
}

struct TargetLabel {
    id: u64,
    name: String,
    input: u64,
    output: u64,
    fps: u32,
}

fn execute_file(
    tools: &MediaTools,
    media: &Media,
    original: &SourceWitness,
    plan: FilePlan,
    cancel: &AtomicBool,
) -> Result<Reply> {
    match plan.ticket.kind {
        FileKind::Open => {
            let report = read_draft(&plan.path)?;
            let verified = verify_draft_source(
                tools,
                media,
                Some(&report.source),
                report.required_prefix()?,
                cancel,
            )?;
            anyhow::ensure!(
                &verified.witness == original,
                "Исходник изменился во время открытия"
            );
            Ok(Reply::Opened(Review::opened(report, verified.stamps)?))
        }
        FileKind::Save => {
            let snapshot = plan.previous.context("Нет черновика для сохранения")?;
            let verified = verify_draft_source(
                tools,
                media,
                snapshot.source.as_ref(),
                snapshot.prefix(),
                cancel,
            )?;
            anyhow::ensure!(
                &verified.witness == original,
                "Исходник изменился во время подготовки черновика"
            );
            let report = snapshot.document(verified.seal);
            report.validate_timeline(&verified.stamps)?;
            anyhow::ensure!(!cancel.load(Ordering::Acquire), "Сохранение отменено");
            let staged = stage_draft(&plan.path, &report)?;
            Ok(Reply::Staged(staged, report.source))
        }
    }
}

fn brief(error: &anyhow::Error) -> String {
    let details = format!("{error:#}");
    let mut chars = details
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c });
    let mut text: String = chars.by_ref().take(225).collect();
    if chars.next().is_some() {
        text.push('…');
    }
    format!("Не удалось завершить: {text}")
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Marker {
    id: u32,
    stamp: Stamp,
    label: String,
    score: Option<u16>,
}

struct Review {
    setup: Setup,
    observed: Vec<Stamp>,
    source: Option<SourceSeal>,
    reopened: bool,
    checked: std::collections::BTreeSet<u32>,
    placement_epoch: u64,
    uncertain: u32,
    rows: Vec<Marker>,
    undo: Vec<Vec<Marker>>,
    redo: Vec<Vec<Marker>>,
    next_id: u32,
    selected: Option<u32>,
    editor: String,
    note: Option<String>,
}
impl Review {
    fn new(setup: Setup, result: CueResult) -> Result<Self> {
        anyhow::ensure!(
            result.events.len() <= MAX_ROWS && result.stamps.len() <= MAX_FRAMES as usize,
            "Слишком много результатов черновика"
        );
        anyhow::ensure!(
            result.stamps.iter().enumerate().all(|(index, stamp)| {
                stamp.ordinal as usize == index && stamp.num > 0 && stamp.den > 0
            }),
            "Несовпадающие отметки исходных кадров"
        );
        let mut previous = None;
        let mut rows = Vec::with_capacity(result.events.len());
        for (i, event) in result.events.into_iter().enumerate() {
            anyhow::ensure!(
                (setup.begin..setup.end).contains(&event.onset.ordinal)
                    && result.stamps.get(event.onset.ordinal as usize) == Some(&event.onset)
                    && event.score <= 1000
                    && previous.is_none_or(|old| event.onset.ordinal > old),
                "Кандидат не соответствует фактическому кадру или окну поиска"
            );
            previous = Some(event.onset.ordinal);
            rows.push(Marker {
                id: i as u32 + 1,
                stamp: event.onset,
                label: format!("Сигнал {}", i + 1),
                score: Some(event.score),
            });
        }
        let next_id = rows.len() as u32 + 1;
        Ok(Self {
            setup,
            observed: result.stamps,
            source: None,
            reopened: false,
            checked: Default::default(),
            placement_epoch: 0,
            uncertain: result.uncertain,
            rows,
            undo: Vec::new(),
            redo: Vec::new(),
            next_id,
            selected: None,
            editor: String::new(),
            note: None,
        })
    }

    fn opened(report: DraftDocument, mut stamps: Vec<Stamp>) -> Result<Self> {
        report.validate_timeline(&stamps)?;
        // Reference frames beyond this boundary were proved by the worker,
        // but only the examined range belongs to editable review.
        stamps.truncate(report.examined as usize);
        let DraftSetup {
            roi,
            absent,
            present,
            begin,
            end,
        } = report.setup;
        let setup = Setup {
            roi: Some(BoxPx {
                x: roi.x,
                y: roi.y,
                width: roi.width,
                height: roi.height,
            }),
            absent: Some(absent),
            present: Some(present),
            begin,
            end,
        };
        let rows: Vec<_> = report
            .rows
            .into_iter()
            .enumerate()
            .map(|(i, row)| Marker {
                id: i as u32 + 1,
                stamp: row.stamp,
                label: row.label,
                score: row.score,
            })
            .collect();
        let next_id = rows.len() as u32 + 1;
        Ok(Self {
            setup,
            observed: stamps,
            source: Some(report.source),
            reopened: true,
            checked: Default::default(),
            placement_epoch: 0,
            uncertain: report.uncertain,
            rows,
            undo: Vec::new(),
            redo: Vec::new(),
            next_id,
            selected: None,
            editor: String::new(),
            note: None,
        })
    }

    fn saved_rows(&self) -> Result<SavedRows> {
        let config = self
            .setup
            .config()
            .map_err(|why| anyhow::anyhow!("{why}"))?;
        let absent = self.setup.absent.context("Нет примера без сигнала")?;
        let present = self.setup.present.context("Нет примера с сигналом")?;
        Ok(SavedRows {
            source: self.source.clone(),
            setup: DraftSetup {
                roi: config.roi,
                absent,
                present,
                begin: config.begin,
                end: config.end,
            },
            examined: self.observed.len().min(config.end as usize) as u32,
            uncertain: self.uncertain,
            rows: self
                .rows
                .iter()
                .map(|row| DraftRow {
                    stamp: row.stamp,
                    label: row.label.clone(),
                    score: row.score,
                })
                .collect(),
        })
    }

    fn check(&mut self, id: u32, chosen: bool) {
        let changed = if chosen {
            self.checked.insert(id)
        } else {
            self.checked.remove(&id)
        };
        if changed {
            self.placement_epoch = self.placement_epoch.wrapping_add(1);
        }
    }

    fn placement_edit(&mut self) {
        // A renamed/removed/moved row must be deliberately selected again.
        self.checked.clear();
        self.placement_epoch = self.placement_epoch.wrapping_add(1);
    }

    fn pick(&mut self, id: Option<u32>) {
        self.selected = id;
        self.editor = self
            .rows
            .iter()
            .find(|row| Some(row.id) == id)
            .map_or_else(String::new, |row| row.label.clone());
    }

    fn observed_here(&self, stamp: Stamp) -> bool {
        (self.setup.begin..self.setup.end).contains(&stamp.ordinal)
            && self.observed.get(stamp.ordinal as usize) == Some(&stamp)
    }

    fn space_at(&self, stamp: Stamp, except: Option<u32>) -> bool {
        self.observed_here(stamp)
            && !self
                .rows
                .iter()
                .any(|r| r.stamp == stamp && Some(r.id) != except)
    }

    fn edit(&mut self, mut rows: Vec<Marker>, select: Option<u32>) {
        if rows == self.rows {
            return;
        }
        rows.sort_by_key(|row| row.stamp.ordinal);
        push_history(&mut self.undo, std::mem::replace(&mut self.rows, rows));
        self.redo.clear();
        self.placement_edit();
        self.pick(select);
    }

    fn history(&mut self, repeat: bool) {
        let (from, to) = if repeat {
            (&mut self.redo, &mut self.undo)
        } else {
            (&mut self.undo, &mut self.redo)
        };
        let Some(old) = from.pop() else {
            return;
        };
        push_history(to, std::mem::replace(&mut self.rows, old));
        self.placement_edit();
        let present = self
            .selected
            .filter(|id| self.rows.iter().any(|r| r.id == *id));
        self.pick(present);
        self.note = None;
    }

    fn add_here(&mut self, stamp: Stamp) -> bool {
        if self.rows.len() >= MAX_ROWS || !self.space_at(stamp, None) {
            return false;
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let mut next = self.rows.clone();
        next.push(Marker {
            id,
            stamp,
            label: format!("Ручная метка {id}"),
            score: None,
        });
        self.edit(next, Some(id));
        true
    }

    fn move_here(&mut self, stamp: Stamp) -> bool {
        let Some(id) = self.selected else {
            return false;
        };
        if !self.space_at(stamp, Some(id)) {
            return false;
        }
        let mut next = self.rows.clone();
        let Some(row) = next.iter_mut().find(|r| r.id == id) else {
            return false;
        };
        if row.stamp == stamp {
            return false;
        }
        row.stamp = stamp;
        row.score = None; // Never move old measured similarity to a new picture.
        self.edit(next, Some(id));
        true
    }

    fn rename(&mut self) {
        let Some(id) = self.selected else {
            return;
        };
        let name = self.editor.trim();
        if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
            self.note = Some("Введите название от 1 до 64 символов без переносов.".into());
            return;
        }
        let mut next = self.rows.clone();
        if let Some(row) = next.iter_mut().find(|r| r.id == id) {
            row.label = name.to_string();
            self.edit(next, Some(id));
        }
    }

    fn remove(&mut self) {
        if let Some(id) = self.selected {
            let mut next = self.rows.clone();
            next.retain(|row| row.id != id);
            self.edit(next, None);
        }
    }
}

fn push_history(history: &mut Vec<Vec<Marker>>, rows: Vec<Marker>) {
    if history.len() >= MAX_HISTORY {
        history.remove(0);
    }
    history.push(rows);
}

fn review_panel(
    ui: &mut egui::Ui,
    review: &mut Review,
    now: Option<Stamp>,
    different_setup: bool,
) -> Option<u32> {
    ui.separator();
    ui.label(Rich::new("Проверка черновика").strong().color(design::MINT));
    if review.reopened {
        ui.weak("Открыт .kevents v1 · сохранённые оценки, без повторного поиска");
    }
    ui.weak(format!(
        "Участок [{}, {}) · проверено кадров до #{} · неопределённых кадров: {}",
        review.setup.begin,
        review.setup.end,
        review
            .observed
            .last()
            .map_or_else(|| "—".into(), |stamp| stamp.ordinal.to_string()),
        review.uncertain
    ));
    if different_setup {
        ui.weak("Этот черновик от предыдущего запуска; новые настройки его не изменили.");
    }
    if review.rows.is_empty() {
        ui.label("Подтверждённых совпадений нет.");
        ui.weak("Можно добавить метку вручную у просмотренного кадра из проверенного участка.");
    }
    let mut seek = None;
    let mut picked = None;
    let mut checks = Vec::new();
    egui::ScrollArea::vertical()
        .id_salt("m51.cue.rows")
        .max_height(139.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for row in &review.rows {
                ui.horizontal_wrapped(|ui| {
                    let mut included = review.checked.contains(&row.id);
                    if ui
                        .push_id(("placement-row", row.id), |ui| {
                            ui.checkbox(&mut included, "Включить")
                                .on_hover_text("Включить в размещение наблюдений")
                                .changed()
                        })
                        .inner
                    {
                        checks.push((row.id, included));
                    }
                    let score = row.score.map_or_else(
                        || "Вручную".into(),
                        |score| {
                            if review.reopened {
                                format!("Сохранённое сходство {score}/1000")
                            } else {
                                format!("Сходство {score}/1000")
                            }
                        },
                    );
                    if ui
                        .selectable_label(review.selected == Some(row.id), &row.label)
                        .clicked()
                    {
                        picked = Some(row.id);
                        seek = Some(row.stamp.ordinal);
                    }
                    ui.monospace(stamp_readout(row.stamp));
                    ui.weak(score)
                        .on_hover_text("Сходство с заданным образцом, не вероятность события.");
                    if ui.small_button("К кадру").clicked() {
                        seek = Some(row.stamp.ordinal);
                        picked = Some(row.id);
                    }
                });
            }
        });
    for (id, checked) in checks {
        review.check(id, checked);
    }
    if let Some(id) = picked {
        review.pick(Some(id));
    }
    ui.horizontal_wrapped(|ui| {
        let may_add =
            now.is_some_and(|stamp| review.rows.len() < MAX_ROWS && review.space_at(stamp, None));
        if ui
            .add_enabled(may_add, egui::Button::new("Добавить у кадра"))
            .on_disabled_hover_text("Покажите свободный кадр внутри проверенного участка.")
            .clicked()
        {
            if let Some(stamp) = now {
                if review.add_here(stamp) {
                    review.note = None;
                }
            }
        }
        let selected = review
            .rows
            .iter()
            .find(|row| Some(row.id) == review.selected);
        let may_move = selected
            .zip(now)
            .is_some_and(|(row, stamp)| stamp != row.stamp && review.space_at(stamp, Some(row.id)));
        if ui
            .add_enabled(may_move, egui::Button::new("Перенести к кадру"))
            .on_disabled_hover_text(
                "Выберите метку, затем покажите другой свободный кадр проверенного участка.",
            )
            .clicked()
        {
            if let Some(stamp) = now {
                if review.move_here(stamp) {
                    review.note = Some("Перенос ручной: прежняя оценка сходства снята.".into());
                }
            }
        }
        if ui
            .add_enabled(review.selected.is_some(), egui::Button::new("Удалить"))
            .clicked()
        {
            review.remove();
            review.note = None;
        }
    });
    if review.selected.is_some() {
        ui.horizontal_wrapped(|ui| {
            ui.label("Название");
            ui.add(
                egui::TextEdit::singleline(&mut review.editor)
                    .id_salt("m51.cue.title")
                    .char_limit(64)
                    .desired_width(178.0),
            );
            if ui.button("Сохранить имя").clicked() {
                review.note = None;
                review.rename();
            }
        });
    }
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                !review.undo.is_empty(),
                egui::Button::new("Отменить правку"),
            )
            .clicked()
        {
            review.history(false);
        }
        if ui
            .add_enabled(
                !review.redo.is_empty(),
                egui::Button::new("Повторить правку"),
            )
            .clicked()
        {
            review.history(true);
        }
        ui.weak("Только этот черновик, не история монтажа.");
    });
    if let Some(note) = &review.note {
        ui.weak(note);
    }
    seek
}

fn pick_rect(rect: Rect, a: egui::Pos2, b: egui::Pos2) -> BoxPx {
    let source = |p: egui::Pos2| {
        let x = ((p.x - rect.left()) / rect.width() * WIDTH as f32).clamp(0.0, WIDTH as f32);
        let y = ((p.y - rect.top()) / rect.height() * HEIGHT as f32).clamp(0.0, HEIGHT as f32);
        [x, y]
    };
    let a = source(a);
    let b = source(b);
    let x = a[0].min(b[0]).floor() as u32;
    let y = a[1].min(b[1]).floor() as u32;
    let right = a[0].max(b[0]).ceil() as u32;
    let bottom = a[1].max(b[1]).ceil() as u32;
    BoxPx {
        x,
        y,
        width: right - x,
        height: bottom - y,
    }
}

fn paint_roi(ui: &egui::Ui, rect: Rect, roi: BoxPx, color: C) {
    let at = |x: u32, y: u32| {
        egui::pos2(
            rect.left() + rect.width() * x.min(WIDTH) as f32 / WIDTH as f32,
            rect.top() + rect.height() * y.min(HEIGHT) as f32 / HEIGHT as f32,
        )
    };
    let outline = Rect::from_min_max(
        at(roi.x, roi.y),
        at(
            roi.x.saturating_add(roi.width),
            roi.y.saturating_add(roi.height),
        ),
    );
    if outline.is_positive() {
        let painter = ui.painter_at(rect);
        painter.rect_filled(outline, 0.0, color.gamma_multiply(0.13));
        painter.rect_stroke(
            outline,
            0.0,
            Stroke::new(1.5_f32, color),
            egui::StrokeKind::Inside,
        );
    }
}

fn frame_pane(ui: &mut egui::Ui, view: &mut View, width: f32) {
    let mut desired = view.wanted;
    ui.horizontal_wrapped(|ui| {
        ui.label("Кадр исходника");
        ui.add(
            egui::DragValue::new(&mut desired)
                .speed(1.0)
                .clamp_existing_to_range(false),
        );
        if ui.button("Назад").clicked() {
            desired = desired.saturating_sub(1);
        }
        if ui.button("Вперёд").clicked() {
            desired = desired.saturating_add(1).min(MAX_FRAMES - 1);
        }
    });
    if view.choose_frame(desired) {
        view.message = None;
    }
    let shown = view.shown().map(|still| (still.texture.id(), still.stamp));
    if let Some((_, stamp)) = shown {
        ui.monospace(format!("Показан кадр {}", stamp_readout(stamp)));
    } else {
        ui.weak(format!("Запрошен кадр #{}", view.wanted));
    }

    let size = egui::vec2(
        width.max(140.0),
        width.max(140.0) * HEIGHT as f32 / WIDTH as f32,
    );
    let sense = if shown.is_some() {
        Sense::click_and_drag()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    let painter = ui.painter_at(rect);
    if let Some((texture, _)) = shown {
        painter.image(
            texture,
            rect,
            Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            C::WHITE,
        );
        if response.drag_started() {
            if let Some(origin) = ui
                .input(|input| input.pointer.press_origin())
                .or_else(|| response.interact_pointer_pos())
            {
                view.drag = Some([origin, origin]);
            }
        }
        if response.dragged() || response.drag_stopped() {
            if let (Some(drag), Some(pointer)) = (
                view.drag.as_mut(),
                ui.input(|input| input.pointer.latest_pos()),
            ) {
                drag[1] = pointer;
            }
        }
        if let Some(roi) = view.setup.roi {
            paint_roi(
                ui,
                rect,
                roi,
                if roi.valid() {
                    design::MINT
                } else {
                    C::LIGHT_RED
                },
            );
        }
        if let Some([a, b]) = view.drag {
            let roi = pick_rect(rect, a, b);
            paint_roi(
                ui,
                rect,
                roi,
                if roi.valid() {
                    design::MINT
                } else {
                    C::LIGHT_RED
                },
            );
            if response.drag_stopped() {
                view.drag = None;
                if roi.valid() {
                    view.setup.roi = Some(roi);
                } else {
                    view.message = Some((
                        "Область должна быть 8×8…192×80 на кадре 480×270.".into(),
                        true,
                    ));
                }
            }
        }
    } else {
        painter.rect_filled(rect, 3.0, design::BACKGROUND);
        let help = if view.wanted >= MAX_FRAMES {
            "Кадр вне предела анализа"
        } else if view.paused_frame {
            "Кадр не загружен"
        } else {
            "Читаем исходный кадр…"
        };
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            help,
            FontId::proportional(14.0),
            design::MUTED,
        );
    }
}

fn setup_pane(ui: &mut egui::Ui, view: &mut View) {
    ui.label(Rich::new("Область сигнала · 480×270").strong());
    ui.weak("Выделите прямоугольник мышью или задайте его числами.");
    let mut roi = view.setup.roi.unwrap_or(BoxPx {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
    });
    let old = roi;
    ui.horizontal_wrapped(|ui| {
        for (label, value) in [
            ("X", &mut roi.x),
            ("Y", &mut roi.y),
            ("Ш", &mut roi.width),
            ("В", &mut roi.height),
        ] {
            ui.label(label);
            ui.add(
                egui::DragValue::new(value)
                    .speed(1.0)
                    .clamp_existing_to_range(false),
            );
        }
    });
    if roi != old {
        view.setup.roi = Some(roi);
    }
    ui.separator();
    let stamp = view.shown().map(|still| still.stamp);
    for (label, held) in [
        ("Взять: нет сигнала", &mut view.setup.absent),
        ("Взять: есть сигнал", &mut view.setup.present),
    ] {
        if ui
            .add_enabled(stamp.is_some(), egui::Button::new(label))
            .clicked()
        {
            *held = stamp;
        }
        if let Some(held) = held {
            ui.monospace(stamp_readout(*held));
        }
    }
    ui.separator();
    ui.strong("Кадры поиска");
    ui.horizontal_wrapped(|ui| {
        ui.label("Начало");
        ui.add(
            egui::DragValue::new(&mut view.setup.begin)
                .speed(1.0)
                .clamp_existing_to_range(false),
        );
        ui.label("Конец (не включая)");
        ui.add(
            egui::DragValue::new(&mut view.setup.end)
                .speed(1.0)
                .clamp_existing_to_range(false),
        );
    });
    ui.weak("Исходные кадры, не миллисекунды. До 3600 кадров и 60 с.");
}

fn file_controls(ui: &mut egui::Ui, view: &mut View, busy: bool, qa: bool) {
    let can_choose =
        !busy && view.file_task.is_none() && view.search.is_none() && view.place_request.is_none();
    let mut selected = None;
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                can_choose && view.review.is_some() && view.witness.is_some(),
                egui::Button::new("Сохранить новый .kevents…"),
            )
            .on_hover_text("Создать новый отдельный файл; существующие не перезаписываются.")
            .clicked()
        {
            selected = Some(Picker {
                kind: FileKind::Save,
                qa: false,
            });
        }
        if ui
            .add_enabled(can_choose, egui::Button::new("Открыть .kevents…"))
            .on_hover_text("Проверить черновик только для выбранного исходника.")
            .clicked()
        {
            selected = Some(Picker {
                kind: FileKind::Open,
                qa: false,
            });
        }
        if qa {
            if ui
                .add_enabled(
                    can_choose && view.review.is_some() && view.witness.is_some(),
                    egui::Button::new("QA Save .kevents"),
                )
                .clicked()
            {
                selected = Some(Picker {
                    kind: FileKind::Save,
                    qa: true,
                });
            }
            if ui
                .add_enabled(can_choose, egui::Button::new("QA Open .kevents"))
                .clicked()
            {
                selected = Some(Picker {
                    kind: FileKind::Open,
                    qa: true,
                });
            }
        }
    });
    if let Some(picker) = selected {
        if picker.kind == FileKind::Open && view.review.is_some() {
            view.confirm_open = Some(picker);
        } else {
            view.confirm_open = None;
            view.picker = Some(picker);
        }
    }
    if let Some(picker) = view.confirm_open {
        ui.weak("Проверенный файл заменит текущий черновик и его локальную историю. При отмене или ошибке ничего не изменится.");
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    can_choose,
                    egui::Button::new("Заменить черновик и открыть…"),
                )
                .clicked()
            {
                view.confirm_open = None;
                view.picker = Some(picker);
            }
            if ui.button("Не заменять").clicked() {
                view.confirm_open = None;
            }
        });
    }
}

fn panel(
    ui: &mut egui::Ui,
    view: &mut View,
    running: Option<(Goal, bool, u64)>,
    qa_files: bool,
    target: Option<&TargetLabel>,
    placement_blocked: bool,
) -> bool {
    ui.horizontal_wrapped(|ui| {
        ui.label(
            Rich::new("Один визуальный сигнал")
                .strong()
                .color(design::MINT),
        );
        ui.label(name(&view.media.path));
    });
    ui.weak(
        "Поиск появления образца в выбранной области. Не распознаёт текст, игрока или тип события.",
    );
    let old_settings = view.setup;
    let width = ui.available_width();
    if width >= 702.0 {
        ui.horizontal(|ui| {
            let left = (width - 273.0).clamp(375.0, 495.0);
            ui.vertical(|ui| {
                ui.set_width(left);
                frame_pane(ui, view, left);
            });
            ui.separator();
            ui.vertical(|ui| {
                ui.set_width(258.0);
                setup_pane(ui, view);
            });
        });
    } else {
        frame_pane(ui, view, width.clamp(250.0, 560.0));
        setup_pane(ui, view);
    }

    if view.setup != old_settings && view.search.take().is_some() {
        view.message = Some(("Настройки изменились. Старый поиск отменён.".into(), false));
    }
    let config_problem = view.setup.config().err();
    if let Some(why) = config_problem {
        ui.weak(why);
    }
    ui.weak("Ищем начало после чистого кадра. Одиночные вспышки не подтверждаются; похожий элемент меню может совпасть с образцом.");
    let mut close = false;
    ui.horizontal_wrapped(|ui| {
        let can_run = view.witness.is_some()
            && config_problem.is_none()
            && view.search.is_none()
            && view.file_task.is_none()
            && view.place_request.is_none();
        if ui
            .add_enabled(
                can_run,
                egui::Button::new(Rich::new("Искать сигнал").strong().color(design::MINT))
                    .fill(design::MINT_DARK),
            )
            .on_hover_text("Успешный новый поиск заменит черновик, не трогая монтаж.")
            .clicked()
        {
            view.next_ticket = view.next_ticket.wrapping_add(1);
            view.clear_placement();
            view.search = Some(Search {
                ticket: view.next_ticket,
                setup: view.setup,
            });
            view.confirm_open = None;
            view.message = None;
        }
        if let Some((goal, stopping, seconds)) = running {
            ui.spinner();
            let phase = if stopping {
                "Останавливаем…"
            } else {
                match goal {
                    Goal::Frame(_) => "Читаем исходник…",
                    Goal::Search(_) => "Ищем сигнал…",
                    Goal::File(ticket) if ticket.kind == FileKind::Open => {
                        "Проверяем файл черновика…"
                    }
                    Goal::File(_) => "Проверяем исходник для сохранения…",
                    Goal::Placement(_) => "Проверяем кадры для размещения…",
                }
            };
            ui.weak(format!("{phase} {seconds} с"));
            if ui
                .add_enabled(!stopping, egui::Button::new("Отменить"))
                .clicked()
            {
                if view.place_request.is_some() {
                    view.clear_placement();
                } else if view.file_task.take().is_none() && view.search.take().is_none() {
                    view.paused_frame = true;
                }
                view.message = Some(("Операция отменена. Черновик не изменился.".into(), false));
            }
        } else if view.paused_frame && view.wanted < MAX_FRAMES {
            if ui.button("Повторить чтение").clicked() {
                view.paused_frame = false;
                view.message = None;
            }
        }
        if ui.button("Закрыть").clicked() {
            close = true;
        }
    });
    file_controls(ui, view, running.is_some(), qa_files);
    if let Some((message, error)) = &view.message {
        ui.label(Rich::new(message).small().color(if *error {
            C::LIGHT_RED
        } else {
            design::MUTED
        }));
    }
    let current_stamp = view.shown().map(|still| still.stamp);
    if let Some(review) = view.review.as_mut() {
        let different = view.setup != review.setup;
        let editing = ui
            .add_enabled_ui(view.file_task.is_none(), |ui| {
                review_panel(ui, review, current_stamp, different)
            })
            .inner;
        if let Some(seek) = editing {
            view.choose_frame(seek);
        }
    }
    if view.review.is_some() {
        placement_panel(ui, view, target, running.is_some() || placement_blocked);
    }
    ui.weak(
        "Файл .kevents отдельный. Только явное применение добавляет наблюдения на таймлайн; медиа и файл черновика не меняются.",
    );
    close
}

fn placement_panel(ui: &mut egui::Ui, view: &mut View, target: Option<&TargetLabel>, busy: bool) {
    let Some(review) = view.review.as_ref() else {
        return;
    };
    let ready = view.place_ready.as_ref().filter(|ready| {
        ready
            .request
            .still_selected(Some(review), target.map(|t| t.id))
    });
    let count = review.checked.len();
    ui.separator();
    ui.label(
        Rich::new("Наблюдения на таймлайне")
            .strong()
            .color(design::MINT),
    );
    if let Some(target) = target {
        ui.label(format!("Цель V1: #{} · {}", target.id, target.name));
        ui.weak(format!(
            "Границы в исходнике: [{}–{}) мс. Программа: {} кадр/с.",
            target.input, target.output, target.fps,
        ));
    } else {
        ui.weak("Выберите конкретный клип V1 на таймлайне.");
    }
    ui.weak(format!(
        "Отмечено строк: {count}. Исходник должен совпадать с выбранным клипом."
    ));
    ui.weak("Только подтверждённая сетка CFR 24/30/60/120, обычный клип 1× без перехода. Режим экспортного FPS не используется.");
    if review.source.is_none() {
        ui.weak("Для проверки сначала сохраните новый .kevents или откройте проверенный .kevents.");
    }
    let idle =
        !busy && view.file_task.is_none() && view.search.is_none() && view.place_request.is_none();
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                idle && target.is_some() && count > 0 && review.source.is_some(),
                egui::Button::new("Проверить размещение"),
            )
            .on_hover_text("Проверка не меняет проект и не сохраняет .kevents.")
            .clicked()
        {
            view.place_action = Some(PlacementAction::Preview);
        }
        if ready.is_some() {
            if ui
                .add_enabled(
                    idle,
                    egui::Button::new(
                        Rich::new("Применить наблюдения")
                            .strong()
                            .color(design::MINT),
                    )
                    .fill(design::MINT_DARK),
                )
                .clicked()
            {
                view.place_action = Some(PlacementAction::Apply);
            }
            if ui.button("Отказаться от размещения").clicked() {
                view.place_action = Some(PlacementAction::Reject);
            }
        }
    });
    if let Some((message, error)) = &view.place_message {
        ui.label(Rich::new(message).small().color(if *error {
            C::LIGHT_RED
        } else {
            design::MUTED
        }));
    }
    if let Some(ready) = ready {
        ui.strong("Предпросмотр точного размещения");
        egui::ScrollArea::vertical()
            .id_salt("m53.placement.rows")
            .max_height(105.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for mark in &ready.verified.markers {
                    ui.monospace(format!(
                        "Исходник {} → Программа #{} · {} fps · {}",
                        stamp_readout(mark.stamp),
                        mark.frame,
                        mark.fps,
                        frame_time_label(u128::from(mark.frame), mark.fps),
                    ));
                }
            });
        ui.weak("Наблюдения не двигают клипы и не участвуют в привязке, Rhythm, Impact или автонарезке. Файл .kevents не переписывается.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kadrs::killfeed_cue::Detection;
    fn stamp(ordinal: u32, pts: i64) -> Stamp {
        Stamp {
            ordinal,
            pts,
            num: 1,
            den: 1000,
        }
    }

    #[test]
    fn roi_mapping_and_exact_nongrid_pts_are_explicit() {
        let rect = Rect::from_min_size(egui::pos2(12.0, 20.0), egui::vec2(480.0, 270.0));
        let roi = pick_rect(rect, egui::pos2(112.0, 40.0), egui::pos2(173.0, 63.0));
        assert_eq!(
            roi,
            BoxPx {
                x: 100,
                y: 20,
                width: 61,
                height: 23
            }
        );
        assert!(roi.valid());
        assert_eq!(stamp_readout(stamp(3, 117)), "#3 · PTS 117 · 1/1000 с");
    }

    #[test]
    fn local_review_edit_move_matches_observed_stamps_and_undo_restores_score() -> Result<()> {
        let setup = Setup {
            begin: 0,
            end: 9,
            ..Default::default()
        };
        let observed = vec![stamp(0, 0), stamp(1, 37), stamp(2, 103), stamp(3, 118)];
        let mut review = Review::new(
            setup,
            CueResult {
                events: vec![Detection {
                    onset: observed[1],
                    score: 892,
                }],
                stamps: observed.clone(),
                uncertain: 1,
            },
        )?;
        review.pick(Some(1));
        assert!(!review.move_here(stamp(2, 104)));
        assert!(review.move_here(observed[2]));
        assert_eq!(review.rows[0].score, None);
        review.history(false);
        assert_eq!(review.rows[0].stamp, observed[1]);
        assert_eq!(review.rows[0].score, Some(892));
        review.history(true);
        assert_eq!(review.rows[0].stamp, observed[2]);
        assert!(review.add_here(observed[3]));
        assert!(!review.add_here(observed[3]));
        review.remove();
        assert_eq!(review.rows.len(), 1);
        assert_ne!(review.undo.len(), 0);
        Ok(())
    }

    #[test]
    fn opened_draft_keeps_provenance_and_fences_old_save_snapshot_after_local_edit() -> Result<()> {
        let stamps = vec![stamp(0, 0), stamp(1, 37), stamp(2, 103), stamp(3, 118)];
        let doc = DraftDocument {
            source: SourceSeal {
                bytes: 42,
                sha256: "ab".repeat(32),
            },
            setup: DraftSetup {
                roi: Roi {
                    x: 2,
                    y: 1,
                    width: 18,
                    height: 11,
                },
                absent: stamps[0],
                present: stamps[3],
                begin: 0,
                end: 3,
            },
            examined: 3,
            uncertain: 1,
            rows: vec![DraftRow {
                stamp: stamps[1],
                label: "Прежняя метка".into(),
                score: Some(743),
            }],
        };
        let mut review = Review::opened(doc, stamps.clone())?;
        assert!(review.reopened && review.undo.is_empty() && review.redo.is_empty());
        assert_eq!(review.rows[0].label, "Прежняя метка");
        assert_eq!(review.rows[0].score, Some(743));
        assert_eq!(review.observed.len(), 3); // Later training reference is not an edit point.
        let previous = review.saved_rows()?;
        assert!(review.checked.is_empty());
        let epoch = review.placement_epoch;
        review.check(1, true);
        assert!(review.checked.contains(&1));
        assert_ne!(review.placement_epoch, epoch);
        assert_eq!(previous.prefix(), 4);
        assert!(previous_matches(Some(&previous), Some(&review)));
        assert!(!previous_matches(None, Some(&review)));
        review.pick(Some(1));
        assert!(review.move_here(stamps[2]));
        assert!(review.checked.is_empty());
        assert_eq!(review.rows[0].score, None);
        assert!(!previous_matches(Some(&previous), Some(&review)));
        review.history(false);
        assert!(previous_matches(Some(&previous), Some(&review)));
        review.history(true);
        assert!(!previous_matches(Some(&previous), Some(&review)));
        Ok(())
    }
    #[test]
    fn retired_workers_do_not_match_clips_and_new_analysis_tickets() {
        let scope = Scope {
            session: 4,
            file: None,
            revision: 7,
            selection: Some(1),
            media: "source.mp4".into(),
        };
        let first = Search {
            ticket: 1,
            setup: Setup::default(),
        };
        let op = Request {
            scope: scope.clone(),
            goal: Goal::Search(first),
        };
        assert!(job_current(&op, &scope, Some(Goal::Search(first))));
        assert!(!job_current(
            &op,
            &scope,
            Some(Goal::Search(Search { ticket: 2, ..first }))
        ));
        assert!(!job_current(&op, &scope, Some(Goal::Frame(1))));
        assert!(!job_current(
            &op,
            &Scope {
                revision: 8,
                ..scope
            },
            Some(Goal::Search(first))
        ));
    }
}
