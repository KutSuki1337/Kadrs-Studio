//! Original offline sounds and editable recipes. The short audition uses the
//! ordinary compositor/player in a private directory; only Apply makes project media.
use super::*;
use anyhow::ensure;
use kadrs::{
    catalog_assets::ensure_sound,
    catalog_portable::{write_portable_copy, PortableReceipt},
    catalog_synth::{sound_info, wav_bytes, SoundId, SOUNDS},
    catalog_templates::{
        sound_candidate, template_candidate, template_duration_ms, template_info, TemplateId,
        TEMPLATES,
    },
};
use std::fs;
use std::sync::atomic::AtomicU32;
use std::time::SystemTime;

const MODAL: &str = "kadrs.local-catalog.v24";
const SAMPLE_FPS: u32 = 24;
const SAMPLE_MAX_MS: u64 = 8_000;
const PORTABLE_BASE: &str = "Kadrs Portable";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Sounds,
    Templates,
    Portable,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Entry {
    Sound(SoundId),
    Template(TemplateId),
}
impl Entry {
    fn sound(self) -> SoundId {
        match self {
            Self::Sound(id) => id,
            Self::Template(id) => template_info(id).sound,
        }
    }

    fn duration(self) -> u64 {
        match self {
            Self::Sound(id) => sound_info(id).duration_ms,
            Self::Template(id) => template_duration_ms(id),
        }
    }

    fn candidate(self, base: &Timeline, at: u64, wav: &Path) -> Result<Timeline> {
        match self {
            Self::Sound(id) => sound_candidate(base, id, at, wav),
            Self::Template(id) => template_candidate(base, id, at, wav),
        }
    }
}

struct ProjectStamp {
    rev: u64,
    cut: Arc<Timeline>,
    path: Option<PathBuf>,
    named_file: Option<NamedFileStamp>,
}
struct NamedFileStamp {
    identity: same_file::Handle,
    bytes: u64,
    modified: SystemTime,
}
impl NamedFileStamp {
    fn capture(path: &Path) -> Option<Self> {
        let metadata = fs::metadata(path).ok()?;
        if !metadata.is_file() {
            return None;
        }
        Some(Self {
            identity: same_file::Handle::from_path(path).ok()?,
            bytes: metadata.len(),
            modified: metadata.modified().ok()?,
        })
    }

    fn still_same(&self, path: &Path) -> bool {
        Self::capture(path).is_some_and(|next| {
            self.identity == next.identity
                && self.bytes == next.bytes
                && self.modified == next.modified
        })
    }
}
impl ProjectStamp {
    fn new(app: &Studio) -> Self {
        Self {
            rev: app.rev,
            cut: Arc::new(app.cut.clone()),
            path: app.file.clone(),
            named_file: app.file.as_deref().and_then(NamedFileStamp::capture),
        }
    }

    fn current(&self, app: &Studio) -> bool {
        // The revision is invalidated on every live edit, including Undo. Also
        // compare the entire source at action completion before a write/adoption.
        self.rev == app.rev && self.path == app.file && self.cut.as_ref() == &app.cut
    }

    fn saved_file(&self) -> Result<&Path> {
        let path = self
            .path
            .as_deref()
            .context("Сначала сохраните именованный проект.")?;
        ensure!(
            self.named_file.as_ref().is_some_and(|f| f.still_same(path)),
            "Файл проекта изменился или исчез. Откройте библиотеку заново после проверки файла."
        );
        Ok(path)
    }
}

#[derive(Default)]
pub(super) struct CatalogUi {
    edit: Option<Session>,
    work: Option<Work>,
    player: Option<Playing>,
}
impl CatalogUi {
    pub(super) fn is_open(&self) -> bool {
        self.edit.is_some()
    }

    fn cancel(&self) {
        if let Some(work) = &self.work {
            work.cancel.store(true, Ordering::Release);
        }
        if let Some(player) = &self.player {
            player.cancel.store(true, Ordering::Release);
        }
    }

    fn close(&mut self) {
        self.cancel();
        self.edit = None;
    }
}
impl Drop for CatalogUi {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct Session {
    stamp: ProjectStamp,
    page: Page,
    sound: SoundId,
    template: TemplateId,
    at: u64,
    sample: Option<Rendered>,
    last_frame: u64,
    receipt: Option<PortableReceipt>,
    notice: Option<(String, bool)>,
}
impl Session {
    fn new(app: &Studio, page: Page) -> Self {
        Self {
            stamp: ProjectStamp::new(app),
            page,
            sound: SoundId::Signal,
            template: TemplateId::SignalLowerThird,
            at: app.at,
            sample: None,
            last_frame: 0,
            receipt: None,
            notice: None,
        }
    }

    fn entry(&self) -> Option<Entry> {
        match self.page {
            Page::Sounds => Some(Entry::Sound(self.sound)),
            Page::Templates => Some(Entry::Template(self.template)),
            Page::Portable => None,
        }
    }

    fn reset_example(&mut self) {
        self.sample = None;
        self.last_frame = 0;
        self.notice = None;
    }
}

struct Sample {
    entry: Entry,
    media: Media,
    width: u32,
    height: u32,
    poster_at_ms: u64,
    _private: tempfile::TempDir,
}
struct Rendered {
    sample: Arc<Sample>,
    texture: egui::TextureHandle,
}
struct Work {
    cancel: Arc<AtomicBool>,
    progress: Arc<AtomicU32>,
    result: mpsc::Receiver<Reply>,
}
enum Reply {
    Preview(Result<(Sample, Vec<u8>)>),
    Portable(Result<PortableReceipt>),
}
struct Playing {
    sample: Arc<Sample>,
    cancel: Arc<AtomicBool>,
    frames: mpsc::Receiver<(u64, Vec<u8>)>,
    done: mpsc::Receiver<Result<PlaybackReport>>,
}
#[derive(Clone, Copy)]
enum Action {
    Close,
    Cancel,
    Prepare,
    Play,
    Stop,
    Apply,
    SaveProject,
    Portable,
}

impl Studio {
    pub(super) fn catalog_open(&mut self, ctx: &egui::Context, portable: bool) {
        if self.catalog24.is_open() {
            return;
        }
        if self.catalog_busy()
            || self.progress.is_some()
            || self.importing
            || self.branch_busy()
            || self.proxy_busy()
            || self.motion_dna_busy()
            || self.autocut_busy()
            || self.scene_busy()
        {
            self.err("Сначала завершите текущую работу с медиа.");
            return;
        }
        self.stop();
        if let Some(cancel) = &self.draft_cancel {
            cancel.store(true, Ordering::Release);
        }
        let page = if portable {
            Page::Portable
        } else {
            Page::Sounds
        };
        self.catalog24.edit = Some(Session::new(self, page));
        ctx.request_repaint();
    }

    pub(super) fn catalog_close(&mut self) {
        self.catalog24.close();
    }

    pub(super) fn catalog_busy(&self) -> bool {
        self.catalog24.work.is_some() || self.catalog24.player.is_some()
    }

    pub(super) fn catalog_window(&mut self, ctx: &egui::Context) {
        let Some(session) = self.catalog24.edit.as_ref() else {
            return;
        };
        // Full equality is checked on actions/results, not repeated on every repaint.
        if session.stamp.rev != self.rev || session.stamp.path != self.file {
            self.catalog_close();
            self.err("Монтаж или проект изменились. Откройте библиотеку заново.");
            return;
        }
        let width = (ctx.screen_rect().width() - 52.0).clamp(290.0, 908.0);
        let height = (ctx.screen_rect().height() - 128.0).clamp(250.0, 620.0);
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
                catalog_form(ui, &mut self.catalog24, width, height)
            });
        let close = response.should_close();
        if let Some(action) = response.inner.or_else(|| close.then_some(Action::Close)) {
            self.catalog_action(ctx, action);
            ctx.request_repaint();
        }
    }

    fn catalog_action(&mut self, ctx: &egui::Context, action: Action) {
        match action {
            Action::Close => {
                self.catalog_close();
                return;
            }
            Action::Cancel => {
                self.catalog24.cancel();
                return;
            }
            Action::Stop => {
                if let Some(play) = &self.catalog24.player {
                    play.cancel.store(true, Ordering::Release);
                }
                return;
            }
            _ => {}
        }
        if self.catalog_busy() {
            return;
        }
        let Some(session) = self.catalog24.edit.as_ref() else {
            return;
        };
        if !session.stamp.current(self) {
            self.catalog_close();
            self.err("Монтаж изменился. Ничего не добавлено; откройте библиотеку заново.");
            return;
        }
        match action {
            Action::Prepare => {
                let Some(entry) = session.entry() else { return };
                let (w, h) = sample_size(self.cut.base.width, self.cut.base.height);
                let tools = match self.tools() {
                    Ok(tools) => tools,
                    Err(error) => {
                        self.catalog_notice(format!("{error:#}"), true);
                        return;
                    }
                };
                if let Some(session) = self.catalog24.edit.as_mut() {
                    session.reset_example();
                }
                let gate = self.render_gate.clone();
                self.catalog_launch(ctx, move |cancel, progress| {
                    Reply::Preview(render_sample(
                        entry, w, h, &tools, &gate, &cancel, &progress,
                    ))
                });
            }
            Action::Play => self.catalog_play(ctx),
            Action::Apply => self.catalog_apply(),
            Action::SaveProject => {
                // A failed/cancelled native picker keeps the audition. A successful
                // Save adopts the newly named source stamp without a timeline edit.
                if self.save_picker(false) {
                    let stamp = ProjectStamp::new(self);
                    if let Some(session) = self.catalog24.edit.as_mut() {
                        session.stamp = stamp;
                        session.notice = Some((
                            "Проект сохранён. Теперь можно добавить оригинал.".into(),
                            false,
                        ));
                    }
                }
            }
            Action::Portable => {
                let timeline = session.stamp.cut.clone();
                let Some(parent) = self.catalog_choose_portable_parent() else {
                    return;
                };
                let dest = match fresh_portable_destination(&parent) {
                    Ok(path) => path,
                    Err(error) => {
                        self.catalog_notice(format!("{error:#}"), true);
                        return;
                    }
                };
                if let Some(session) = self.catalog24.edit.as_mut() {
                    session.notice = None;
                }
                self.catalog_launch(ctx, move |cancel, _| {
                    Reply::Portable(write_portable_copy(&timeline, &dest, &cancel))
                });
            }
            _ => {}
        }
    }

    fn catalog_choose_portable_parent(&self) -> Option<PathBuf> {
        #[cfg(debug_assertions)]
        if self.qa.is_some() {
            if let Some(parent) = env::var_os("KADRS_QA_CATALOG_PORTABLE_PARENT") {
                return Some(PathBuf::from(parent));
            }
        }
        rfd::FileDialog::new()
            .set_title("Родительская папка для новой переносимой копии")
            .pick_folder()
    }

    fn catalog_apply(&mut self) {
        let Some(session) = self.catalog24.edit.as_ref() else {
            return;
        };
        let Some(entry) = session.entry() else { return };
        let at = session.at;
        let result = (|| {
            ensure!(session.stamp.current(self), "Монтаж уже изменился");
            let path = session.stamp.saved_file()?;
            // Validate the full candidate against current layers before any
            // materialization in the project directory.
            let temp = tempfile::tempdir().context("Временная папка каталога")?;
            let scratch = write_sample_wav(temp.path(), entry.sound())?;
            entry.candidate(&self.cut, at, &scratch)?.validate()?;
            // Check the disk stamp again after constructing the detached candidate.
            let _ = session.stamp.saved_file()?;
            let wav = ensure_sound(path, entry.sound())?;
            let next = entry.candidate(&self.cut, at, &wav)?;
            next.validate()?;
            // The recipe appends its ordinary audio/titles without reordering
            // existing layers. The first new item follows the exact old prefix.
            let last_audio = next.audio.get(self.cut.audio.len()).cloned();
            let first_title = next.titles.get(self.cut.titles.len()).map(|item| item.id);
            Ok::<_, anyhow::Error>((next, last_audio, first_title))
        })();
        let (next, added_audio, first_title) = match result {
            Ok(value) => value,
            Err(error) => {
                self.catalog_notice(format!("Не добавлено: {error:#}"), true);
                return;
            }
        };
        if self
            .mutate(|current| {
                *current = next;
                Ok(())
            })
            .is_none()
        {
            self.catalog_notice(
                "Монтаж не изменён. Подробность в строке состояния.".to_owned(),
                true,
            );
            return;
        }
        if let Some(audio) = added_audio {
            self.remember(Asset::Audio(audio.path, audio.source_duration_ms));
            self.choice = Some(Selection::Audio(audio.id));
        }
        if let Some(id) = first_title {
            self.choice = Some(Selection::Title(id));
        }
        self.sync_edit();
        self.catalog_close();
        self.note(match entry {
            Entry::Sound(_) => "Звук добавлен на аудиодорожку. Правку можно отменить.",
            Entry::Template(_) => {
                "Шаблон добавлен как раздельные редактируемые элементы. Правку можно отменить."
            }
        });
    }

    fn catalog_notice(&mut self, text: impl Into<String>, warning: bool) {
        if let Some(session) = self.catalog24.edit.as_mut() {
            session.notice = Some((text.into(), warning));
        }
    }

    fn catalog_launch<F>(&mut self, ctx: &egui::Context, job: F)
    where
        F: FnOnce(Arc<AtomicBool>, Arc<AtomicU32>) -> Reply + Send + 'static,
    {
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicU32::new(0.0_f32.to_bits()));
        let (worker_cancel, worker_progress) = (cancel.clone(), progress.clone());
        let (send, result) = mpsc::channel();
        let wake = ctx.clone();
        match thread::Builder::new()
            .name("kadrs-catalog-work".into())
            .spawn(move || {
                let _ = send.send(job(worker_cancel, worker_progress));
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.catalog24.work = Some(Work {
                    cancel,
                    progress,
                    result,
                })
            }
            Err(error) => self.catalog_notice(format!("Не удалось начать: {error}"), true),
        }
    }

    fn catalog_play(&mut self, ctx: &egui::Context) {
        let Some(sample) = self
            .catalog24
            .edit
            .as_ref()
            .and_then(|s| s.sample.as_ref())
            .map(|r| r.sample.clone())
        else {
            return;
        };
        let tools = match self.tools() {
            Ok(tools) => tools,
            Err(error) => {
                self.catalog_notice(format!("{error:#}"), true);
                return;
            }
        };
        if tools.ffplay().is_none() && matches!(sample.entry, Entry::Sound(_)) {
            self.catalog_notice(
                "Для прослушивания нужен FFplay рядом с Kadrs или в PATH.",
                true,
            );
            return;
        }
        let warn_silent = tools.ffplay().is_none();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let worker_sample = sample.clone();
        let (send_frame, frames) = mpsc::sync_channel(2);
        let (send_done, done) = mpsc::channel();
        let wake = ctx.clone();
        match thread::Builder::new()
            .name("kadrs-catalog-playback".into())
            .spawn(move || {
                let result = player::play_draft(
                    &tools,
                    &worker_sample.media,
                    0,
                    worker_sample.width,
                    worker_sample.height,
                    SAMPLE_FPS,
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
                self.catalog24.player = Some(Playing {
                    sample,
                    cancel,
                    frames,
                    done,
                });
                if let Some(session) = self.catalog24.edit.as_mut() {
                    session.last_frame = 0;
                    session.notice = None;
                }
                if warn_silent {
                    self.catalog_notice(
                        "FFplay не найден. Пример будет без звука; звук в примере есть.",
                        true,
                    );
                }
            }
            Err(error) => self.catalog_notice(format!("Не удалось начать просмотр: {error}"), true),
        }
    }

    pub(super) fn catalog_poll(&mut self, ctx: &egui::Context) {
        self.catalog_poll_player();
        if self.catalog24.player.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        let Some(work) = &self.catalog24.work else {
            return;
        };
        let reply = match work.result.try_recv() {
            Ok(reply) => Some(reply),
            Err(mpsc::TryRecvError::Disconnected) => None,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(85));
                return;
            }
        };
        let work = self.catalog24.work.take().expect("completed catalog work");
        let cancelled = work.cancel.load(Ordering::Acquire);
        // A portable directory, once atomically published, remains valid even
        // when the user requested cancel just as it finished.
        if let Some(Reply::Portable(Ok(receipt))) = reply {
            self.note(format!(
                "Переносимая копия готова: {}",
                receipt.project_file.display()
            ));
            if let Some(edit) = self.catalog24.edit.as_mut() {
                edit.receipt = Some(receipt);
                edit.notice = None;
            }
            return;
        }
        if !self
            .catalog24
            .edit
            .as_ref()
            .is_some_and(|s| s.stamp.current(self))
        {
            return;
        }
        if cancelled {
            self.catalog_notice("Операция отменена. Активный проект не изменён.", false);
            return;
        }
        match reply {
            Some(Reply::Preview(Ok((sample, poster)))) => {
                let image = sample_image(sample.width, sample.height, &poster);
                if let (Some(image), Some(session)) = (image, self.catalog24.edit.as_mut()) {
                    if session.entry() == Some(sample.entry) {
                        let texture = ctx.load_texture(
                            "catalog-local-sample",
                            image,
                            egui::TextureOptions::LINEAR,
                        );
                        session.last_frame = sample.poster_at_ms;
                        session.sample = Some(Rendered {
                            sample: Arc::new(sample),
                            texture,
                        });
                        session.notice =
                            Some(("Локальный пример готов. Проект не изменён.".into(), false));
                    }
                } else {
                    self.catalog_notice("Не удалось прочитать первый кадр примера.", true);
                }
            }
            Some(Reply::Preview(Err(error))) => {
                self.catalog_notice(format!("Пример не подготовлен: {error:#}"), true)
            }
            Some(Reply::Portable(Err(error))) => {
                self.catalog_notice(format!("Копия не создана: {error:#}"), true)
            }
            Some(Reply::Portable(Ok(_))) => unreachable!(),
            None => self.catalog_notice("Рабочий поток завершился без результата.", true),
        }
    }

    fn catalog_poll_player(&mut self) {
        let Some(player) = &self.catalog24.player else {
            return;
        };
        let cancelled = player.cancel.load(Ordering::Acquire);
        let mut frame = None;
        while let Ok(next) = player.frames.try_recv() {
            frame = Some(next);
        }
        if !cancelled {
            if let (Some((at, rgba)), Some(session)) = (frame, &mut self.catalog24.edit) {
                if let Some(rendered) = &mut session.sample {
                    if Arc::ptr_eq(&rendered.sample, &player.sample) {
                        if let Some(image) =
                            sample_image(player.sample.width, player.sample.height, &rgba)
                        {
                            rendered.texture.set(image, egui::TextureOptions::LINEAR);
                            session.last_frame = at;
                        }
                    }
                }
            }
        }
        let report = match player.done.try_recv() {
            Ok(report) => Some(report),
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err(anyhow::anyhow!("Плеер завершился без ответа")))
            }
            Err(mpsc::TryRecvError::Empty) => None,
        };
        if let Some(report) = report {
            self.catalog24.player = None;
            if !cancelled {
                match report {
                    Ok(report) => {
                        if let Some(warning) = report.audio_warning {
                            self.catalog_notice(warning, true);
                        } else if let Some(session) = self.catalog24.edit.as_mut() {
                            if let Some(example) = &session.sample {
                                session.last_frame = example.sample.media.duration_ms;
                                session.notice = Some(("Пример воспроизведён.".into(), false));
                            }
                        }
                    }
                    Err(error) => self.catalog_notice(
                        format!("Не удалось воспроизвести пример: {error:#}"),
                        true,
                    ),
                }
            }
        }
    }
}

fn sample_size(width: u32, height: u32) -> (u32, u32) {
    // The short sample is not the active project. Preserve useful aspect ratios
    // while ensuring titles remain visible on very narrow or wide saved projects.
    let aspect = (f64::from(width) / f64::from(height.max(1))).clamp(0.56, 2.4);
    let even = |value: f64| (value / 2.0).round() as u32 * 2;
    (
        even((288.0 * aspect).min(480.0)),
        even((480.0 / aspect).min(288.0)),
    )
}

fn write_sample_wav(dir: &Path, id: SoundId) -> Result<PathBuf> {
    let path = dir.join(sound_info(id).file_name());
    fs::write(&path, wav_bytes(id)?).context("Не удалось записать временный звук")?;
    Ok(path)
}

fn render_sample(
    entry: Entry,
    width: u32,
    height: u32,
    tools: &MediaTools,
    gate: &Mutex<()>,
    cancel: &AtomicBool,
    progress: &AtomicU32,
) -> Result<(Sample, Vec<u8>)> {
    let private = tempfile::tempdir().context("Не удалось создать временную папку примера")?;
    let wav = write_sample_wav(private.path(), entry.sound())?;
    let mut base = Timeline::default();
    base.base.width = width;
    base.base.height = height;
    base.base.fps = SAMPLE_FPS;
    let child = entry.candidate(&base, 0, &wav)?;
    ensure!(
        (1..=SAMPLE_MAX_MS).contains(&child.duration_ms()),
        "Пример превысил ограничение по длительности"
    );
    let path = private.path().join("sample.mp4");
    let held = render_gate(gate, cancel)?;
    compose::render_cancelable(tools, &child, &path, cancel, |value| {
        if value.is_finite() {
            progress.store(value.clamp(0.0, 0.99).to_bits(), Ordering::Relaxed);
        }
    })?;
    drop(held);
    ensure!(!cancel.load(Ordering::Acquire), "Пример отменён");
    let media = tools.probe(&path)?;
    ensure!(media.has_audio, "У примера нет звуковой дорожки");
    let clip = Clip {
        id: 0,
        media: media.clone(),
        in_ms: 0,
        out_ms: media.duration_ms,
        blur_frames: 0,
        volume: 1.0,
    };
    let poster_at_ms = match entry {
        Entry::Sound(_) => 0,
        Entry::Template(_) => 960.min(media.duration_ms.saturating_sub(100)),
    };
    let poster = tools.preview(&clip, poster_at_ms, width, height, SAMPLE_FPS)?;
    ensure!(!cancel.load(Ordering::Acquire), "Пример отменён");
    Ok((
        Sample {
            entry,
            media,
            width,
            height,
            poster_at_ms,
            _private: private,
        },
        poster,
    ))
}

fn render_gate<'a>(
    gate: &'a Mutex<()>,
    cancel: &AtomicBool,
) -> Result<std::sync::MutexGuard<'a, ()>> {
    loop {
        ensure!(!cancel.load(Ordering::Acquire), "Предпросмотр отменён");
        match gate.try_lock() {
            Ok(held) => return Ok(held),
            Err(std::sync::TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(12)),
            Err(std::sync::TryLockError::Poisoned(_)) => bail!("Общий рендерер недоступен"),
        }
    }
}

fn sample_image(width: u32, height: u32, rgba: &[u8]) -> Option<egui::ColorImage> {
    let (width, height) = (width as usize, height as usize);
    let bytes = width.checked_mul(height)?.checked_mul(4)?;
    (width != 0 && height != 0 && rgba.len() == bytes)
        .then(|| egui::ColorImage::from_rgba_unmultiplied([width, height], rgba))
}

fn fresh_portable_destination(parent: &Path) -> Result<PathBuf> {
    ensure!(parent.is_dir(), "Родительская папка не найдена");
    for index in 1..=999 {
        let name = if index == 1 {
            PORTABLE_BASE.to_owned()
        } else {
            format!("{PORTABLE_BASE} {index}")
        };
        let dest = parent.join(name);
        match fs::symlink_metadata(&dest) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(dest),
            Ok(_) => {}
            Err(error) => return Err(error).context("Не удалось проверить место для копии"),
        }
    }
    bail!("В папке слишком много предыдущих копий")
}

fn catalog_form(
    ui: &mut egui::Ui,
    state: &mut CatalogUi,
    width: f32,
    height: f32,
) -> Option<Action> {
    let working = state.work.is_some();
    let playing = state.player.is_some();
    let ready = !working && !playing;
    let session = state.edit.as_mut()?;
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        ui.label(Rich::new("Библиотека Kadrs").size(21.0).strong());
        ui.label(Rich::new("ЛОКАЛЬНЫЕ ОРИГИНАЛЫ").small().color(design::MINT));
    });
    ui.add_space(5.0);
    let before = session.page;
    ui.add_enabled_ui(ready, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut session.page, Page::Sounds, "Звуки");
            ui.selectable_value(&mut session.page, Page::Templates, "Шаблоны");
            ui.selectable_value(&mut session.page, Page::Portable, "Переносимая копия");
        });
    });
    if session.page != before {
        session.reset_example();
    }
    ui.separator();
    if session.page == Page::Portable {
        portable_pane(ui, session, height, ready, &mut action);
    } else {
        let compact = width < 648.0;
        let scroll = egui::ScrollArea::vertical()
            .id_salt("kadrs24.catalog-form")
            .max_height((height - 145.0).max(170.0))
            .auto_shrink([false, true]);
        scroll.show(ui, |ui| {
            if compact {
                cards(ui, session, ready);
                ui.separator();
                example(ui, session, width, true);
            } else {
                let left = (width * 0.38).clamp(236.0, 330.0);
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.set_width(left);
                        cards(ui, session, ready);
                    });
                    ui.separator();
                    ui.vertical(|ui| {
                        ui.set_width((width - left - 24.0).max(280.0));
                        example(ui, session, width - left - 24.0, false);
                    });
                });
            }
        });
        ui.separator();
        let entry = session.entry().expect("catalog entry page");
        ui.add_enabled_ui(ready, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("Позиция вставки, мс");
                // Model validates exact project and overlap limits. Keep the whole
                // authored timeline range editable, even when insertion is impossible.
                ui.add(
                    egui::DragValue::new(&mut session.at)
                        .range(0..=u64::MAX)
                        .speed(5.0),
                );
                if let Some(end) = session.at.checked_add(entry.duration()) {
                    muted(
                        ui,
                        format!(
                            "{}–{} мс · {}",
                            session.at,
                            end,
                            duration_text(entry.duration())
                        ),
                    );
                }
            });
        });
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(ready, egui::Button::new("Подготовить пример"))
                .clicked()
            {
                action = Some(Action::Prepare);
            }
            if playing {
                if ui.button("Стоп").clicked() {
                    action = Some(Action::Stop);
                }
            } else if ui
                .add_enabled(
                    ready && session.sample.is_some(),
                    egui::Button::new("Воспроизвести"),
                )
                .clicked()
            {
                action = Some(Action::Play);
            }
            if session.stamp.named_file.is_none() {
                if ui
                    .add_enabled(ready, mint_button("Сохранить проект…"))
                    .clicked()
                {
                    action = Some(Action::SaveProject);
                }
                muted(ui, "Для вставки нужен именованный проект.");
            } else if ui
                .add_enabled(ready, mint_button("Добавить на таймлайн"))
                .clicked()
            {
                action = Some(Action::Apply);
            }
        });
    }
    if let Some((notice, error)) = &session.notice {
        ui.label(
            Rich::new(notice)
                .small()
                .color(if *error { C::LIGHT_RED } else { design::MINT }),
        );
    }
    ui.horizontal_wrapped(|ui| {
        if let Some(work) = &state.work {
            ui.spinner();
            let text = if work.cancel.load(Ordering::Acquire) {
                "Остановка…"
            } else if session.page == Page::Portable {
                "Создаётся переносимая копия…"
            } else {
                "Подготовка локального примера…"
            };
            muted(ui, text);
            if session.page != Page::Portable {
                let p = f32::from_bits(work.progress.load(Ordering::Relaxed));
                ui.add(
                    egui::ProgressBar::new(p)
                        .desired_width(91.0)
                        .show_percentage(),
                );
            }
            if ui
                .add_enabled(
                    !work.cancel.load(Ordering::Acquire),
                    egui::Button::new("Отменить"),
                )
                .clicked()
            {
                action = Some(Action::Cancel);
            }
        }
        if ui.button("Закрыть").clicked() {
            action = Some(Action::Close);
        }
    });
    action
}

fn portable_pane(
    ui: &mut egui::Ui,
    session: &Session,
    height: f32,
    ready: bool,
    action: &mut Option<Action>,
) {
    egui::ScrollArea::vertical()
        .id_salt("kadrs24.portable")
        .max_height((height - 120.0).max(150.0))
        .show(ui, |ui| {
            ui.label(Rich::new("Независимая переносимая копия").strong().size(17.0));
            muted(ui, "Копия берёт текущие правки из памяти и переносит все использованные локальные файлы. Активный проект, исходники и их пути не изменятся.");
            muted(ui, "Выберите существующую родительскую папку. Kadrs создаст отдельную подпапку; ничего в ней не будет перезаписано. Ветки, история Undo и кеши не входят в копию.");
            ui.add_space(8.0);
            if ui.add_enabled(ready, mint_button("Выбрать родительскую папку…")).clicked() {
                *action = Some(Action::Portable);
            }
            if let Some(receipt) = &session.receipt {
                ui.add_space(8.0);
                ui.label(Rich::new("Готова независимая копия").strong().color(design::MINT));
                ui.label(format!("Файлов: {} · {} байт", receipt.assets, receipt.bytes));
                ui.label(format!("Проект: {}", receipt.project_file.display()));
                ui.label(format!("Манифест: {}", receipt.manifest_file.display()));
            }
        });
}

fn cards(ui: &mut egui::Ui, session: &mut Session, ready: bool) {
    let before = session.entry();
    ui.label(
        Rich::new(match session.page {
            Page::Sounds => "Оригинальные звуки",
            Page::Templates => "Редактируемые шаблоны",
            Page::Portable => return,
        })
        .strong(),
    );
    ui.add_space(4.0);
    ui.add_enabled_ui(ready, |ui| match session.page {
        Page::Sounds => {
            for info in &SOUNDS {
                let id = info.id;
                if card(
                    ui,
                    session.sound == id,
                    info.title,
                    &duration_text(info.duration_ms),
                )
                .clicked()
                {
                    session.sound = id;
                }
            }
        }
        Page::Templates => {
            for info in &TEMPLATES {
                if card(
                    ui,
                    session.template == info.id,
                    info.title,
                    &duration_text(template_duration_ms(info.id)),
                )
                .clicked()
                {
                    session.template = info.id;
                }
            }
        }
        Page::Portable => {}
    });
    if session.entry() != before {
        session.reset_example();
    }
}

fn card(ui: &mut egui::Ui, selected: bool, label: &str, duration: &str) -> egui::Response {
    let fill = if selected {
        design::SURFACE
    } else {
        design::BACKGROUND
    };
    let line = if selected { design::MINT } else { design::LINE };
    let label = Rich::new(format!("{label}    {duration}")).color(if selected {
        design::MINT
    } else {
        design::TEXT
    });
    ui.add_sized(
        [ui.available_width(), 37.0],
        egui::Button::new(label)
            .fill(fill)
            .stroke(Stroke::new(1.0_f32, line))
            .corner_radius(4_u8),
    )
}

fn example(ui: &mut egui::Ui, session: &Session, width: f32, compact: bool) {
    let Some(entry) = session.entry() else { return };
    ui.label(
        Rich::new(match entry {
            Entry::Sound(id) => sound_info(id).title,
            Entry::Template(id) => template_info(id).title,
        })
        .strong()
        .size(15.0),
    );
    muted(
        ui,
        match entry {
            Entry::Sound(id) => sound_info(id).description,
            Entry::Template(id) => template_info(id).description,
        },
    );
    ui.add_space(4.0);
    ui.label(match entry {
        Entry::Sound(_) => "Вставка: отдельный клип в свободной включённой аудиодорожке.",
        Entry::Template(TemplateId::SignalLowerThird) => "Вставка: 2 титра; звук Signal, +180 мс.",
        Entry::Template(TemplateId::PulseHighlight) => {
            "Вставка: 3 титра; звук Pulse Loop с начала; вспышка Impact, +1000 мс."
        }
        Entry::Template(TemplateId::AirEndCard) => "Вставка: 2 титра; звук Air Rise, +650 мс.",
    });
    ui.add_space(6.0);
    let View {
        caption,
        empty,
        height,
        show_image,
    } = match entry {
        Entry::Sound(_) => View {
            caption: "Изолированный образец звука",
            empty: "Звук ещё не подготовлен",
            height: 66.0,
            show_image: false,
        },
        Entry::Template(_) => View {
            caption: "Пример шаблона",
            empty: "Кадр появится после локального рендера",
            height: if compact { 125.0 } else { 205.0 },
            show_image: true,
        },
    };
    ui.label(Rich::new(caption).strong());
    muted(ui, "Без медиа и эффектов активного проекта.");
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().min(width), height),
        Sense::hover(),
    );
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, design::MONITOR);
    if let Some(rendered) = &session.sample {
        if show_image {
            let size = rendered.texture.size_vec2();
            let scale = (rect.width() / size.x).min(rect.height() / size.y);
            painter.image(
                rendered.texture.id(),
                Rect::from_center_size(rect.center(), size * scale),
                Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                C::WHITE,
            );
        }
        let samples = format!(
            "{:.2} / {:.2} с",
            session.last_frame as f64 / 1000.0,
            rendered.sample.media.duration_ms as f64 / 1000.0,
        );
        if show_image {
            muted(ui, samples);
        } else {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                samples,
                FontId::monospace(14.0),
                design::MINT,
            );
        }
    } else {
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            empty,
            FontId::proportional(11.0),
            design::MUTED,
        );
    }
}
struct View {
    caption: &'static str,
    empty: &'static str,
    height: f32,
    show_image: bool,
}

fn duration_text(ms: u64) -> String {
    format!("{:.2} с", ms as f64 / 1000.0)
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
    fn isolated_rasters_are_even_bounded_and_keep_common_aspects() {
        for (src, expected) in [
            ((1920, 1080), (480, 270)),
            ((1080, 1080), (288, 288)),
            ((1080, 1920), (162, 288)),
        ] {
            assert_eq!(sample_size(src.0, src.1), expected);
        }
        for (w, h) in [sample_size(2, 8192), sample_size(8192, 2)] {
            assert!((160..=480).contains(&w) && (160..=288).contains(&h));
            assert_eq!(w % 2 + h % 2, 0);
        }
    }

    #[test]
    fn portable_destination_never_shadows_existing_directory_or_file() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let initial = fresh_portable_destination(parent.path())?;
        fs::create_dir(&initial)?;
        fs::write(parent.path().join("Kadrs Portable 2"), b"keep")?;
        assert_eq!(
            fresh_portable_destination(parent.path())?,
            parent.path().join("Kadrs Portable 3")
        );
        assert_eq!(fs::read(parent.path().join("Kadrs Portable 2"))?, b"keep");
        Ok(())
    }

    #[test]
    fn catalog_candidates_keep_existing_audio_and_titles_as_prefixes() -> Result<()> {
        let private = tempfile::tempdir()?;
        let signal_wav = private.path().join(sound_info(SoundId::Signal).file_name());
        let rhythm_wav = private
            .path()
            .join(sound_info(SoundId::PulseLoop).file_name());
        let original = Entry::Template(TemplateId::SignalLowerThird).candidate(
            &Timeline::default(),
            0,
            &signal_wav,
        )?;
        let sound = Entry::Sound(SoundId::PulseLoop).candidate(&original, 0, &rhythm_wav)?;
        assert_eq!(
            &sound.audio[..original.audio.len()],
            original.audio.as_slice()
        );
        assert_eq!(sound.titles, original.titles);
        assert!(sound.audio.get(original.audio.len()).is_some());
        let template =
            Entry::Template(TemplateId::PulseHighlight).candidate(&original, 4_000, &rhythm_wav)?;
        assert_eq!(
            &template.audio[..original.audio.len()],
            original.audio.as_slice()
        );
        assert_eq!(
            &template.titles[..original.titles.len()],
            original.titles.as_slice()
        );
        assert!(template.audio.get(original.audio.len()).is_some());
        assert!(template.titles.get(original.titles.len()).is_some());
        Ok(())
    }

    #[test]
    fn real_isolated_auditions_render_a_sound_and_a_visible_template() -> Result<()> {
        let Ok(tools) = MediaTools::discover() else {
            eprintln!("FFmpeg or FFprobe is unavailable; native audition not tested");
            return Ok(());
        };
        let gate = Mutex::new(());
        let cancel = AtomicBool::new(false);
        let progress = AtomicU32::new(0);
        let (sound, still) = render_sample(
            Entry::Sound(SoundId::Signal),
            320,
            180,
            &tools,
            &gate,
            &cancel,
            &progress,
        )?;
        assert!(sound.media.has_audio);
        assert!(sound.media.duration_ms.abs_diff(750) <= 42);
        assert!(sample_image(320, 180, &still).is_some());
        let (template, still) = render_sample(
            Entry::Template(TemplateId::SignalLowerThird),
            320,
            180,
            &tools,
            &gate,
            &cancel,
            &progress,
        )?;
        assert!(template.media.has_audio);
        assert!(template.media.duration_ms.abs_diff(2600) <= 42);
        assert!(still
            .chunks_exact(4)
            .any(|p| p[0] > 45 || p[1] > 45 || p[2] > 45));
        let temp_paths = [sound.media.path.clone(), template.media.path.clone()];
        drop((sound, template));
        assert!(temp_paths.iter().all(|p| !p.exists()));
        Ok(())
    }

    #[test]
    fn project_stamp_rejects_replaced_file_and_cancelled_gate_rejects_render() -> Result<()> {
        let root = tempfile::tempdir()?;
        let file = root.path().join("working.kadrs");
        fs::write(&file, b"current")?;
        let stamp = NamedFileStamp::capture(&file).expect("named file");
        assert!(stamp.still_same(&file));
        fs::rename(&file, root.path().join("previous.kadrs"))?;
        fs::write(&file, b"updated")?;
        assert!(!stamp.still_same(&file));
        let gate = Mutex::new(());
        let held = gate.lock().expect("gate");
        assert!(render_gate(&gate, &AtomicBool::new(true)).is_err());
        drop(held);
        assert!(render_gate(&gate, &AtomicBool::new(false)).is_ok());
        Ok(())
    }
}
