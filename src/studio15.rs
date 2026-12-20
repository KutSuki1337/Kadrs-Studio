use super::*;
use kadrs::{
    media_source_witness::MediaSourceWitness,
    rhythm::{
        analyze_rhythm, BeatMarker, RhythmAnalysis, MAX_BEAT_MARKERS, MAX_RHYTHM_ANALYSIS_MS,
        RHYTHM_SAMPLE_RATE,
    },
    rhythm_decode::decode_rhythm_audio_reviewed,
    timeline::{AudioClip, Track},
};
use std::collections::BTreeSet;

#[path = "studio_rhythm_anchored.rs"]
mod anchored;

const MODAL_ID: &str = "kadrs.rhythm.v15";
const SAMPLES_PER_MS: u64 = RHYTHM_SAMPLE_RATE as u64 / 1000;
const STALE_RHYTHM_SOURCE: &str =
    "Исходный звук изменился. Проанализируйте участок заново. Маркеры не изменились.";

#[derive(Clone, Debug, PartialEq, Eq)]
struct SourceStamp {
    id: u64,
    path: PathBuf,
    source_duration_ms: u64,
    in_ms: u64,
    out_ms: u64,
    start_ms: u64,
    track: u8,
}

impl From<&AudioClip> for SourceStamp {
    fn from(clip: &AudioClip) -> Self {
        Self {
            id: clip.id,
            path: clip.path.clone(),
            source_duration_ms: clip.source_duration_ms,
            in_ms: clip.in_ms,
            out_ms: clip.out_ms,
            start_ms: clip.start_ms,
            track: clip.track,
        }
    }
}

impl SourceStamp {
    fn len_ms(&self) -> u64 {
        self.out_ms.saturating_sub(self.in_ms)
    }

    fn matches(&self, clip: &AudioClip) -> bool {
        self.id == clip.id
            && self.path == clip.path
            && self.source_duration_ms == clip.source_duration_ms
            && self.in_ms == clip.in_ms
            && self.out_ms == clip.out_ms
            && self.start_ms == clip.start_ms
            && self.track == clip.track
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Request {
    clip: SourceStamp,
    offset_ms: u64,
    duration_ms: u64,
}

impl Request {
    fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            (1..=MAX_RHYTHM_ANALYSIS_MS).contains(&self.duration_ms),
            "Длительность анализа: от 1 мс до {} с.",
            MAX_RHYTHM_ANALYSIS_MS / 1000
        );
        let offset_end = self
            .offset_ms
            .checked_add(self.duration_ms)
            .context("Слишком большой участок анализа.")?;
        anyhow::ensure!(
            offset_end <= self.clip.len_ms(),
            "Участок выходит за обрезку исходника."
        );
        let end = self
            .clip
            .in_ms
            .checked_add(offset_end)
            .context("Слишком большое время исходника.")?;
        anyhow::ensure!(
            end <= self.clip.source_duration_ms,
            "Участок выходит за исходный файл."
        );
        self.origin_sample()?;
        Ok(())
    }

    fn source_range(&self) -> Result<(u64, u64)> {
        self.validate()?;
        let start = self.clip.in_ms + self.offset_ms;
        Ok((start, start + self.duration_ms))
    }

    fn origin_sample(&self) -> Result<u64> {
        self.clip
            .start_ms
            .checked_add(self.offset_ms)
            .and_then(|ms| ms.checked_mul(SAMPLES_PER_MS))
            .context("Позиция участка не помещается на таймлайне.")
    }

    fn authored_sample(&self, relative: u64) -> Result<u64> {
        self.validate()?;
        anyhow::ensure!(
            relative < self.duration_ms * SAMPLES_PER_MS,
            "Маркер выходит за выбранный участок."
        );
        self.origin_sample()?
            .checked_add(relative)
            .context("Слишком большое время маркера.")
    }
}

struct Candidate {
    request: Request,
    analysis: RhythmAnalysis,
    // A description without an accepted grid never retains authority.
    source: Option<Arc<MediaSourceWitness>>,
}

struct AnalyzedRhythm {
    analysis: RhythmAnalysis,
    source: Option<Arc<MediaSourceWitness>>,
}

impl Candidate {
    fn silent_gap_timeline_samples(&self) -> Option<[u64; 2]> {
        let gap = self.analysis.silent_gap.as_ref()?;
        Some([
            self.request.authored_sample(gap.first_missing_sample).ok()?,
            self.request.authored_sample(gap.second_missing_sample).ok()?,
        ])
    }
}

fn analysis_status(analysis: &RhythmAnalysis) -> &'static str {
    if analysis.grid.is_some() {
        "Найдена устойчивая сетка. Она появится на таймлайне только после применения."
    } else if analysis.silent_gap.is_some() {
        "Сетка не построена. Маркеры не изменились."
    } else {
        "Устойчивую сетку не удалось определить. Автоматические маркеры не созданы."
    }
}

struct Job {
    request: Request,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Event>,
    reading: bool,
}

enum Event {
    Analyzing,
    Done(Result<AnalyzedRhythm>),
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub(super) struct RhythmUi {
    open: bool,
    tab: Tab,
    source: Option<SourceStamp>,
    offset_ms: u64,
    duration_ms: u64,
    job: Option<Job>,
    candidate: Option<Candidate>,
    anchored: anchored::AnchoredUi,
    marker_id: Option<u64>,
    edit: Option<MarkerEdit>,
    status: Option<(String, bool)>,
}

struct MarkerEdit {
    id: u64,
    original: u64,
    sample: String,
}

impl MarkerEdit {
    fn new(marker: &BeatMarker) -> Self {
        Self {
            id: marker.id,
            original: marker.sample,
            sample: marker.sample.to_string(),
        }
    }

    fn parsed(&self) -> Option<u64> {
        self.sample.trim().parse().ok()
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Tab {
    #[default]
    Analyze,
    Markers,
    Anchored,
}

#[derive(Clone, Copy)]
enum Action {
    Close,
    Source(u64),
    Analyze,
    Cancel,
    AddGrid,
    ReviewAnchored,
    ApplyAnchored,
    DiscardAnchored,
    AnchoredRegion,
    Manual,
    SelectMarker(u64),
    Seek(u64),
    EditMarker,
    RemoveMarker(u64),
}

impl RhythmUi {
    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    fn close(&mut self) {
        self.open = false;
        self.anchored = anchored::AnchoredUi::default();
        self.job = None;
        if self
            .candidate
            .as_ref()
            .is_some_and(|candidate| candidate.source.is_some())
        {
            self.candidate = None;
        }
        self.edit = None;
        self.status = None;
    }

    fn info(&mut self, text: impl Into<String>) {
        self.status = Some((text.into(), false));
    }

    fn error(&mut self, text: impl Into<String>) {
        self.status = Some((text.into(), true));
    }

    fn select_source(&mut self, clip: Option<&AudioClip>) {
        if let Some((old, new)) = self.source.as_ref().zip(clip) {
            if old.matches(new) {
                return;
            }
        } else if self.source.is_none() && clip.is_none() {
            return;
        }
        let was_running = self.job.take().is_some();
        let had_result = self.candidate.take().is_some();
        self.anchored = anchored::AnchoredUi::default();
        self.source = clip.map(SourceStamp::from);
        self.offset_ms = 0;
        self.duration_ms = self
            .source
            .as_ref()
            .map_or(0, |source| source.len_ms().min(MAX_RHYTHM_ANALYSIS_MS));
        self.status = None;
        if was_running || had_result {
            self.info("Клип или его положение изменились. Старый анализ не применяется.");
        }
    }

    fn selection_request(&self) -> Result<Request> {
        let request = Request {
            clip: self
                .source
                .clone()
                .context("Выберите размещённый аудиоклип.")?,
            offset_ms: self.offset_ms,
            duration_ms: self.duration_ms,
        };
        request.validate()?;
        Ok(request)
    }

    fn set_range(&mut self, offset_ms: u64, duration_ms: u64) {
        if (self.offset_ms, self.duration_ms) != (offset_ms, duration_ms) {
            (self.offset_ms, self.duration_ms) = (offset_ms, duration_ms);
            self.anchored.discard();
            if self.candidate.take().is_some() {
                self.info("Участок изменён. Запустите анализ заново.");
            }
        }
    }

    fn select_marker(&mut self, marker: Option<&BeatMarker>) {
        self.marker_id = marker.map(|marker| marker.id);
        self.edit = marker.map(MarkerEdit::new);
    }

    fn sync_marker(&mut self, markers: &[BeatMarker], cursor: u64) {
        let active = self
            .marker_id
            .and_then(|id| markers.iter().find(|marker| marker.id == id))
            .or_else(|| {
                markers
                    .iter()
                    .min_by_key(|marker| marker.sample.abs_diff(cursor))
            });
        if self.edit.as_ref().map(|edit| (edit.id, edit.original))
            != active.map(|marker| (marker.id, marker.sample))
        {
            self.select_marker(active);
        }
    }
}

impl Studio {
    pub(super) fn rhythm_open(&mut self, ctx: &egui::Context) {
        let selected = match self.choice {
            Some(Selection::Audio(id)) => Some(id),
            _ => self.rhythm15.source.as_ref().map(|source| source.id),
        };
        let clip = selected
            .and_then(|id| self.cut.audio.iter().find(|clip| clip.id == id))
            .or_else(|| self.cut.audio.first());
        self.rhythm15.select_source(clip);
        self.rhythm15.anchored.discard();
        self.rhythm15.tab = Tab::Analyze;
        self.rhythm15.open = true;
        ctx.request_repaint();
    }

    pub(super) fn rhythm_open_at(&mut self, ctx: &egui::Context, id: u64) {
        let Some(clip) = self.cut.audio.iter().find(|clip| clip.id == id) else {
            return;
        };
        self.rhythm15.select_source(Some(clip));
        self.rhythm15.anchored.discard();
        self.rhythm15.tab = Tab::Analyze;
        self.rhythm15.open = true;
        ctx.request_repaint();
    }

    pub(super) fn rhythm_open_marker(&mut self, ctx: &egui::Context, id: u64) {
        let Some(marker) = self.cut.beat_markers.iter().find(|marker| marker.id == id) else {
            return;
        };
        self.rhythm15.select_marker(Some(marker));
        self.rhythm15.anchored.discard();
        self.rhythm15.tab = Tab::Markers;
        self.rhythm15.open = true;
        ctx.request_repaint();
    }

    pub(super) fn rhythm_window(&mut self, ctx: &egui::Context) {
        if !self.rhythm15.open {
            return;
        }
        let current = self
            .rhythm15
            .source
            .as_ref()
            .and_then(|source| self.cut.audio.iter().find(|clip| clip.id == source.id))
            .or_else(|| self.cut.audio.first());
        self.rhythm15.select_source(current);
        self.rhythm_poll(ctx);
        let was_anchored = self.rhythm15.tab == Tab::Anchored;
        let anchored_blocked = self.anchored_rhythm_blocked(ctx);
        self.sync_anchored_rhythm(ctx, anchored_blocked.is_none());
        let clips = &self.cut.audio;
        let cursor = cursor_sample(self.at, self.len());
        let canvas = sample_ms(self.len());
        let markers = &self.cut.beat_markers;
        self.rhythm15.sync_marker(markers, cursor);

        let screen = ctx.screen_rect();
        let width = (screen.width() - 52.0).clamp(280.0, 558.0);
        let body_height = (screen.height() - 167.0).clamp(155.0, 625.0);
        let frame = egui::Frame::popup(&ctx.style())
            .fill(design::PANEL)
            .stroke(egui::Stroke::new(1.0_f32, design::LINE))
            .corner_radius(6_u8)
            .inner_margin(16);
        let response = egui::Modal::new(egui::Id::new(MODAL_ID))
            .frame(frame)
            .backdrop_color(C::from_black_alpha(155))
            .show(ctx, |ui| {
                ui.set_width(width);
                let mut action = None;
                ui.horizontal(|ui| {
                    ui.heading(Rich::new("Kadrs Rhythm").strong().size(21.0));
                    ui.label(Rich::new("48 кГц").small().monospace().color(design::MINT));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("×").on_hover_text("Закрыть Rhythm").clicked() { action = Some(Action::Close); }
                    });
                });
                ui.weak("Анализ локального звука. Маркеры не меняют темп, звук и нарезку автоматически.");
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    ui.selectable_value(&mut self.rhythm15.tab, Tab::Analyze, "Анализ");
                    ui.selectable_value(&mut self.rhythm15.tab, Tab::Markers, format!("Маркеры · {}", markers.len()));
                    ui.selectable_value(&mut self.rhythm15.tab, Tab::Anchored, "Ручная сетка");
                });
                let is_anchored = self.rhythm15.tab == Tab::Anchored;
                if is_anchored != was_anchored {
                    self.rhythm15.anchored.discard();
                }
                egui::ScrollArea::vertical()
                    .id_salt(if is_anchored { "kadrs.rhythm.anchored.body" } else { "kadrs.rhythm.body" })
                    .max_height(body_height)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        let selected = match self.rhythm15.tab {
                            Tab::Analyze => analysis_panel(ui, &mut self.rhythm15, clips, &self.cut.audio_tracks, markers, self.at, self.progress.is_some()),
                            Tab::Markers => marker_panel(ui, &mut self.rhythm15, markers, canvas, cursor),
                            Tab::Anchored => anchored::panel(ui, &mut self.rhythm15, anchored_blocked),
                        };
                        if selected.is_some() && is_anchored == was_anchored
                            && (!is_anchored || !matches!(action, Some(Action::Close)))
                        {
                            action = selected;
                        }
                    });
                ui.separator();
                if !is_anchored {
                    if let Some((notice, error)) = &self.rhythm15.status {
                        ui.label(Rich::new(notice).color(if *error { C::LIGHT_RED } else { design::MUTED }));
                    }
                }
                if ui.button("Закрыть").clicked() {
                    action = Some(Action::Close);
                }
                action
            });
        let is_anchored = self.rhythm15.tab == Tab::Anchored;
        let action = if was_anchored || is_anchored {
            if !response.is_top_modal {
                self.rhythm15.anchored.retire_covered();
            }
            anchored::modal_action(
                was_anchored,
                is_anchored,
                response.is_top_modal,
                response.should_close(),
                response.inner,
            )
        } else {
            response
                .inner
                .or_else(|| response.should_close().then_some(Action::Close))
        };
        if let Some(action) = action {
            self.rhythm_action(ctx, action);
        }
    }

    fn rhythm_poll(&mut self, ctx: &egui::Context) {
        loop {
            let Some(job) = &mut self.rhythm15.job else {
                return;
            };
            let event = match job.rx.try_recv() {
                Ok(event) => event,
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(90));
                    return;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    Event::Done(Err(anyhow::anyhow!("Поток анализа остановился.")))
                }
            };
            match event {
                Event::Analyzing => job.reading = false,
                Event::Done(result) => {
                    let request = job.request.clone();
                    let canceled = job.cancel.load(Ordering::Relaxed);
                    self.rhythm15.job = None;
                    if canceled {
                        self.rhythm15.info("Анализ отменён. Маркеры не изменились.");
                    } else if self
                        .rhythm15
                        .selection_request()
                        .as_ref()
                        .is_ok_and(|current| *current == request)
                        && self.cut.audio.iter().any(|clip| request.clip.matches(clip))
                    {
                        match result {
                            Ok(AnalyzedRhythm { analysis, source }) => {
                                // This only runs on the one completed job event, not on paint.
                                if source.as_ref().is_some_and(|source| {
                                    source.revalidate_at(&request.clip.path).is_err()
                                }) {
                                    self.rhythm15.candidate = None;
                                    self.rhythm15.error(STALE_RHYTHM_SOURCE);
                                } else {
                                    self.rhythm15.info(analysis_status(&analysis));
                                    self.rhythm15.candidate = Some(Candidate {
                                        request,
                                        analysis,
                                        source,
                                    });
                                }
                            }
                            Err(error) => self
                                .rhythm15
                                .error(format!("Не удалось проанализировать аудио: {error:#}")),
                        }
                    } else {
                        self.rhythm15
                            .info("Клип или участок изменились. Результат отброшен.");
                    }
                    return;
                }
            }
        }
    }

    fn rhythm_start(&mut self, ctx: &egui::Context) {
        if self.rhythm15.job.is_some() || self.progress.is_some() {
            return;
        }
        let result = (|| {
            let request = self.rhythm15.selection_request()?;
            anyhow::ensure!(
                self.cut.audio.iter().any(|clip| request.clip.matches(clip)),
                "Аудиоклип изменился; выберите его заново."
            );
            let (start, end) = request.source_range()?;
            let tools = self.tools()?;
            let (tx, rx) = mpsc::channel();
            let cancel = Arc::new(AtomicBool::new(false));
            let (worker_cancel, worker_ctx, path) =
                (cancel.clone(), ctx.clone(), request.clip.path.clone());
            thread::Builder::new()
                .name("kadrs-rhythm".into())
                .spawn(move || {
                    let result = (|| {
                        let decoded =
                            decode_rhythm_audio_reviewed(&tools, &path, start, end, &worker_cancel)?;
                        anyhow::ensure!(!worker_cancel.load(Ordering::Relaxed), "Анализ отменён.");
                        let _ = tx.send(Event::Analyzing);
                        worker_ctx.request_repaint();
                        let analysis = analyze_rhythm(&decoded.frames, &worker_cancel)?;
                        anyhow::ensure!(!worker_cancel.load(Ordering::Relaxed), "Анализ отменён.");
                        decoded
                            .source
                            .revalidate_at(&path)
                            .context(STALE_RHYTHM_SOURCE)?;
                        let source = analysis.grid.is_some().then_some(decoded.source);
                        Ok(AnalyzedRhythm { analysis, source })
                    })();
                    let _ = tx.send(Event::Done(result));
                    worker_ctx.request_repaint();
                })
                .context("Не удалось запустить фоновый анализ.")?;
            Ok::<_, anyhow::Error>(Job {
                request,
                cancel,
                rx,
                reading: true,
            })
        })();
        match result {
            Ok(job) => {
                self.rhythm15.candidate = None;
                self.rhythm15.status = None;
                self.rhythm15.job = Some(job);
                ctx.request_repaint_after(Duration::from_millis(90));
            }
            Err(error) => self.rhythm15.error(format!("{error:#}")),
        }
    }

    fn rhythm_apply_grid(&mut self) -> Result<()> {
        let candidate = self
            .rhythm15
            .candidate
            .as_ref()
            .context("Нет результата анализа.")?;
        let request = &candidate.request;
        anyhow::ensure!(
            self.rhythm15.selection_request()? == *request
                && self.cut.audio.iter().any(|clip| request.clip.matches(clip)),
            "Клип или участок изменились. Запустите новый анализ."
        );
        let grid = candidate
            .analysis
            .grid
            .as_ref()
            .context("Устойчивой сетки нет.")?;
        let samples = grid
            .beats
            .iter()
            .map(|relative| {
                let mapped =
                    self.cut
                        .map_rhythm_sample(request.clip.id, request.offset_ms, *relative)?;
                anyhow::ensure!(
                    mapped == request.authored_sample(*relative)?,
                    "Часы анализа и клипа не совпадают."
                );
                Ok(mapped)
            })
            .collect::<Result<Vec<_>>>()?;
        let (next, count) = merge(&self.cut.beat_markers, &samples)?;
        let current_source = candidate
            .source
            .as_ref()
            .context(STALE_RHYTHM_SOURCE)
            .and_then(|source| {
                source
                    .revalidate_at(&request.clip.path)
                    .context(STALE_RHYTHM_SOURCE)
            });
        if current_source.is_err() {
            self.rhythm15.candidate = None;
            bail!("{STALE_RHYTHM_SOURCE}");
        }
        if count == 0 {
            self.rhythm15.info("Эти маркеры уже есть на таймлайне.");
            return Ok(());
        }
        self.mutate(move |cut| cut.set_beat_markers(next))
            .context(self.note.0.clone())?;
        self.rhythm15.info(format!(
            "Добавлено маркеров: {count}. Исходник и клип не изменились."
        ));
        self.note(format!("Kadrs Rhythm: добавлено маркеров — {count}."));
        Ok(())
    }

    fn rhythm_action(&mut self, ctx: &egui::Context, action: Action) {
        match action {
            Action::Close => self.rhythm15.close(),
            Action::Source(id) => {
                let clip = self.cut.audio.iter().find(|item| item.id == id);
                self.rhythm15.select_source(clip);
            }
            Action::Analyze => self.rhythm_start(ctx),
            Action::Cancel => {
                if let Some(job) = &self.rhythm15.job {
                    job.cancel.store(true, Ordering::Relaxed);
                }
            }
            Action::AddGrid => {
                if let Err(error) = self.rhythm_apply_grid() {
                    self.rhythm15.error(format!("{error:#}"));
                }
            }
            Action::ReviewAnchored => self.review_anchored_rhythm(ctx),
            Action::ApplyAnchored => self.apply_anchored_rhythm(ctx),
            Action::DiscardAnchored => self.rhythm15.anchored.discard(),
            Action::AnchoredRegion => {
                self.rhythm15.anchored.discard();
                self.rhythm15.tab = Tab::Analyze;
            }
            Action::Seek(sample) => self.seek(rounded_ms(sample)),
            Action::Manual => {
                if self.len() == 0 {
                    return;
                }
                let sample = cursor_sample(self.at, self.len());
                match merge(&self.cut.beat_markers, &[sample]) {
                    Ok((next, 1)) => {
                        if self.mutate(move |cut| cut.set_beat_markers(next)).is_some() {
                            self.rhythm15.select_marker(
                                self.cut.beat_markers.iter().find(|m| m.sample == sample),
                            );
                            self.rhythm15.info("Маркер на курсоре добавлен вручную.");
                            self.note("Маркер ритма добавлен.");
                        } else {
                            self.rhythm15.error(self.note.0.clone());
                        }
                    }
                    Ok(_) => {
                        self.rhythm15.select_marker(
                            self.cut.beat_markers.iter().find(|m| m.sample == sample),
                        );
                        self.rhythm15.info("На курсоре уже есть маркер.");
                    }
                    Err(error) => self.rhythm15.error(format!("{error:#}")),
                }
            }
            Action::SelectMarker(id) => self
                .rhythm15
                .select_marker(self.cut.beat_markers.iter().find(|m| m.id == id)),
            Action::EditMarker => {
                let Some(edit) = &self.rhythm15.edit else {
                    return;
                };
                let Some(sample) = edit.parsed() else {
                    self.rhythm15
                        .error("Введите целый неотрицательный номер сэмпла.");
                    return;
                };
                if sample == edit.original {
                    return;
                }
                let id = edit.id;
                let mut next = self.cut.beat_markers.clone();
                if next.iter().any(|m| m.id != id && m.sample == sample) {
                    self.rhythm15.error("В этом сэмпле уже есть маркер.");
                    return;
                }
                let Some(marker) = next.iter_mut().find(|m| m.id == id) else {
                    return;
                };
                marker.sample = sample;
                if self.mutate(move |cut| cut.set_beat_markers(next)).is_some() {
                    self.rhythm15
                        .select_marker(self.cut.beat_markers.iter().find(|m| m.id == id));
                    self.rhythm15.info("Позиция маркера изменена.");
                } else {
                    self.rhythm15.error(self.note.0.clone());
                }
            }
            Action::RemoveMarker(id) => {
                let mut next = self.cut.beat_markers.clone();
                next.retain(|marker| marker.id != id);
                if self.mutate(move |cut| cut.set_beat_markers(next)).is_some() {
                    self.rhythm15.select_marker(None);
                    self.rhythm15.info("Маркер удалён. Отмена вернёт его.");
                    self.note("Маркер ритма удалён.");
                } else {
                    self.rhythm15.error(self.note.0.clone());
                }
            }
        }
    }
}

fn analysis_panel(
    ui: &mut egui::Ui,
    state: &mut RhythmUi,
    clips: &[AudioClip],
    tracks: &[Track],
    markers: &[BeatMarker],
    cursor_ms: u64,
    exporting: bool,
) -> Option<Action> {
    let mut action = None;
    section(ui, "РАЗМЕЩЁННЫЙ АУДИОКЛИП", design::MINT);
    let Some(clip) = state.source.as_ref() else {
        ui.weak("Сначала поместите локальный аудиоклип на аудиодорожку, например A1 или A2. Ручные маркеры доступны отдельно.");
        return None;
    };
    let clip = clip.clone();
    let busy = state.job.is_some();
    let label = audio_label(clip.track, &clip.path, clip.start_ms, clip.id, tracks);
    ui.add_enabled_ui(!busy, |ui| {
        egui::ComboBox::from_id_salt("kadrs.rhythm.source")
            .width(325.0)
            .selected_text(label)
            .show_ui(ui, |ui| {
                for candidate in clips {
                    if ui
                        .selectable_label(
                            candidate.id == clip.id,
                            audio_label(
                                candidate.track,
                                &candidate.path,
                                candidate.start_ms,
                                candidate.id,
                                tracks,
                            ),
                        )
                        .on_hover_text(candidate.path.display().to_string())
                        .clicked()
                    {
                        action = Some(Action::Source(candidate.id));
                    }
                }
            });
    });
    ui.weak(format!(
        "Обрезка исходника {}–{} мс · начало на таймлайне {} мс",
        clip.in_ms, clip.out_ms, clip.start_ms
    ))
    .on_hover_text(clip.path.display().to_string());
    if !tracks
        .iter()
        .any(|track| track.id == clip.track && track.enabled)
    {
        ui.weak("Дорожка приглушена; анализируется звук из исходника.");
    }

    ui.separator();
    section(ui, "УЧАСТОК ВНУТРИ КЛИПА", design::MINT);
    let mut offset = state.offset_ms;
    let mut duration = state.duration_ms;
    ui.add_enabled_ui(!busy && clip.len_ms() > 0, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label("Отступ");
            ui.add(
                egui::DragValue::new(&mut offset)
                    .speed(20.0)
                    .range(0..=clip.len_ms().saturating_sub(1))
                    .suffix(" мс"),
            );
            if ui.small_button("От курсора").clicked() {
                offset = cursor_ms
                    .saturating_sub(clip.start_ms)
                    .min(clip.len_ms().saturating_sub(1));
            }
            let remaining = clip
                .len_ms()
                .saturating_sub(offset)
                .min(MAX_RHYTHM_ANALYSIS_MS)
                .max(1);
            duration = duration.clamp(1, remaining);
            ui.label("Длина");
            ui.add(
                egui::DragValue::new(&mut duration)
                    .speed(20.0)
                    .range(1..=remaining)
                    .suffix(" мс"),
            );
        });
    });
    state.set_range(offset, duration);
    ui.weak(format!(
        "До {} с за анализ, только локальный исходный звук.",
        MAX_RHYTHM_ANALYSIS_MS / 1000
    ));
    if let Some(job) = &state.job {
        let canceled = job.cancel.load(Ordering::Relaxed);
        ui.horizontal_wrapped(|ui| {
            ui.spinner();
            ui.label(if canceled {
                "Отмена анализа…"
            } else if job.reading {
                "Читаем локальный звук…"
            } else {
                "Ищем устойчивую сетку…"
            });
            if ui
                .add_enabled(!canceled, egui::Button::new("Отменить анализ"))
                .clicked()
            {
                action = Some(Action::Cancel);
            }
        });
    } else if ui
        .add_enabled(
            !exporting && state.selection_request().is_ok(),
            mint_button("Анализировать участок"),
        )
        .on_disabled_hover_text("Выберите допустимый участок и дождитесь окончания экспорта.")
        .clicked()
    {
        action = Some(Action::Analyze);
    }

    if let Some(candidate) = &state.candidate {
        ui.separator();
        section(ui, "РЕЗУЛЬТАТ АНАЛИЗА", design::MINT);
        if let Some(grid) = &candidate.analysis.grid {
            let phase = candidate.request.authored_sample(grid.phase_sample).ok();
            ui.label(
                Rich::new(format!(
                    "≈{:.1} BPM · уверенность {:.0}%",
                    grid.bpm,
                    grid.confidence.clamp(0.0, 1.0) * 100.0,
                ))
                .strong(),
            );
            if let Some(sample) = phase {
                ui.weak(format!(
                    "Опорный бит {} мс в участке, на таймлайне {} мс. Шаг ≈{:.1} мс.",
                    ms_text(grid.phase_sample),
                    ms_text(sample),
                    grid.period_samples / SAMPLES_PER_MS as f64,
                ));
            }
            ui.weak("Уверенность — оценка алгоритма, не вероятность. Проверьте сетку на слух.");
            draw_candidates(ui, candidate);
            let placements = grid
                .beats
                .iter()
                .map(|beat| candidate.request.authored_sample(*beat))
                .collect::<Result<Vec<_>>>()
                .and_then(|positions| merge(markers, &positions).map(|(_, count)| count));
            match placements {
                Ok(count) => {
                    ui.weak(format!(
                        "{} кандидатов сетки · новых маркеров: {count}",
                        grid.beats.len()
                    ));
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(
                                !busy && count > 0 && candidate.source.is_some(),
                                mint_button("Добавить сетку на таймлайн"),
                            )
                            .clicked()
                        {
                            action = Some(Action::AddGrid);
                        }
                        if let Some(sample) = phase {
                            if ui.button("К опорному биту").clicked() {
                                action = Some(Action::Seek(sample));
                            }
                        }
                    });
                }
                Err(error) => {
                    ui.label(
                        Rich::new(format!("Сетка не добавлена: {error:#}")).color(C::LIGHT_RED),
                    );
                }
            }
        } else {
            if candidate.analysis.silent_gap.is_some() {
                ui.label(
                    Rich::new("Две расчётные позиции попали в почти цифровую тишину")
                        .strong()
                        .color(design::TITLE),
                );
                if let Some([first, second]) = candidate.silent_gap_timeline_samples() {
                    ui.weak(format!(
                        "Расчётные позиции на таймлайне: {first} и {second} сэмплов (48 кГц). Это не маркеры."
                    ));
                }
                ui.label("Попробуйте проанализировать более короткий участок до или после паузы.");
                ui.weak(format!(
                    "Обнаружено атак звука: {}. Сетка не построена.",
                    candidate.analysis.onsets.len(),
                ));
            } else {
                ui.label(
                    Rich::new("Устойчивой сетки нет")
                        .strong()
                        .color(design::TITLE),
                );
                ui.weak(format!(
                    "Обнаружено атак звука: {}. Они не считаются битами; BPM и фаза не определены.",
                    candidate.analysis.onsets.len(),
                ));
            }
            draw_candidates(ui, candidate);
        }
    }
    action
}

fn marker_panel(
    ui: &mut egui::Ui,
    state: &mut RhythmUi,
    markers: &[BeatMarker],
    canvas: u64,
    cursor: u64,
) -> Option<Action> {
    let mut action = None;
    section(ui, "МАРКЕРЫ ТАЙМЛАЙНА", design::MINT);
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(canvas > 0, egui::Button::new("+ Маркер на курсоре"))
            .on_disabled_hover_text("На пустом таймлайне нет позиции для маркера.")
            .clicked()
        {
            action = Some(Action::Manual);
        }
        ui.weak(format!(
            "Курсор {} мс · {} из {MAX_BEAT_MARKERS}",
            ms_text(cursor),
            markers.len()
        ));
    });
    if markers.is_empty() {
        ui.weak("Пока нет маркеров. Добавьте вручную или примените найденную сетку на вкладке «Анализ».");
        return action;
    }
    ui.separator();
    let selected = state
        .marker_id
        .and_then(|id| markers.iter().find(|marker| marker.id == id));
    egui::ComboBox::from_id_salt("kadrs.rhythm.markers")
        .width(220.0)
        .selected_text(selected.map_or_else(
            || "Выберите маркер".to_owned(),
            |marker| marker_label(marker, canvas),
        ))
        .show_ui(ui, |ui| {
            for marker in markers {
                if ui
                    .selectable_label(
                        state.marker_id == Some(marker.id),
                        marker_label(marker, canvas),
                    )
                    .clicked()
                {
                    action = Some(Action::SelectMarker(marker.id));
                }
            }
        });
    if let Some(edit) = &mut state.edit {
        ui.horizontal_wrapped(|ui| {
            let mut milliseconds =
                edit.parsed().unwrap_or(edit.original) as f64 / SAMPLES_PER_MS as f64;
            ui.label("Позиция");
            if ui
                .add(
                    egui::DragValue::new(&mut milliseconds)
                        .range(0.0..=u64::MAX as f64 / SAMPLES_PER_MS as f64)
                        .speed(2.0)
                        .fixed_decimals(3)
                        .suffix(" мс"),
                )
                .changed()
            {
                edit.sample = ((milliseconds * SAMPLES_PER_MS as f64).round() as u64).to_string();
            }
            ui.label("Точно");
            ui.add(
                egui::TextEdit::singleline(&mut edit.sample)
                    .id_salt("kadrs.rhythm.exact_marker")
                    .desired_width(86.0)
                    .font(egui::TextStyle::Monospace),
            )
            .on_hover_text("Номер сэмпла от начала проекта, 48 кГц.");
            ui.weak("сэмпл");
        });
        if edit.parsed().is_none() {
            ui.label(Rich::new("Нужен целый неотрицательный номер сэмпла.").color(C::LIGHT_RED));
        }
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    edit.parsed().is_some_and(|sample| sample != edit.original),
                    mint_button("Применить позицию"),
                )
                .clicked()
            {
                action = Some(Action::EditMarker);
            }
            if ui
                .add_enabled(edit.original < canvas, egui::Button::new("К маркеру"))
                .on_disabled_hover_text("Маркер за концом проекта.")
                .clicked()
            {
                action = Some(Action::Seek(edit.original));
            }
            if ui
                .button("Удалить маркер")
                .on_hover_text("Удаляет с таймлайна. Можно отменить.")
                .clicked()
            {
                action = Some(Action::RemoveMarker(edit.id));
            }
        });
    }
    action
}

fn audio_label(track: u8, path: &Path, start_ms: u64, id: u64, tracks: &[Track]) -> String {
    let code = format!("A{}", u16::from(track) + 1);
    let track = tracks
        .iter()
        .find(|lane| lane.id == track)
        .filter(|lane| lane.name != code)
        .map_or(code.clone(), |lane| format!("{code} {}", lane.name));
    format!("{track} · {} @ {} мс (#{id})", name(path), start_ms)
}

fn mint_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(Rich::new(text).strong().color(design::BACKGROUND)).fill(design::MINT)
}

fn draw_candidates(ui: &mut egui::Ui, candidate: &Candidate) {
    let (outer, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(168.0), 86.0),
        egui::Sense::hover(),
    );
    let painter = ui.painter_at(outer);
    painter.rect_filled(outer, design::RADIUS, design::MONITOR);
    let area = outer.shrink2(egui::vec2(12.0, 18.0));
    let samples = sample_ms(candidate.request.duration_ms).max(1);
    let x =
        |sample: u64| area.left() + area.width() * (sample.min(samples) as f32 / samples as f32);
    let floor = area.bottom();
    for tick in 0..=4 {
        let px = area.left() + area.width() * (tick as f32 / 4.0);
        painter.line_segment(
            [egui::pos2(px, area.top()), egui::pos2(px, floor)],
            egui::Stroke::new(1.0_f32, design::LINE),
        );
    }
    for onset in &candidate.analysis.onsets {
        let px = x(onset.sample);
        let y = floor - area.height() * 0.72 * onset.strength.clamp(0.05, 1.0);
        painter.line_segment(
            [egui::pos2(px, y), egui::pos2(px, floor)],
            egui::Stroke::new(1.0_f32, design::VIDEO),
        );
    }
    if let Some(grid) = &candidate.analysis.grid {
        for &beat in &grid.beats {
            let px = x(beat);
            painter.line_segment(
                [egui::pos2(px, area.top()), egui::pos2(px, floor)],
                egui::Stroke::new(1.35_f32, design::MINT.gamma_multiply(0.75)),
            );
        }
    }
    let font = egui::FontId::monospace(9.0);
    painter.text(
        egui::pos2(area.left(), outer.top() + 2.0),
        egui::Align2::LEFT_TOP,
        "АТАКИ",
        font.clone(),
        design::VIDEO,
    );
    if candidate.analysis.grid.is_some() {
        painter.text(
            egui::pos2(area.right(), outer.top() + 2.0),
            egui::Align2::RIGHT_TOP,
            "СЕТКА",
            font.clone(),
            design::MINT,
        );
    }
    painter.text(
        egui::pos2(area.left(), outer.bottom() - 2.0),
        egui::Align2::LEFT_BOTTOM,
        "0 мс",
        font.clone(),
        design::MUTED,
    );
    painter.text(
        egui::pos2(area.right(), outer.bottom() - 2.0),
        egui::Align2::RIGHT_BOTTOM,
        format!("{} мс", candidate.request.duration_ms),
        font,
        design::MUTED,
    );
}

fn sample_ms(ms: u64) -> u64 {
    ms.saturating_mul(SAMPLES_PER_MS)
}

fn cursor_sample(at_ms: u64, duration_ms: u64) -> u64 {
    sample_ms(at_ms).min(sample_ms(duration_ms).saturating_sub(1))
}

fn rounded_ms(sample: u64) -> u64 {
    sample.saturating_add(SAMPLES_PER_MS / 2) / SAMPLES_PER_MS
}

fn ms_text(sample: u64) -> String {
    let ms = sample / SAMPLES_PER_MS;
    let fraction = ((sample % SAMPLES_PER_MS) * 1000 + SAMPLES_PER_MS / 2) / SAMPLES_PER_MS;
    format!("{ms}.{fraction:03}")
}

fn marker_label(marker: &BeatMarker, canvas: u64) -> String {
    format!(
        "{} мс · #{}{}",
        ms_text(marker.sample),
        marker.id,
        if marker.sample >= canvas {
            " · вне проекта"
        } else {
            ""
        }
    )
}

fn merge(markers: &[BeatMarker], samples: &[u64]) -> Result<(Vec<BeatMarker>, usize)> {
    let mut present: BTreeSet<_> = markers.iter().map(|marker| marker.sample).collect();
    let novel: BTreeSet<_> = samples
        .iter()
        .copied()
        .filter(|sample| present.insert(*sample))
        .collect();
    anyhow::ensure!(
        markers.len().saturating_add(novel.len()) <= MAX_BEAT_MARKERS,
        "Лимит {MAX_BEAT_MARKERS} маркеров: сейчас {}, новых {}.",
        markers.len(),
        novel.len()
    );
    let count = novel.len();
    let mut next = markers.to_vec();
    let mut last_id = markers.iter().map(|m| m.id).max().unwrap_or(0);
    for sample in novel {
        last_id = last_id
            .checked_add(1)
            .context("Не осталось свободных ID маркера.")?;
        next.push(BeatMarker {
            id: last_id,
            sample,
        });
    }
    Ok((next, count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placed_offset_adds_to_timeline_only_and_source_trim_adds_to_seek_only() {
        let mut clip = AudioClip {
            id: 8,
            start_ms: 2_500,
            in_ms: 760,
            out_ms: 5_000,
            source_duration_ms: 8_000,
            path: PathBuf::from("sample.wav"),
            gain: 0.7,
            track: 1,
        };
        let stamp = SourceStamp::from(&clip);
        let request = Request {
            clip: stamp.clone(),
            offset_ms: 840,
            duration_ms: 1_000,
        };
        assert_eq!(request.source_range().unwrap(), (1_600, 2_600));
        assert_eq!(request.authored_sample(1).unwrap(), 160_321);
        assert!(request.authored_sample(48_000).is_err());
        assert!(stamp.matches(&clip));
        clip.start_ms += 1;
        assert!(!stamp.matches(&clip));
    }

    #[test]
    fn silent_gap_is_distinct_and_positions_use_timeline_clock_without_trim() {
        let request = Request {
            clip: SourceStamp {
                id: 8,
                path: PathBuf::from("sample.wav"),
                source_duration_ms: 8_000,
                in_ms: 760,
                out_ms: 5_000,
                start_ms: 2_500,
                track: 1,
            },
            offset_ms: 840,
            duration_ms: 2_000,
        };
        let mut candidate = Candidate {
            request,
            analysis: RhythmAnalysis {
                onsets: Vec::new(),
                grid: None,
                silent_gap: None,
            },
            source: None,
        };
        assert_eq!(candidate.silent_gap_timeline_samples(), None);
        assert!(analysis_status(&candidate.analysis).starts_with("Устойчивую сетку"));
        candidate.analysis.silent_gap = Some(kadrs::rhythm::RhythmSilentGap {
            first_missing_sample: 24_001,
            second_missing_sample: 48_003,
        });
        assert_eq!(
            candidate.silent_gap_timeline_samples(),
            Some([184_321, 208_323])
        );
        assert_eq!(
            analysis_status(&candidate.analysis),
            "Сетка не построена. Маркеры не изменились."
        );
        candidate.analysis.silent_gap.as_mut().unwrap().second_missing_sample = 96_000;
        assert_eq!(candidate.silent_gap_timeline_samples(), None);
    }

    #[test]
    fn merging_preserves_existing_markers_deduplicates_and_is_a_no_op_if_all_match() {
        let current = [BeatMarker { id: 8, sample: 10 }];
        let (merged, count) = merge(&current, &[24, 10, 24, 65]).unwrap();
        assert_eq!(count, 2);
        assert_eq!(
            merged.iter().map(|m| (m.id, m.sample)).collect::<Vec<_>>(),
            [(8, 10), (9, 24), (10, 65)]
        );
        let (again, count) = merge(&merged, &[24, 10, 24, 65]).unwrap();
        assert_eq!(count, 0);
        assert_eq!(
            again.iter().map(|m| (m.id, m.sample)).collect::<Vec<_>>(),
            [(8, 10), (9, 24), (10, 65)]
        );
    }
}
