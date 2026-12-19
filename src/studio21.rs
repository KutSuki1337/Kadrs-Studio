//! Audition a local beat-cut candidate, then optionally save that exact edit
//! as an immutable Timeline Branch. It never replaces the live timeline.
use super::*;
use kadrs::autocut::{plan_autocut, AutoCutOptions, AutoCutPlan, MAX_AUTOCUT_DECISIONS};
use kadrs::autocut_grid::{
    analyze_audio_grid_reviewed, confirm_project_markers, AutoCutGrid, AutoCutSourceChanged,
    ReviewedAutoCutGrid,
};
use kadrs::autocut_render::{
    render_autocut_preview, render_reviewed_autocut_preview, AutoCutPreview,
};
use kadrs::branches::{BranchStore, Revision, RevisionRow, MAX_NAME_CHARS};
use std::collections::BTreeSet;
use std::sync::atomic::AtomicU32;

const MODAL: &str = "kadrs.autocut.v21";
const MAX_SPAN_MS: u64 = 45_000;
const TIME_LIMIT: u64 = 86_400_000;
const STALE_ANALYZED_AUDIO: &str =
    "Исходный звук изменился. Проанализируйте дорожку заново. Ветка не сохранена.";

#[derive(Default)]
pub(super) struct AutoCutUi {
    edit: Option<Session>,
    job: Option<Work>,
    player: Option<Playing>,
}
impl AutoCutUi {
    pub(super) fn is_open(&self) -> bool {
        self.edit.is_some()
    }

    fn cancel_detached(&mut self) {
        if let Some(work) = &self.job {
            if work.kind != Kind::Save {
                work.cancel.store(true, Ordering::Release);
            }
        }
        if let Some(playing) = &self.player {
            playing.cancel.store(true, Ordering::Release);
        }
    }

    fn close(&mut self) {
        self.cancel_detached();
        self.edit = None;
    }
}
impl Drop for AutoCutUi {
    fn drop(&mut self) {
        self.cancel_detached();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Inputs,
    Plan,
    Preview,
}
#[derive(Clone, Copy)]
enum Origin {
    Manual,
    Analyzed,
}

// Unlike the request enum, every analyzed result actually owns its bound
// audio witness. There is no analyzed origin with a legacy unbound grid.
enum BoundGrid {
    Manual(AutoCutGrid),
    Analyzed(ReviewedAutoCutGrid),
}

impl BoundGrid {
    fn grid(&self) -> &AutoCutGrid {
        match self {
            Self::Manual(grid) => grid,
            Self::Analyzed(grid) => grid.grid(),
        }
    }

    fn analyzed(&self) -> Option<&ReviewedAutoCutGrid> {
        match self {
            Self::Manual(_) => None,
            Self::Analyzed(grid) => Some(grid),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Grid,
    Render,
    Save,
}

struct Stamp {
    file: Option<PathBuf>,
    rev: u64,
    cut: Arc<Timeline>,
}
impl Stamp {
    fn matches(&self, app: &Studio) -> bool {
        self.rev == app.rev && self.file == app.file && self.cut.as_ref() == &app.cut
    }
}
struct Session {
    stamp: Stamp,
    page: Page,
    audio_id: Option<u64>,
    start: u64,
    end: u64,
    videos: BTreeSet<u64>,
    available_videos: BTreeSet<u64>,
    confirmed: bool,
    grid: Option<BoundGrid>,
    every: u8,
    minimum: u64,
    excluded: BTreeSet<u64>,
    plan: Option<AutoCutPlan>,
    result: Option<Rendered>,
    last_frame: u64,
    branch: String,
    saved: Option<Revision>,
    message: Option<(String, bool)>,
}
impl Session {
    fn new(app: &Studio) -> Self {
        let cut = &app.cut;
        let audio_id = match app.choice {
            Some(Selection::Audio(id)) if eligible_audio(cut, id) => Some(id),
            _ => cut
                .audio
                .iter()
                .find(|a| eligible_audio(cut, a.id))
                .map(|a| a.id),
        };
        let (start, end) = default_range(cut, audio_id);
        let available: Vec<_> = eligible_video_ids(cut).collect();
        let videos = available.iter().take(2).copied().collect();
        Self {
            stamp: Stamp {
                file: app.file.clone(),
                rev: app.rev,
                cut: Arc::new(cut.clone()),
            },
            page: Page::Inputs,
            audio_id,
            start,
            end,
            videos,
            available_videos: available.into_iter().collect(),
            confirmed: false,
            grid: None,
            every: AutoCutOptions::default().every_beats,
            minimum: AutoCutOptions::default().min_clip_ms,
            excluded: BTreeSet::new(),
            plan: None,
            result: None,
            last_frame: 0,
            branch: "Автомонтаж".into(),
            saved: None,
            message: None,
        }
    }

    fn drop_plan(&mut self) {
        self.plan = None;
        self.result = None;
        self.saved = None;
        self.last_frame = 0;
    }

    fn drop_grid(&mut self) {
        self.confirmed = false;
        self.grid = None;
        self.excluded.clear();
        self.drop_plan();
        self.message = None;
    }

    fn retire_analyzed_grid(&mut self) {
        self.drop_grid();
        self.page = Page::Inputs;
        self.message(STALE_ANALYZED_AUDIO, true);
    }

    fn retire_preview(&mut self) {
        self.result = None;
        self.saved = None;
        self.last_frame = 0;
        self.page = Page::Plan;
    }

    fn message(&mut self, text: impl Into<String>, warning: bool) {
        self.message = Some((text.into(), warning));
    }

    fn ordered_ids(&self) -> Vec<u64> {
        self.stamp
            .cut
            .base
            .clips
            .iter()
            .filter(|c| self.videos.contains(&c.id))
            .map(|c| c.id)
            .collect()
    }

    fn valid_audio_range(&self) -> bool {
        self.end > self.start
            && self.end - self.start <= MAX_SPAN_MS
            && self
                .audio_id
                .and_then(|id| self.stamp.cut.audio.iter().find(|row| row.id == id))
                .is_some_and(|row| row.start_ms <= self.start && self.end <= row.end_ms())
    }

    fn plan(&self, exclusions: &BTreeSet<u64>) -> Result<AutoCutPlan> {
        let Some(grid) = &self.grid else {
            bail!("Сначала подтвердите ритмическую сетку.");
        };
        let selected = self.ordered_ids();
        anyhow::ensure!(selected.len() >= 2, "Отметьте хотя бы два клипа V1.");
        let skipped = exclusions.iter().copied().collect::<Vec<_>>();
        plan_autocut(
            &self.stamp.cut,
            grid.grid(),
            &selected,
            &skipped,
            AutoCutOptions {
                every_beats: self.every,
                min_clip_ms: self.minimum,
            },
        )
    }
}
fn eligible_audio(cut: &Timeline, id: u64) -> bool {
    !cut.detached_audio.contains_key(&id)
        && cut
            .audio
            .iter()
            .find(|audio| audio.id == id)
            .is_some_and(|audio| {
                audio.gain > 0.0
                    && cut
                        .audio_tracks
                        .iter()
                        .any(|track| track.id == audio.track && track.enabled)
            })
}
fn eligible_video_ids(cut: &Timeline) -> impl Iterator<Item = u64> + '_ {
    let seams: BTreeSet<_> = cut.transitions.iter().map(|seam| seam.after_id).collect();
    cut.base
        .clips
        .iter()
        .enumerate()
        .filter_map(move |(index, clip)| {
            let has_incoming = index
                .checked_sub(1)
                .is_some_and(|i| seams.contains(&cut.base.clips[i].id));
            (cut.primary_retime(clip.id).is_identity()
                && cut.speed_curve(clip.id).is_none()
                && cut.linked_audio_for_video(clip.id).is_none()
                && !seams.contains(&clip.id)
                && !has_incoming)
                .then_some(clip.id)
        })
}

fn default_range(cut: &Timeline, id: Option<u64>) -> (u64, u64) {
    id.and_then(|id| cut.audio.iter().find(|audio| audio.id == id))
        .map_or((0, 0), |audio| {
            (
                audio.start_ms,
                audio
                    .end_ms()
                    .min(audio.start_ms.saturating_add(MAX_SPAN_MS)),
            )
        })
}

struct Rendered {
    preview: Arc<AutoCutPreview>,
    texture: egui::TextureHandle,
}
struct Work {
    kind: Kind,
    cancel: Arc<AtomicBool>,
    progress: Arc<AtomicU32>,
    result: mpsc::Receiver<Reply>,
}
type SavedRevision = (Revision, Result<Vec<RevisionRow>>);
struct SaveFailure {
    error: anyhow::Error,
    retire_preview: bool,
}
enum Reply {
    Grid(Result<BoundGrid>),
    Render(Result<(AutoCutPreview, Vec<u8>)>),
    Save(std::result::Result<SavedRevision, SaveFailure>),
}
struct Playing {
    preview: Arc<AutoCutPreview>,
    cancel: Arc<AtomicBool>,
    frames: mpsc::Receiver<(u64, Vec<u8>)>,
    done: mpsc::Receiver<Result<PlaybackReport>>,
}
#[derive(Clone, Copy)]
enum Action {
    Close,
    Grid(Origin),
    Plan,
    Exclude(u64),
    Include(u64),
    Render,
    Play,
    Stop,
    Save,
}
fn frame_image(width: u32, height: u32, rgba: &[u8]) -> Option<egui::ColorImage> {
    let (width, height) = (width as usize, height as usize);
    let bytes = width.checked_mul(height)?.checked_mul(4)?;
    (width != 0 && height != 0 && rgba.len() == bytes)
        .then(|| egui::ColorImage::from_rgba_unmultiplied([width, height], rgba))
}

impl Studio {
    pub(super) fn autocut_has_inputs(&self) -> bool {
        self.cut
            .audio
            .iter()
            .any(|audio| eligible_audio(&self.cut, audio.id))
            && eligible_video_ids(&self.cut).take(2).count() == 2
    }

    pub(super) fn autocut_busy(&self) -> bool {
        self.autocut21.job.is_some() || self.autocut21.player.is_some()
    }

    pub(super) fn autocut_write_busy(&self) -> bool {
        self.autocut21
            .job
            .as_ref()
            .is_some_and(|job| job.kind == Kind::Save)
    }

    pub(super) fn autocut_close(&mut self) {
        if !self.autocut_write_busy() {
            self.autocut21.close();
        }
    }

    pub(super) fn autocut_open(&mut self, ctx: &egui::Context) {
        if self.cut.native_v1.is_some() {
            self.err("Автомонтаж пока не переносит точное время V1. Откройте совместимую ветку.");
            return;
        }
        if !self.cut.track_locks.is_empty() {
            self.err(
                "Автомонтаж не переносит блокировки дорожек. Откройте незаблокированную ветку.",
            );
            return;
        }
        if self.autocut21.is_open() {
            return;
        }
        if self.autocut_busy() {
            self.err("Предыдущий предпросмотр ещё останавливается.");
            return;
        }
        if !self.autocut_has_inputs() {
            self.err("Нужны включённый обычный аудиоклип и два подходящих клипа V1.");
            return;
        }
        self.stop();
        if let Some(cancel) = &self.draft_cancel {
            cancel.store(true, Ordering::Release);
        }
        self.autocut21.edit = Some(Session::new(self));
        ctx.request_repaint();
    }

    pub(super) fn autocut_window(&mut self, ctx: &egui::Context) {
        if !self.autocut21.is_open() {
            return;
        }
        if self
            .autocut21
            .edit
            .as_ref()
            .is_some_and(|s| !s.stamp.matches(self))
            && !self.autocut_write_busy()
        {
            self.autocut21.close();
            self.err(
                "Текущий монтаж изменился. Черновик автомонтажа отброшен; откройте его заново.",
            );
            return;
        }
        let width = (ctx.screen_rect().width() - 48.0).clamp(340.0, 928.0);
        let height = (ctx.screen_rect().height() - 244.0).clamp(205.0, 590.0);
        let frame = egui::Frame::popup(&ctx.style())
            .fill(design::PANEL)
            .stroke(Stroke::new(1.0_f32, design::LINE))
            .corner_radius(6_u8)
            .inner_margin(16);
        let response = egui::Modal::new(egui::Id::new(MODAL))
            .backdrop_color(C::from_black_alpha(154))
            .frame(frame)
            .show(ctx, |ui| {
                ui.set_width(width);
                form(ui, &mut self.autocut21, height)
            });
        let close = response.should_close();
        if let Some(action) = response.inner.or_else(|| close.then_some(Action::Close)) {
            self.autocut_action(ctx, action);
            ctx.request_repaint();
        }
    }

    fn autocut_action(&mut self, ctx: &egui::Context, action: Action) {
        if matches!(action, Action::Close) {
            self.autocut_close();
            return;
        }
        if matches!(action, Action::Stop) {
            if let Some(playing) = &self.autocut21.player {
                playing.cancel.store(true, Ordering::Release);
            }
            return;
        }
        if self.autocut_busy() {
            return;
        }
        let Some(session) = self.autocut21.edit.as_ref() else {
            return;
        };
        if !session.stamp.matches(self) {
            self.autocut_close();
            return;
        }
        match action {
            Action::Grid(origin) => {
                if !session.valid_audio_range()
                    || (matches!(origin, Origin::Manual) && !session.confirmed)
                {
                    return;
                }
                let Some(audio_id) = session.audio_id else {
                    return;
                };
                let (start, end) = (session.start, session.end);
                let cut = session.stamp.cut.clone();
                let tools = match self.tools() {
                    Ok(tools) => tools,
                    Err(error) => {
                        self.autocut_notice(format!("{error:#}"), true);
                        return;
                    }
                };
                if let Some(session) = &mut self.autocut21.edit {
                    session.grid = None;
                    session.excluded.clear();
                    session.drop_plan();
                    session.message = None;
                }
                self.autocut_launch(ctx, Kind::Grid, move |cancel, _| {
                    let result = match origin {
                        Origin::Manual => confirm_project_markers(&cut, audio_id, start, end)
                            .map(BoundGrid::Manual),
                        Origin::Analyzed => {
                            analyze_audio_grid_reviewed(&tools, &cut, audio_id, start, end, &cancel)
                                .map(BoundGrid::Analyzed)
                        }
                    };
                    Reply::Grid(result)
                });
            }
            Action::Plan | Action::Exclude(_) | Action::Include(_) => {
                let mut excluded = session.excluded.clone();
                match action {
                    Action::Exclude(sample) => {
                        excluded.insert(sample);
                    }
                    Action::Include(sample) => {
                        excluded.remove(&sample);
                    }
                    _ => {}
                }
                match session.plan(&excluded) {
                    Ok(plan) => {
                        let session = self.autocut21.edit.as_mut().expect("active plan");
                        session.drop_plan();
                        session.excluded = excluded;
                        session.plan = Some(plan);
                        session.page = Page::Plan;
                        session.message = None;
                    }
                    Err(error) => self.autocut_notice(format!("План не построен: {error:#}"), true),
                }
            }
            Action::Render => {
                let (Some(plan), Some(grid)) = (&session.plan, &session.grid) else {
                    return;
                };
                let analyzed = grid.analyzed().cloned();
                // Only an explicit render action may check the live file.
                if analyzed
                    .as_ref()
                    .is_some_and(|grid| grid.revalidate().is_err())
                {
                    if let Some(session) = &mut self.autocut21.edit {
                        session.retire_analyzed_grid();
                    }
                    return;
                }
                let draft = plan.timeline.clone();
                let tools = match self.tools() {
                    Ok(tools) => tools,
                    Err(error) => {
                        self.autocut_notice(format!("{error:#}"), true);
                        return;
                    }
                };
                if let Some(session) = &mut self.autocut21.edit {
                    session.result = None;
                    session.saved = None;
                    session.last_frame = 0;
                    session.page = Page::Preview;
                    session.message = None;
                }
                let gate = self.render_gate.clone();
                self.autocut_launch(ctx, Kind::Render, move |cancel, progress| {
                    let result = (|| {
                        let _gate = candidate_render_gate(&gate, &cancel)?;
                        let on_progress = |p| write_progress(&progress, p);
                        let preview = match &analyzed {
                            Some(grid) => render_reviewed_autocut_preview(
                                &tools, &draft, grid, &cancel, on_progress,
                            ),
                            None => render_autocut_preview(&tools, &draft, &cancel, on_progress),
                        }?;
                        anyhow::ensure!(!cancel.load(Ordering::Acquire), "Предпросмотр отменён");
                        let sample = Clip {
                            id: 0,
                            media: preview.media.clone(),
                            in_ms: 0,
                            out_ms: preview.media.duration_ms,
                            blur_frames: 0,
                            volume: 1.0,
                        };
                        let poster =
                            tools.preview(&sample, 0, preview.width, preview.height, preview.fps);
                        if analyzed.is_some() {
                            // Poster work is still part of the reviewed result.
                            preview.matches_sources(&draft)?;
                        }
                        Ok((preview, poster?))
                    })();
                    Reply::Render(result)
                });
            }
            Action::Play => self.autocut_play(ctx),
            Action::Save => {
                let (Some(file), Some(plan), Some(rendered)) =
                    (&session.stamp.file, &session.plan, &session.result)
                else {
                    return;
                };
                let name = session.branch.trim().to_owned();
                if name.is_empty() || session.saved.is_some() || !file.is_file() {
                    self.autocut_notice("Сохраните текущий проект и задайте имя ветки.", true);
                    return;
                }
                let draft = plan.timeline.clone();
                let file = file.clone();
                let preview = rendered.preview.clone();
                let analyzed = session
                    .grid
                    .as_ref()
                    .and_then(BoundGrid::analyzed)
                    .is_some();
                self.autocut_launch(ctx, Kind::Save, move |_, _| {
                    let result = BranchStore::for_project(&file).and_then(|store| {
                        preview
                            .save_branch(&store, &name, &draft)
                            .map(|revision| (revision, store.list()))
                    });
                    Reply::Save(result.map_err(|error| {
                        if analyzed && error.downcast_ref::<AutoCutSourceChanged>().is_none() {
                            // Preserve a sound grid for unrelated save errors or a changed
                            // video source. The latter requires a new Preview, not new audio
                            // analysis. If the soundtrack is stale too, its receipt wins.
                            match preview.matches_sources(&draft) {
                                Err(stale)
                                    if stale.downcast_ref::<AutoCutSourceChanged>().is_some() =>
                                {
                                    return SaveFailure {
                                        error: stale,
                                        retire_preview: false,
                                    };
                                }
                                Err(_) => {
                                    return SaveFailure {
                                        error,
                                        retire_preview: true,
                                    };
                                }
                                Ok(()) => {}
                            }
                        }
                        SaveFailure {
                            error,
                            retire_preview: false,
                        }
                    }))
                });
            }
            _ => {}
        }
    }

    fn autocut_notice(&mut self, text: impl Into<String>, warning: bool) {
        if let Some(session) = &mut self.autocut21.edit {
            session.message(text, warning);
        }
    }

    fn autocut_failure(&mut self, prefix: &str, error: anyhow::Error, retire_preview: bool) {
        if let Some(session) = &mut self.autocut21.edit {
            if error.downcast_ref::<AutoCutSourceChanged>().is_some() {
                session.retire_analyzed_grid();
            } else if retire_preview {
                session.retire_preview();
                session.message(
                    "Ветка не сохранена: исходники изменились. Создайте предпросмотр заново.",
                    true,
                );
            } else {
                session.message(format!("{prefix}: {error:#}"), true);
            }
        }
    }

    fn autocut_launch<F>(&mut self, ctx: &egui::Context, kind: Kind, job: F)
    where
        F: FnOnce(Arc<AtomicBool>, Arc<AtomicU32>) -> Reply + Send + 'static,
    {
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicU32::new(0.0_f32.to_bits()));
        let worker_cancel = cancel.clone();
        let worker_progress = progress.clone();
        let (send, result) = mpsc::channel();
        let wake = ctx.clone();
        match thread::Builder::new()
            .name("kadrs-autocut-work".into())
            .spawn(move || {
                let _ = send.send(job(worker_cancel, worker_progress));
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.autocut21.job = Some(Work {
                    kind,
                    cancel,
                    progress,
                    result,
                })
            }
            Err(error) => {
                self.autocut_notice(format!("Не удалось запустить работу: {error}"), true)
            }
        }
    }

    fn autocut_play(&mut self, ctx: &egui::Context) {
        let Some(preview) = self
            .autocut21
            .edit
            .as_ref()
            .and_then(|s| s.result.as_ref())
            .map(|r| r.preview.clone())
        else {
            return;
        };
        let tools = match self.tools() {
            Ok(tools) => tools,
            Err(error) => {
                self.autocut_notice(format!("{error:#}"), true);
                return;
            }
        };
        let no_audio_player = tools.ffplay().is_none();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let worker_preview = preview.clone();
        let (send_frame, frames) = mpsc::sync_channel(2);
        let (send_done, done) = mpsc::channel();
        let wake = ctx.clone();
        match thread::Builder::new()
            .name("kadrs-autocut-playback".into())
            .spawn(move || {
                let result = player::play_draft(
                    &tools,
                    &worker_preview.media,
                    0,
                    worker_preview.width,
                    worker_preview.height,
                    worker_preview.fps,
                    &worker_cancel,
                    |at, rgba| {
                        if worker_cancel.load(Ordering::Acquire) {
                            return false;
                        }
                        match send_frame.try_send((at, rgba)) {
                            Ok(()) => {
                                wake.request_repaint();
                                true
                            }
                            Err(mpsc::TrySendError::Full(_)) => true,
                            Err(mpsc::TrySendError::Disconnected(_)) => false,
                        }
                    },
                );
                let _ = send_done.send(result);
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.autocut21.player = Some(Playing {
                    preview,
                    cancel,
                    frames,
                    done,
                });
                if no_audio_player {
                    self.autocut_notice("FFplay не найден. Кадры воспроизводятся без звука, файл черновика содержит звук.", true);
                }
            }
            Err(error) => self.autocut_notice(format!("Не удалось начать просмотр: {error}"), true),
        }
    }

    pub(super) fn autocut_poll(&mut self, ctx: &egui::Context) {
        self.autocut_play_poll();
        let Some(work) = &self.autocut21.job else {
            return;
        };
        let result = match work.result.try_recv() {
            Ok(reply) => Some(reply),
            Err(mpsc::TryRecvError::Disconnected) => None,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(90));
                return;
            }
        };
        let work = self.autocut21.job.take().expect("finished autocut work");
        if work.cancel.load(Ordering::Acquire) || self.autocut21.edit.is_none() {
            return;
        }
        if self
            .autocut21
            .edit
            .as_ref()
            .is_some_and(|session| !session.stamp.matches(self))
        {
            self.autocut21.close();
            self.err("Текущий монтаж изменился; результат не применён.");
            return;
        }
        match result {
            Some(Reply::Grid(Ok(grid))) => {
                if let Some(session) = &mut self.autocut21.edit {
                    if grid
                        .analyzed()
                        .is_some_and(|receipt| receipt.revalidate().is_err())
                    {
                        session.retire_analyzed_grid();
                        return;
                    }
                    let message = match &grid {
                        BoundGrid::Manual(_) => "Маркеры подтверждены. Постройте план по этой сетке.",
                        BoundGrid::Analyzed(_) => "Сетка рассчитана. Проверьте её и явно постройте план по этой сетке.",
                    };
                    session.grid = Some(grid);
                    session.message(message, false);
                }
            }
            Some(Reply::Grid(Err(error))) => {
                self.autocut_failure("Устойчивую сетку не получили", error, false);
            }
            Some(Reply::Render(Ok((preview, poster)))) => {
                if let Some(session) = &mut self.autocut21.edit {
                    if session
                        .grid
                        .as_ref()
                        .and_then(BoundGrid::analyzed)
                        .is_some_and(|receipt| receipt.revalidate().is_err())
                    {
                        session.retire_analyzed_grid();
                        return;
                    }
                }
                if let Some(image) = frame_image(preview.width, preview.height, &poster) {
                    let texture =
                        ctx.load_texture("autocut-candidate", image, egui::TextureOptions::LINEAR);
                    if let Some(session) = &mut self.autocut21.edit {
                        session.result = Some(Rendered {
                            preview: Arc::new(preview),
                            texture,
                        });
                        session.last_frame = 0;
                        session.message("Реальный предпросмотр готов. Прослушайте стыки, прежде чем сохранять ветку.", false);
                    }
                } else {
                    self.autocut_notice("Получен неполный первый кадр. Ветка не сохранена.", true);
                }
            }
            Some(Reply::Render(Err(error))) => {
                self.autocut_failure("Предпросмотр не создан", error, false);
            }
            Some(Reply::Save(Ok((revision, rows)))) => {
                self.branch_refresh_after_merge(rows);
                let message = format!("Ветка #{:02} сохранена. Текущий монтаж не изменён. Чтобы открыть: «Ветки», выберите её, затем Restore selected.", revision.id.get());
                if let Some(session) = &mut self.autocut21.edit {
                    session.saved = Some(revision);
                    session.message(message.clone(), false);
                }
                self.note(message);
            }
            Some(Reply::Save(Err(failure))) => {
                self.autocut_failure("Ветка не сохранена", failure.error, failure.retire_preview);
            }
            None => self.autocut_notice("Рабочий поток завершился без результата.", true),
        }
    }

    fn autocut_play_poll(&mut self) {
        let Some(player) = &self.autocut21.player else {
            return;
        };
        let cancelled = player.cancel.load(Ordering::Acquire);
        let mut frame = None;
        while let Ok(next) = player.frames.try_recv() {
            frame = Some(next);
        }
        if !cancelled {
            if let (Some((at, rgba)), Some(session)) = (frame, &mut self.autocut21.edit) {
                if let Some(result) = &mut session.result {
                    if Arc::ptr_eq(&result.preview, &player.preview) {
                        if let Some(image) =
                            frame_image(result.preview.width, result.preview.height, &rgba)
                        {
                            result.texture.set(image, egui::TextureOptions::LINEAR);
                            session.last_frame = at;
                        }
                    }
                }
            }
        }
        let done = match player.done.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err(anyhow::anyhow!("Плеер завершился без ответа")))
            }
            Err(mpsc::TryRecvError::Empty) => None,
        };
        if let Some(result) = done {
            self.autocut21.player = None;
            if !cancelled {
                match result {
                    Ok(report) => {
                        if let Some(warning) = report.audio_warning {
                            self.autocut_notice(warning, true);
                        }
                    }
                    Err(error) => self.autocut_notice(
                        format!("Не удалось воспроизвести черновик: {error:#}"),
                        true,
                    ),
                }
            }
        }
    }
}

fn candidate_render_gate<'a>(
    gate: &'a Mutex<()>,
    cancel: &AtomicBool,
) -> Result<std::sync::MutexGuard<'a, ()>> {
    loop {
        anyhow::ensure!(!cancel.load(Ordering::Acquire), "Ожидание рендера отменено");
        match gate.try_lock() {
            Ok(held) => return Ok(held),
            Err(std::sync::TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(12)),
            Err(std::sync::TryLockError::Poisoned(_)) => bail!("Общий рендерер недоступен"),
        }
    }
}

fn write_progress(progress: &AtomicU32, value: f32) {
    if value.is_finite() {
        progress.store(value.clamp(0.0, 1.0).to_bits(), Ordering::Release);
    }
}
fn mint_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(Rich::new(text).strong().color(design::MINT))
        .fill(design::MINT_DARK)
        .stroke(Stroke::new(1.0_f32, design::MINT.gamma_multiply(0.65)))
}
fn muted(ui: &mut egui::Ui, text: impl Into<String>) {
    ui.label(Rich::new(text.into()).small().color(design::MUTED));
}
fn form(ui: &mut egui::Ui, state: &mut AutoCutUi, height: f32) -> Option<Action> {
    let Some(session) = &mut state.edit else {
        return None;
    };
    let kind = state.job.as_ref().map(|job| job.kind);
    let playing = state.player.is_some();
    let editing = kind.is_none() && !playing;
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        ui.label(
            Rich::new("Автомонтаж по битам")
                .size(23.0)
                .strong()
                .color(design::TEXT),
        );
        ui.label(
            Rich::new("ЛОКАЛЬНЫЙ ЧЕРНОВИК")
                .small()
                .strong()
                .color(design::MINT),
        );
    });
    muted(ui, "Черновик включает только выбранные кадры V1 и один аудиоклип. Эффекты и остальные дорожки текущего монтажа сюда не переносятся.");
    ui.add_space(5.0);
    ui.horizontal_wrapped(|ui| {
        ui.add_enabled_ui(editing, |ui| {
            ui.selectable_value(&mut session.page, Page::Inputs, "1  Источники");
            ui.add_enabled_ui(session.grid.is_some(), |ui| {
                ui.selectable_value(&mut session.page, Page::Plan, "2  План");
            });
            ui.add_enabled_ui(session.result.is_some(), |ui| {
                ui.selectable_value(&mut session.page, Page::Preview, "3  Предпросмотр");
            });
        });
        if let Some(kind) = kind {
            ui.separator();
            ui.spinner();
            ui.label(match kind {
                Kind::Grid => "Проверяем сетку…",
                Kind::Render => "Готовим предпросмотр…",
                Kind::Save => "Записываем локальную ветку…",
            });
        }
    });
    if let Some(work) = &state.job {
        if work.kind == Kind::Render {
            let progress = f32::from_bits(work.progress.load(Ordering::Acquire));
            ui.add(
                egui::ProgressBar::new(progress)
                    .show_percentage()
                    .desired_width(ui.available_width()),
            );
        }
    }
    ui.separator();
    egui::ScrollArea::vertical()
        .id_salt(("autocut21.body", session.page as u8))
        .max_height(height)
        .min_scrolled_height(height.min(280.0))
        .auto_shrink([false, true])
        .show(ui, |ui| match session.page {
            Page::Inputs => {
                let act = ui.add_enabled_ui(editing, |ui| inputs(ui, session)).inner;
                if act.is_some() {
                    action = act;
                }
            }
            Page::Plan => {
                let act = ui
                    .add_enabled_ui(editing, |ui| decisions(ui, session))
                    .inner;
                if act.is_some() {
                    action = act;
                }
            }
            Page::Preview => preview_panel(ui, session, height),
        });
    if let Some((note, warn)) = &session.message {
        ui.add(
            egui::Label::new(Rich::new(note).small().color(if *warn {
                C::LIGHT_RED
            } else {
                design::MINT
            }))
            .truncate(),
        )
        .on_hover_text(note);
    }
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                kind != Some(Kind::Save),
                egui::Button::new(if kind.is_some() {
                    "Отменить и закрыть"
                } else {
                    "Закрыть"
                }),
            )
            .clicked()
        {
            action = Some(Action::Close);
        }
        match session.page {
            Page::Inputs => {
                if ui
                    .add_enabled(
                        editing && session.grid.is_some() && session.videos.len() >= 2,
                        mint_button("Построить план по этой сетке"),
                    )
                    .clicked()
                {
                    action = Some(Action::Plan);
                }
            }
            Page::Plan => {
                if ui
                    .add_enabled(
                        editing && session.plan.is_some(),
                        mint_button("Создать предпросмотр"),
                    )
                    .clicked()
                {
                    action = Some(Action::Render);
                }
            }
            Page::Preview => {
                if playing {
                    if ui.button("Стоп").clicked() {
                        action = Some(Action::Stop);
                    }
                } else if ui
                    .add_enabled(
                        editing && session.result.is_some(),
                        egui::Button::new("Воспроизвести"),
                    )
                    .clicked()
                {
                    action = Some(Action::Play);
                }
                if session.result.is_some() {
                    ui.add_enabled_ui(editing && session.saved.is_none(), |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut session.branch)
                                .hint_text("Имя ветки")
                                .desired_width(174.0)
                                .char_limit(MAX_NAME_CHARS),
                        );
                    });
                    let safe = editing
                        && session.stamp.file.is_some()
                        && !session.branch.trim().is_empty()
                        && session.saved.is_none();
                    if ui
                        .add_enabled(safe, mint_button("Сохранить как ветку"))
                        .clicked()
                    {
                        action = Some(Action::Save);
                    }
                }
            }
        }
    });
    if session.page == Page::Preview && session.result.is_some() && session.stamp.file.is_none() {
        muted(ui, "Чтобы создать ветку, сначала сохраните текущий проект, затем заново постройте и проверьте черновик.");
    }
    action
}

fn inputs(ui: &mut egui::Ui, session: &mut Session) -> Option<Action> {
    let mut action = None;
    let cut = session.stamp.cut.clone();
    ui.label(Rich::new("Звук на таймлайне").strong());
    let old_id = session.audio_id;
    let current_audio = cut
        .audio
        .iter()
        .find(|audio| Some(audio.id) == session.audio_id);
    let title =
        current_audio.map_or_else(|| "Выберите включённую A-дорожку".to_string(), audio_title);
    egui::ComboBox::from_id_salt("autocut21.audio")
        .selected_text(title)
        .width(ui.available_width().min(470.0))
        .show_ui(ui, |ui| {
            for audio in cut
                .audio
                .iter()
                .filter(|audio| eligible_audio(&cut, audio.id))
            {
                ui.selectable_value(&mut session.audio_id, Some(audio.id), audio_title(audio));
            }
        });
    if session.audio_id != old_id {
        (session.start, session.end) = default_range(&cut, session.audio_id);
        session.drop_grid();
    }
    let old_range = (session.start, session.end);
    ui.horizontal_wrapped(|ui| {
        ui.label("Начало, мс");
        ui.add(
            egui::DragValue::new(&mut session.start)
                .range(0..=TIME_LIMIT)
                .speed(5.0),
        );
        ui.label("Конец, мс");
        ui.add(
            egui::DragValue::new(&mut session.end)
                .range(0..=TIME_LIMIT)
                .speed(5.0),
        );
    });
    if old_range != (session.start, session.end) {
        session.drop_grid();
    }
    if let Some(audio) = cut
        .audio
        .iter()
        .find(|audio| Some(audio.id) == session.audio_id)
    {
        muted(
            ui,
            format!(
                "Границы аудио: {}–{} мс. Можно выбрать до 45 с внутри клипа.",
                audio.start_ms,
                audio.end_ms()
            ),
        );
    }
    let valid = session.valid_audio_range();
    if !valid {
        ui.label(
            Rich::new("Проверьте начало, конец и длину участка аудио.")
                .small()
                .color(C::LIGHT_RED),
        );
    }
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(&mut session.confirmed, "Я проверил маркеры");
        if ui
            .add_enabled(
                valid && session.confirmed,
                egui::Button::new("Подтвердить маркеры"),
            )
            .clicked()
        {
            action = Some(Action::Grid(Origin::Manual));
        }
        if ui
            .add_enabled(valid, egui::Button::new("Проанализировать дорожку"))
            .clicked()
        {
            action = Some(Action::Grid(Origin::Analyzed));
        }
    });
    muted(ui, "Это разные источники сетки. Сомнительный анализ не заменяется маркерами автоматически и не меняет монтаж.");
    grid_caption(ui, session.grid.as_ref());
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        ui.label(Rich::new("Выбор кадров V1").strong());
        ui.label(
            Rich::new(format!("Отмечено: {}", session.videos.len()))
                .small()
                .color(design::MINT),
        );
        muted(ui, "Клипы идут в порядке таймлайна.");
    });
    for clip in &cut.base.clips {
        let eligible = session.available_videos.contains(&clip.id);
        let mut checked = session.videos.contains(&clip.id);
        let label = format!(
            "#{}  {}  /  {}–{} мс исходника",
            clip.id,
            name(&clip.media.path),
            clip.in_ms,
            clip.out_ms
        );
        let can_add = checked || session.videos.len() < MAX_AUTOCUT_DECISIONS;
        let response = ui
            .add_enabled(
                eligible && can_add,
                egui::Checkbox::new(&mut checked, label),
            )
            .on_disabled_hover_text(if eligible {
                "Сначала снимите отметку с другого клипа. Максимум 18 источников."
            } else {
                "Нужен обычный клип V1 на 1×, без переходов у краёв и отделённого звука."
            });
        if response.changed() {
            if checked {
                session.videos.insert(clip.id);
            } else {
                session.videos.remove(&clip.id);
            }
            session.drop_plan();
        }
    }
    action
}

fn audio_title(audio: &AudioClip) -> String {
    format!(
        "A{} · {} · #{}",
        u16::from(audio.track) + 1,
        name(&audio.path),
        audio.id
    )
}
fn grid_caption(ui: &mut egui::Ui, grid: Option<&BoundGrid>) {
    if let Some(grid) = grid {
        let label = match grid {
            BoundGrid::Manual(_) => "Источник сетки: маркеры, явно подтверждённые вами. Это не результат распознавания.",
            BoundGrid::Analyzed(_) => "Источник сетки: локальный анализ устойчивого ритма. Оценка, а не гарантия каждого удара.",
        };
        let model = grid.grid();
        let detail = model.confidence.map_or_else(
            || format!("{} · Опоры: {}", label, model.samples.len()),
            |confidence| {
                format!(
                    "{} · Опоры: {} · Оценка согласованности {:.0}%.",
                    label,
                    model.samples.len(),
                    confidence * 100.0
                )
            },
        );
        ui.label(Rich::new(detail).small().color(design::MINT));
    }
}

fn decisions(ui: &mut egui::Ui, session: &mut Session) -> Option<Action> {
    let mut action = None;
    grid_caption(ui, session.grid.as_ref());
    let old = (session.every, session.minimum);
    ui.horizontal_wrapped(|ui| {
        ui.label("Каждые N битов");
        ui.add(egui::DragValue::new(&mut session.every).range(1..=4));
        ui.label("Минимум клипа, мс");
        ui.add(
            egui::DragValue::new(&mut session.minimum)
                .range(250..=3000)
                .speed(5.0),
        );
        let button = if session.plan.is_some() {
            "Пересчитать план"
        } else {
            "Построить план по этой сетке"
        };
        if ui.button(button).clicked() {
            action = Some(Action::Plan);
        }
    });
    if old != (session.every, session.minimum) {
        if old.0 != session.every {
            session.excluded.clear();
        }
        session.drop_plan();
        session.message("Параметры изменились. Пересчитайте план.", false);
    }
    if let Some(plan) = &session.plan {
        muted(ui, format!("Фрагменты: {} · длина {:.2} с. Смещение бита относительно кадра показано в сэмплах 48 кГц.", plan.decisions.len(), plan.timeline.duration_ms() as f64 / 1000.0));
        for (index, cut) in plan.decisions.iter().enumerate() {
            ui.horizontal_wrapped(|ui| {
                let title = session
                    .stamp
                    .cut
                    .base
                    .clips
                    .iter()
                    .find(|c| c.id == cut.source_id)
                    .map_or_else(
                        || format!("V1 #{}", cut.source_id),
                        |clip| name(&clip.media.path),
                    );
                ui.label(Rich::new(format!("{}  {}", index + 1, title)).strong());
                muted(
                    ui,
                    format!(
                        "{}–{} мс · исходник {}–{} мс · кадр {} · {:+} сэмпл.",
                        cut.start_ms,
                        cut.end_ms,
                        cut.source_in_ms,
                        cut.source_out_ms,
                        cut.frame,
                        cut.error_samples
                    ),
                );
                if cut.frame > 0 && interior_beat(cut.beat_sample, session.start, session.end) {
                    if ui
                        .small_button("Пропустить бит")
                        .on_hover_text(format!("{} сэмпл. 48 кГц", cut.beat_sample))
                        .clicked()
                    {
                        action = Some(Action::Exclude(cut.beat_sample));
                    }
                }
            });
            ui.separator();
        }
    }
    if !session.excluded.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.label("Пропущенные биты");
            for sample in &session.excluded {
                if ui
                    .small_button(format!("Вернуть {:.3} с", *sample as f64 / 48_000.0))
                    .clicked()
                {
                    action = Some(Action::Include(*sample));
                }
            }
        });
    }
    action
}

fn interior_beat(sample: u64, start: u64, end: u64) -> bool {
    start.saturating_mul(48) < sample && sample < end.saturating_mul(48)
}
fn preview_panel(ui: &mut egui::Ui, session: &Session, height: f32) {
    let Some(rendered) = &session.result else {
        muted(
            ui,
            "Первый кадр появится после настоящего локального рендера.",
        );
        return;
    };
    let preview = &rendered.preview;
    ui.horizontal_wrapped(|ui| {
        ui.label(Rich::new("Программа черновика").strong());
        muted(
            ui,
            format!(
                "{}×{} / {} FPS · {:.2} / {:.2} с",
                preview.width,
                preview.height,
                preview.fps,
                session.last_frame as f64 / 1000.0,
                preview.media.duration_ms as f64 / 1000.0
            ),
        );
    });
    let viewer_height = (height - 75.0).clamp(150.0, 365.0);
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), viewer_height),
        Sense::hover(),
    );
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 4.0, design::MONITOR);
    let tex = &rendered.texture;
    let size = tex.size_vec2();
    let scale = (rect.width() / size.x).min(rect.height() / size.y);
    p.image(
        tex.id(),
        Rect::from_center_size(rect.center(), size * scale),
        Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
        C::WHITE,
    );
    muted(ui, "Сохранится только эта проверенная версия в отдельную ветку. Текущий проект не будет перезаписан.");
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn candidate_does_not_acquire_a_held_render_gate_after_cancellation() {
        let gate = Mutex::new(());
        let renderer_is_busy = gate.lock().unwrap();
        let cancel = AtomicBool::new(true);
        assert!(candidate_render_gate(&gate, &cancel).is_err());
        drop(renderer_is_busy);
        cancel.store(false, Ordering::Release);
        assert!(candidate_render_gate(&gate, &cancel).is_ok());
    }

    #[test]
    fn only_interior_absolute_sample_can_be_skipped() {
        assert!(!interior_beat(48_000, 1000, 2000));
        assert!(interior_beat(48_001, 1000, 2000));
        assert!(interior_beat(95_999, 1000, 2000));
        assert!(!interior_beat(96_000, 1000, 2000));
    }

    #[test]
    fn frame_upload_rejects_bad_dimensions_or_incomplete_poster() {
        assert!(frame_image(2, 1, &[7; 8]).is_some());
        assert!(frame_image(2, 1, &[7; 7]).is_none());
        assert!(frame_image(0, 1, &[]).is_none());
    }
}
