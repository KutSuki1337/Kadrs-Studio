//! Read-only measurements of one exact frame interval in the current Program.
use super::*;
use kadrs::{
    audio_loudness::IntegratedLoudness,
    audio_range::{
        dbfs, AudioFrameRange, AudioLevels, AUDIO_SAMPLE_RATE, MAX_RANGE_SAMPLES,
        MAX_SOURCE_END_SAMPLES,
    },
    program_audio_levels::{
        measure_program_audio, measure_program_audio_extended, ExtendedProgramAudioLevels,
    },
};
use std::time::SystemTime;

const POLL: Duration = Duration::from_millis(200);
const RECHECK: Duration = Duration::from_millis(500);
const MAX_SECONDS: u64 = MAX_RANGE_SAMPLES / AUDIO_SAMPLE_RATE;
const MAX_END_SECONDS: u64 = MAX_SOURCE_END_SAMPLES / AUDIO_SAMPLE_RATE;

#[derive(Default)]
pub(super) struct AudioRangeUi {
    open: bool,
    source: Option<Bound>,
    fields: Bounds,
    job: Option<Job>,
    mode: MeasureMode,
    ready: Option<(Request, Measured)>,
    status: Option<(String, bool)>,
}

impl AudioRangeUi {
    fn cancel(&self) {
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Release);
        }
    }

    fn invalidate_results(&mut self) {
        self.cancel();
        self.ready = None;
        self.status = None;
    }

    fn close(&mut self) {
        self.invalidate_results();
        self.open = false;
        self.source = None;
        self.fields = Bounds::default();
        self.mode = MeasureMode::Basic;
    }

    fn begin_mode(&mut self, mode: MeasureMode) {
        self.invalidate_results();
        self.mode = mode;
    }

    fn fields_changed(&mut self, bounds: Bounds) {
        if self.fields != bounds {
            self.fields = bounds;
            self.invalidate_results();
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SourceKey {
    project: Option<PathBuf>,
    revision: u64,
    baked: PathBuf,
    clock: ProgramClock,
}

impl SourceKey {
    fn of(app: &Studio, draft: &Draft) -> Self {
        Self {
            project: app.file.clone(),
            revision: draft.rev,
            baked: draft.media.path.clone(),
            clock: draft.clock,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Seal {
    bytes: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl Seal {
    fn read(path: &Path) -> Option<Self> {
        // This is a cheap liveness check on the already-private bake. The
        // engine still independently verifies the selected streams and stat.
        let meta = std::fs::symlink_metadata(path).ok()?;
        if !meta.is_file() || meta.len() == 0 {
            return None;
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            bytes: meta.len(),
            modified: meta.modified().ok()?,
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }

    fn matches(&self, path: &Path) -> bool {
        Self::read(path).as_ref() == Some(self)
    }
}

struct Bound {
    key: SourceKey,
    has_audio: bool,
    seal: Option<Seal>,
    check_at: Instant,
}
impl Bound {
    fn new(key: SourceKey, has_audio: bool) -> Self {
        Self {
            seal: Seal::read(&key.baked),
            key,
            has_audio,
            check_at: Instant::now() + RECHECK,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
struct Bounds {
    start: u64,
    end: u64,
}
impl Bounds {
    fn at_cursor(clock: ProgramClock, cursor_ms: u64) -> Self {
        let fps = u64::from(clock.fps());
        let allowed_end = clock.frames().min(MAX_END_SECONDS * fps);
        let width = allowed_end.min(5 * fps);
        let start = clock.frame_at_ms(cursor_ms).min(allowed_end - width);
        Self {
            start,
            end: start + width,
        }
    }

    fn validate(self, clock: ProgramClock) -> std::result::Result<AudioFrameRange, &'static str> {
        let fps = u64::from(clock.fps());
        if AUDIO_SAMPLE_RATE % fps != 0 {
            return Err(
                "Для точного измерения частота кадров должна делить 48 000 Гц без остатка.",
            );
        }
        if self.start >= self.end || self.end > clock.frames() {
            return Err(
                "Укажите начало раньше конца внутри программы. Конец не входит в диапазон.",
            );
        }
        if self.end - self.start > MAX_SECONDS * fps {
            return Err("Измеряемый участок не должен превышать 120 секунд.");
        }
        if self.end > MAX_END_SECONDS * fps {
            return Err("Конец участка должен быть не позже 15 минут от начала программы.");
        }
        AudioFrameRange::new(clock, self.start, self.end)
            .map_err(|_| "Нет точного соответствия между границами кадра и стерео PCM.")
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
enum MeasureMode {
    #[default]
    Basic,
    Extended,
}

impl MeasureMode {
    fn running_label(self) -> &'static str {
        match self {
            Self::Basic => "Измеряем…",
            Self::Extended => "Измеряем LUFS-I и dBTP…",
        }
    }
}

#[derive(Clone, Copy)]
enum Measured {
    Basic(AudioLevels),
    Extended(ExtendedProgramAudioLevels),
}
impl Measured {
    fn basic(&self) -> &AudioLevels {
        match self {
            Self::Basic(levels) => levels,
            Self::Extended(levels) => &levels.basic,
        }
    }

    fn matches(&self, request: &Request) -> bool {
        let mode = match self {
            Self::Basic(_) => MeasureMode::Basic,
            Self::Extended(_) => MeasureMode::Extended,
        };
        request.mode == mode && self.basic().range == request.range
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Request {
    key: SourceKey,
    seal: Seal,
    range: AudioFrameRange,
    mode: MeasureMode,
}
impl Request {
    fn belongs_to(&self, state: &AudioRangeUi) -> bool {
        state.open
            && state.mode == self.mode
            && state.source.as_ref().is_some_and(|source| {
                source.key == self.key
                    && source.seal.as_ref() == Some(&self.seal)
                    && state.fields.start == self.range.start_frame()
                    && state.fields.end == self.range.end_frame()
            })
    }
}

struct Job {
    request: Request,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<Measured>>,
    started: Instant,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

#[derive(Clone, Copy)]
enum Action {
    Measure(MeasureMode),
    Cancel,
    Close,
}

impl Studio {
    pub(super) fn audio_range_open(&mut self, ctx: &egui::Context) {
        if !self.audio48.open {
            self.audio48.open = true;
            self.audio_range_sync(ctx);
        }
        ctx.request_repaint();
    }

    pub(super) fn audio_range_close(&mut self) {
        // Keep the worker until reply so repeated close/reopen and file
        // switches can never accumulate detached decoders.
        self.audio48.close();
    }

    pub(super) fn audio_range_busy(&self) -> bool {
        self.audio48.job.is_some()
    }

    fn audio_range_sync(&mut self, ctx: &egui::Context) {
        if !self.audio48.open {
            return;
        }
        let current = self
            .program_draft()
            .map(|d| (SourceKey::of(self, d), d.media.has_audio));
        let current_key = current.as_ref().map(|(key, _)| key);
        if self.audio48.source.as_ref().map(|s| &s.key) != current_key {
            self.audio48.invalidate_results();
            self.audio48.source = current.map(|(key, has_audio)| Bound::new(key, has_audio));
            self.audio48.fields = self
                .audio48
                .source
                .as_ref()
                .map_or_else(Bounds::default, |s| Bounds::at_cursor(s.key.clock, self.at));
        }
        let Some(source) = self.audio48.source.as_mut() else {
            return;
        };
        let now = Instant::now();
        if source.seal.is_some() && now >= source.check_at {
            source.check_at = now + RECHECK;
            if source
                .seal
                .as_ref()
                .is_some_and(|seal| !seal.matches(&source.key.baked))
            {
                source.seal = None;
                self.audio48.invalidate_results();
                return;
            }
        }
        if let Some(source) = &self.audio48.source {
            if source.seal.is_some() {
                ctx.request_repaint_after(source.check_at.saturating_duration_since(now));
            }
        }
    }

    pub(super) fn audio_range_tick(&mut self, ctx: &egui::Context) {
        if self.pending.is_some() || self.closing || self.exiting {
            self.audio_range_close();
        }
        self.audio_range_sync(ctx);
        let Some(job) = &self.audio48.job else {
            return;
        };
        let result = match job.rx.try_recv() {
            Ok(levels) => levels,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Поток измерения завершился без результата"))
            }
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(POLL);
                return;
            }
        };
        let job = self
            .audio48
            .job
            .take()
            .expect("drained Program audio worker");
        if !job.request.belongs_to(&self.audio48)
            || self
                .program_draft()
                .is_none_or(|d| SourceKey::of(self, d) != job.request.key)
        {
            return;
        }
        if !job.request.seal.matches(&job.request.key.baked) {
            if let Some(source) = &mut self.audio48.source {
                source.seal = None;
            }
            self.audio48.invalidate_results();
            return;
        }
        if job.cancel.load(Ordering::Acquire) {
            self.audio48.status = Some(("Измерение отменено.".into(), false));
            return;
        }

        match result {
            Ok(levels) if levels.matches(&job.request) => {
                self.audio48.ready = Some((job.request.clone(), levels));
                self.audio48.status = None;
            }
            Ok(_) => {
                self.audio48.status = Some((
                    "Результат не соответствует запрошенному диапазону.".into(),
                    true,
                ))
            }
            Err(error) => self.audio48.status = Some((short_error(&error), true)),
        }
        ctx.request_repaint();
    }

    pub(super) fn audio_range_window(&mut self, ctx: &egui::Context) {
        if !self.audio48.open {
            return;
        }
        // Clicks or a Program quality change can happen earlier in this frame
        // than the non-modal window without waiting for the next update.
        self.audio_range_sync(ctx);
        let screen = ctx.screen_rect();
        let cursor = self.at;
        let mut open = true;
        let shown = egui::Window::new("Уровни диапазона")
            .id(egui::Id::new("kadrs.audio.range"))
            .open(&mut open)
            .default_pos(egui::pos2(
                (screen.right() - 617.0).max(screen.left() + 10.0),
                screen.top() + 58.0,
            ))
            .default_width(555.0)
            .min_width(355.0)
            .max_height((screen.height() - 106.0).max(270.0))
            .vscroll(true)
            .show(ctx, |ui| audio_panel(ui, &mut self.audio48, cursor));
        let action = shown.and_then(|shown| shown.inner).flatten();
        if !open || matches!(action, Some(Action::Close)) {
            self.audio_range_close();
            return;
        }
        match action {
            Some(Action::Cancel) => self.audio48.cancel(),
            Some(Action::Measure(mode)) => self.audio_range_measure(ctx, mode),
            _ => {}
        }
    }

    fn audio_range_measure(&mut self, ctx: &egui::Context, mode: MeasureMode) {
        if !self.audio48.open
            || self.audio_range_busy()
            || self.pending.is_some()
            || self.closing
            || self.exiting
        {
            return;
        }
        let Some(draft) = self.program_draft().cloned() else {
            return;
        };
        let Some(source) = self
            .audio48
            .source
            .as_ref()
            .filter(|s| s.has_audio && s.key == SourceKey::of(self, &draft))
        else {
            return;
        };
        let Some(seal) = source
            .seal
            .as_ref()
            .filter(|seal| seal.matches(&source.key.baked))
            .cloned()
        else {
            return;
        };
        let Ok(range) = self.audio48.fields.validate(source.key.clock) else {
            return;
        };
        let request = Request {
            key: source.key.clone(),
            seal,
            range,
            mode,
        };
        // Mode changes are exclusively a direct press on one of the two buttons.
        self.audio48.begin_mode(mode);
        let tools = match self.tools() {
            Ok(tools) => tools,
            Err(error) => {
                self.audio48.status = Some((short_error(&error), true));
                return;
            }
        };
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = cancel.clone();
        let started = Instant::now();
        match thread::Builder::new()
            .name("kadrs-program-audio-range".into())
            .spawn(move || {
                // Moving Draft into the worker retains its app-owned temporary
                // MP4 for the entire exact measurement even after UI changes.
                let result = match mode {
                    MeasureMode::Basic => {
                        measure_program_audio(&tools, &draft.media, draft.clock, range, &token)
                            .map(Measured::Basic)
                    }
                    MeasureMode::Extended => measure_program_audio_extended(
                        &tools,
                        &draft.media,
                        draft.clock,
                        range,
                        &token,
                    )
                    .map(Measured::Extended),
                };
                drop(draft);
                let _ = tx.send(result);
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.audio48.job = Some(Job {
                    request,
                    cancel,
                    rx,
                    started,
                });
                ctx.request_repaint_after(POLL);
            }
            Err(_) => self.audio48.status = Some(("Не удалось запустить измерение.".into(), true)),
        }
    }
}

fn short_error(error: &anyhow::Error) -> String {
    let details = format!("{error:#}");
    let mut chars = details
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c });
    let mut excerpt: String = chars.by_ref().take(185).collect();
    if chars.next().is_some() {
        excerpt.push('…');
    }
    format!("Не удалось измерить диапазон: {excerpt}")
}

fn level_text(amplitude: f64) -> String {
    if amplitude == 0.0 {
        "−∞".into()
    } else {
        dbfs(amplitude).map_or_else(|| "н/д".into(), |db| format!("{db:+.2}"))
    }
}

fn integrated_text(value: IntegratedLoudness) -> String {
    match value {
        IntegratedLoudness::InsufficientDuration => "н/д · участок короче 400 мс".into(),
        IntegratedLoudness::BelowGate => "н/д · сигнал не прошёл порог громкости".into(),
        IntegratedLoudness::Lufs(lufs) if lufs.is_finite() => format!("{lufs:.1}"),
        IntegratedLoudness::Lufs(_) => "н/д".into(),
    }
}

fn true_peak_text(amplitude: f64) -> String {
    if amplitude == 0.0 {
        "−∞".into()
    } else {
        dbfs(amplitude).map_or_else(|| "н/д".into(), |db| format!("{db:+.1}"))
    }
}

fn extended_panel(ui: &mut egui::Ui, result: &ExtendedProgramAudioLevels) {
    ui.add_space(5.0);
    ui.horizontal_wrapped(|ui| {
        ui.strong("Интегральная громкость · LUFS-I");
        ui.monospace(integrated_text(result.integrated))
            .on_hover_text(
                "LUFS-I только для выбранного участка с порогами громкости и блоками по 400 мс.",
            );
    });
    let [l, r] = result.true_peak.map(true_peak_text);
    ui.horizontal_wrapped(|ui| {
        ui.strong("Оценка true peak · 4× · dBTP")
            .on_hover_text("Оценка пика между сэмплами, не точный максимум. За границами IN и OUT считаются нули, соседний звук не участвует.");
        ui.monospace(format!("L {l}"));
        ui.monospace(format!("R {r}"));
    });
}

fn audio_panel(ui: &mut egui::Ui, state: &mut AudioRangeUi, cursor_ms: u64) -> Option<Action> {
    ui.label(
        Rich::new("Программа · декодированный предварительный AAC, до регулятора проигрывателя")
            .color(design::MINT),
    );
    let clock = state.source.as_ref().map(|source| source.key.clock);
    let mut eligible = false;
    if let Some(clock) = clock {
        let fps = clock.fps();
        let raw_cursor = clock.frame_at_ms(cursor_ms);
        let mut bounds = state.fields;
        ui.horizontal_wrapped(|ui| {
            ui.label("Начало, кадр");
            ui.add(
                egui::DragValue::new(&mut bounds.start)
                    .clamp_existing_to_range(false)
                    .speed(1.0),
            );
            ui.label("Конец, кадр");
            ui.add(
                egui::DragValue::new(&mut bounds.end)
                    .clamp_existing_to_range(false)
                    .speed(1.0),
            );
            if bounds.end == clock.frames() {
                ui.weak("конец программы");
            }
        });
        ui.horizontal_wrapped(|ui| {
            if ui
                .button("Начало с курсора")
                .on_hover_text("Включая текущий кадр.")
                .clicked()
            {
                bounds.start = raw_cursor;
            }
            if ui
                .button("Конец с курсора")
                .on_hover_text("Сам текущий кадр не включается в диапазон.")
                .clicked()
            {
                bounds.end = raw_cursor;
            }
            if ui
                .button("Конец программы")
                .on_hover_text("Граница после последнего видимого кадра.")
                .clicked()
            {
                bounds.end = clock.frames();
            }
        });
        state.fields_changed(bounds);
        ui.weak(format!(
            "Курсор: кадр {raw_cursor} · {} · {fps} кадр/с. Измеряемый участок не меняется при скрабе.",
            frame_time_label(u128::from(raw_cursor), fps)
        ));
        match bounds.validate(clock) {
            Ok(range) => {
                eligible = state
                    .source
                    .as_ref()
                    .is_some_and(|s| s.has_audio && s.seal.is_some());
                ui.label(format!(
                    "Кадры [{}, {}) · {} / {}",
                    range.start_frame(),
                    range.end_frame(),
                    frame_time_label(u128::from(range.start_frame()), fps),
                    frame_time_label(u128::from(range.end_frame()), fps)
                ));
                ui.label(format!(
                    "PCM 48 000 Гц: [{}, {}) · {} стереокадров · {:.3} с",
                    range.start_sample(),
                    range.end_sample(),
                    range.sample_count(),
                    range.sample_count() as f64 / AUDIO_SAMPLE_RATE as f64
                ));
            }
            Err(error) => {
                ui.label(Rich::new(error).small().color(C::LIGHT_RED));
            }
        }
    } else {
        ui.weak(
            "Дождитесь готового текущего предпросмотра программы. Старые уровни не используются.",
        );
    }

    if let Some(source) = &state.source {
        if source.seal.is_none() {
            ui.label(Rich::new("Файл текущего предпросмотра недоступен или изменился. Дождитесь нового предпросмотра программы.").small().color(C::LIGHT_RED));
        } else if !source.has_audio {
            ui.weak("В текущем предпросмотре нет программной звуковой дорожки.");
        }
    }
    ui.weak(
        "Начало включается, конец исключается. До 120 с за раз; конец не позже 15 мин от начала.",
    );
    ui.separator();

    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                eligible && state.job.is_none(),
                egui::Button::new(Rich::new("Измерить").strong().color(design::MINT))
                    .fill(design::MINT_DARK),
            )
            .clicked()
        {
            action = Some(Action::Measure(MeasureMode::Basic));
        }
        if ui.add_enabled(eligible && state.job.is_none(),
            egui::Button::new("Измерить с LUFS-I и dBTP"))
            .on_hover_text("Добавляет интегральную громкость и оценку true peak в том же проходе по выбранному диапазону.")
            .clicked()
        {
            action = Some(Action::Measure(MeasureMode::Extended));
        }
        if let Some(job) = &state.job {
            let stopping = job.cancel.load(Ordering::Acquire);
            ui.spinner();
            ui.weak(if stopping {
                "Останавливаем…".to_owned()
            } else {
                format!("{} {} с", job.request.mode.running_label(), job.started.elapsed().as_secs())
            });
            if ui
                .add_enabled(!stopping, egui::Button::new("Отменить"))
                .clicked()
            {
                action = Some(Action::Cancel);
            }
        }
        if ui.button("Закрыть").clicked() {
            action = Some(Action::Close);
        }
    });

    if let Some((request, result)) = state
        .ready
        .as_ref()
        .filter(|(request, result)| request.belongs_to(state) && result.matches(request))
    {
        ui.add_space(4.0);
        ui.strong(format!(
            "Измерено {} стереокадров",
            request.range.sample_count()
        ));
        egui::Grid::new("program-audio-measures")
            .num_columns(4)
            .spacing([12.0, 3.0])
            .striped(true)
            .show(ui, |ui| {
                ui.weak("Канал");
                ui.strong("Пик сэмпла, dBFS");
                ui.strong("RMS, dBFS");
                ui.strong("Сэмплы ≥0 dBFS");
                ui.end_row();
                for (name, channel) in ["L", "R"].into_iter().zip(result.basic().channels.iter()) {
                    ui.label(name);
                    ui.monospace(level_text(channel.sample_peak));
                    ui.monospace(level_text(channel.rms));
                    ui.monospace(channel.full_scale_or_over.to_string());
                    ui.end_row();
                }
            });
        if let Measured::Extended(levels) = result {
            extended_panel(ui, levels);
        }
    }
    if let Some((message, error)) = &state.status {
        ui.label(Rich::new(message).small().color(if *error {
            C::LIGHT_RED
        } else {
            design::MUTED
        }));
    }
    if state.mode == MeasureMode::Extended {
        ui.weak("LUFS-I и dBTP относятся только к выбранному участку, не ко всему проекту или экспорту. Счётчик ≥0 dBFS не означает клиппинг.");
    } else {
        ui.weak("Это пик отдельных сэмплов и RMS, не true peak или LUFS. Счётчик ≥0 dBFS не означает клиппинг.");
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_range_keeps_program_end_distinct_and_never_clamps_manual_input() {
        let clock = ProgramClock::new(120, 721).unwrap();
        let initial = Bounds::at_cursor(clock, 2000);
        assert!(initial.start < initial.end && initial.end == 721);
        let last = Bounds {
            start: 720,
            end: 721,
        }
        .validate(clock)
        .unwrap();
        assert_eq!((last.start_sample(), last.end_sample()), (288_000, 288_400));
        assert!(Bounds {
            start: 720,
            end: 720
        }
        .validate(clock)
        .is_err());
        assert!(Bounds {
            start: 720,
            end: 722
        }
        .validate(clock)
        .is_err());
        let long = ProgramClock::new(24, 21_601).unwrap();
        assert!(Bounds {
            start: 0,
            end: 2_881
        }
        .validate(long)
        .is_err());
        assert!(Bounds {
            start: 21_600,
            end: 21_601
        }
        .validate(long)
        .is_err());
        assert!(Bounds { start: 0, end: 2 }
            .validate(ProgramClock::new(29, 100).unwrap())
            .is_err());
        assert_eq!(level_text(0.0), "−∞");
        assert_eq!(level_text(0.5), "-6.02");
    }

    #[test]
    fn result_matches_open_window_exact_bake_revision_range_and_mode_only() {
        let key = SourceKey {
            project: Some("example.kadrs".into()),
            revision: 6,
            baked: "/not-read/draft.mp4".into(),
            clock: ProgramClock::new(24, 100).unwrap(),
        };
        let seal = Seal {
            bytes: 42,
            modified: std::time::UNIX_EPOCH,
            #[cfg(unix)]
            identity: (1, 2, 3, 4),
        };
        let fields = Bounds { start: 1, end: 2 };
        let req = Request {
            key: key.clone(),
            seal: seal.clone(),
            range: fields.validate(key.clock).unwrap(),
            mode: MeasureMode::Basic,
        };
        let mut ui = AudioRangeUi {
            open: true,
            source: Some(Bound {
                key,
                has_audio: true,
                seal: Some(seal),
                check_at: Instant::now(),
            }),
            fields,
            ..Default::default()
        };
        assert!(req.belongs_to(&ui));
        let ext_req = Request {
            mode: MeasureMode::Extended,
            ..req.clone()
        };
        assert!(!ext_req.belongs_to(&ui));
        ui.begin_mode(MeasureMode::Extended);
        assert!(ext_req.belongs_to(&ui));
        assert!(!req.belongs_to(&ui));
        ui.begin_mode(MeasureMode::Basic);
        assert!(req.belongs_to(&ui));
        ui.fields.end = 3;
        assert!(!req.belongs_to(&ui));
        ui.fields = fields;
        ui.source.as_mut().unwrap().key.revision += 1;
        assert!(!req.belongs_to(&ui));
        ui.source.as_mut().unwrap().key.revision -= 1;
        ui.source.as_mut().unwrap().key.baked = "/another/draft.mp4".into();
        assert!(!req.belongs_to(&ui));
        ui.close();
        assert!(!req.belongs_to(&ui));
    }

    #[test]
    fn extended_labels_keep_short_below_gate_and_silence_distinct() {
        assert_eq!(
            integrated_text(IntegratedLoudness::InsufficientDuration),
            "н/д · участок короче 400 мс"
        );
        assert_eq!(
            integrated_text(IntegratedLoudness::BelowGate),
            "н/д · сигнал не прошёл порог громкости"
        );
        assert_eq!(integrated_text(IntegratedLoudness::Lufs(-23.04)), "-23.0");
        assert_eq!(true_peak_text(0.0), "−∞");
        assert_eq!(true_peak_text(1.05), "+0.4");
    }
}
