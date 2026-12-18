//! Session-local source proxies. Only Draft may substitute verified inputs.
//! The project and original media are never edited by this interface.
use super::*;
use kadrs::proxy_cache::{ProxyCache, ProxyEntry, ProxySize, ProxyStatus};
use kadrs::proxy_probe::ProxyUnsupported;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicU32;
use std::time::SystemTime;

const MODAL: &str = "kadrs.local-preview-proxies.v19";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Language {
    #[default]
    Ru,
    En,
}
impl Language {
    fn t<'a>(self, ru: &'a str, en: &'a str) -> &'a str {
        match self {
            Self::Ru => ru,
            Self::En => en,
        }
    }
}

pub(super) struct ProxyUi {
    open: bool,
    lang: Language,
    chosen: Option<PathBuf>,
    size: ProxySize,
    use_ready: bool,
    cache: Option<ProxyCache>,
    job: Option<Job19>,
    unsupported: Vec<(PathBuf, ProxySize, FileMark)>,
    seen_stale: Option<(PathBuf, ProxySize)>,
    notice: Option<(String, bool)>,
}
impl Default for ProxyUi {
    fn default() -> Self {
        Self {
            open: false,
            lang: Language::Ru,
            chosen: None,
            size: ProxySize::P360,
            use_ready: false,
            cache: None,
            job: None,
            unsupported: Vec::new(),
            seen_stale: None,
            notice: None,
        }
    }
}
impl ProxyUi {
    pub(super) fn is_open(&self) -> bool {
        self.open
    }
    fn message(&mut self, text: impl Into<String>, error: bool) {
        self.notice = Some((text.into(), error));
    }
    fn cancel(&self) {
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Release);
        }
    }
}
impl Drop for ProxyUi {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileMark {
    bytes: u64,
    modified: Option<SystemTime>,
}
fn file_mark(path: &Path) -> Option<FileMark> {
    let meta = std::fs::metadata(path).ok()?;
    meta.is_file().then(|| FileMark {
        bytes: meta.len(),
        modified: meta.modified().ok(),
    })
}
struct Job19 {
    source: PathBuf,
    size: ProxySize,
    source_mark: Option<FileMark>,
    cancel: Arc<AtomicBool>,
    progress: Arc<AtomicU32>,
    result: mpsc::Receiver<Result<ProxyEntry>>,
}
#[derive(Clone, Copy)]
enum Action {
    Close,
    Generate,
    Cancel,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Availability {
    Missing,
    Ready,
    Stale,
    Unsupported,
}

fn use_proxies(quality: PreviewQuality, enabled: bool) -> bool {
    quality == PreviewQuality::Draft && enabled
}
fn proxy_profile(size: ProxySize) -> &'static str {
    match size {
        ProxySize::P360 => "360p",
        ProxySize::P540 => "540p",
    }
}
fn media_video(asset: &Asset) -> Option<&Media> {
    match asset {
        Asset::Video(media) => Some(media),
        Asset::Audio(..) => None,
    }
}
fn normalized_progress(value: f32) -> Option<f32> {
    value.is_finite().then(|| value.clamp(0.0, 1.0))
}

impl Studio {
    pub(super) fn proxy_open(&mut self, ctx: &egui::Context) {
        if self.proxy19.open {
            return;
        }
        let selected = self
            .bin_selection
            .and_then(|i| self.assets.get(i))
            .and_then(media_video)
            .map(|media| media.path.clone());
        let prior = self.proxy19.chosen.take().filter(|old| {
            self.assets
                .iter()
                .filter_map(media_video)
                .any(|media| media.path == *old)
        });
        self.proxy19.chosen = selected.or(prior).or_else(|| {
            self.assets
                .iter()
                .find_map(media_video)
                .map(|media| media.path.clone())
        });
        self.proxy19.open = true;
        ctx.request_repaint();
    }

    pub(super) fn proxy_reset_view(&mut self) {
        // Keep session cache, profile and opt-in; discard only presentation
        // tied to the last project's media selection.
        self.proxy19.open = false;
        self.proxy19.chosen = None;
        self.proxy19.seen_stale = None;
        self.proxy19.notice = None;
    }

    pub(super) fn proxy_busy(&self) -> bool {
        self.proxy19.job.is_some()
    }
    pub(super) fn proxy_cancel(&mut self) {
        self.proxy19.cancel();
    }

    fn proxy_source_in_cut(&self, source: &Path) -> bool {
        self.cut
            .base
            .clips
            .iter()
            .any(|clip| clip.media.path.as_path() == source)
            || self
                .cut
                .overlays
                .iter()
                .any(|clip| clip.media.path.as_path() == source)
    }

    pub(super) fn proxy_entries(&self) -> BTreeMap<PathBuf, ProxyEntry> {
        if !use_proxies(self.preview_quality, self.proxy19.use_ready) {
            return BTreeMap::new();
        }
        let Some(cache) = &self.proxy19.cache else {
            return BTreeMap::new();
        };
        // Only placed media can be requested. Compose still checks eligible
        // effects and timing and always takes audio from the original.
        let sources: BTreeSet<_> = self
            .cut
            .base
            .clips
            .iter()
            .map(|clip| &clip.media.path)
            .chain(self.cut.overlays.iter().map(|clip| &clip.media.path))
            .collect();
        sources
            .into_iter()
            .filter_map(|path| {
                cache
                    .lookup(path, self.proxy19.size)
                    .map(|entry| (path.clone(), entry))
            })
            .collect()
    }

    fn proxy_forget_rejection(&mut self, source: &Path, size: ProxySize) {
        self.proxy19
            .unsupported
            .retain(|(path, profile, _)| path.as_path() != source || *profile != size);
    }

    pub(super) fn proxy_poll(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.proxy19.job else { return };
        let result = match job.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("proxy worker stopped without a response"))
            }
        };
        let job = self.proxy19.job.take().expect("polled proxy worker");
        let lang = self.proxy19.lang;
        let cancelled = job.cancel.load(Ordering::Acquire);
        match result {
            Ok(_) => {
                self.proxy_forget_rejection(&job.source, job.size);
                self.proxy19.seen_stale = None;
                let caption = if cancelled {
                    lang.t(
                        "Прокси завершился до отмены",
                        "The proxy finished before cancellation",
                    )
                } else {
                    lang.t("Локальный прокси готов", "Local proxy is ready")
                };
                let message = format!(
                    "{caption}: {} / {}",
                    source_label(&job.source),
                    proxy_profile(job.size)
                );
                self.proxy19.message(message.clone(), false);
                if !self.closing && !self.exiting {
                    self.note(message);
                    if use_proxies(self.preview_quality, self.proxy19.use_ready)
                        && self.proxy19.size == job.size
                        && self.proxy_source_in_cut(&job.source)
                    {
                        self.invalidate();
                    }
                }
            }
            Err(_) if cancelled => {
                let message = lang.t(
                    "Генерация остановлена. Исходник не изменён.",
                    "Generation canceled. The source is unchanged.",
                );
                self.proxy19.message(message, false);
                if !self.closing && !self.exiting {
                    self.note(message);
                }
            }
            Err(error) => {
                if error.downcast_ref::<ProxyUnsupported>().is_some() {
                    if let Some(mark) = job.source_mark {
                        self.proxy_forget_rejection(&job.source, job.size);
                        if self.proxy19.unsupported.len() >= 128 {
                            self.proxy19.unsupported.remove(0);
                        }
                        self.proxy19
                            .unsupported
                            .push((job.source.clone(), job.size, mark));
                    }
                }
                let message = format!(
                    "{}: {error:#}",
                    lang.t("Прокси не создан", "Proxy not created")
                );
                self.proxy19.message(message.clone(), true);
                if !self.closing && !self.exiting {
                    self.err(message);
                }
            }
        }
        ctx.request_repaint();
    }

    fn proxy_availability(&self, source: &Path) -> Availability {
        let size = self.proxy19.size;
        let status = self
            .proxy19
            .cache
            .as_ref()
            .map_or(ProxyStatus::Missing, |cache| cache.status(source, size));
        if matches!(status, ProxyStatus::Ready) {
            return Availability::Ready;
        }
        if self
            .proxy19
            .unsupported
            .iter()
            .any(|(path, profile, mark)| {
                path.as_path() == source
                    && *profile == size
                    && file_mark(source).as_ref() == Some(mark)
            })
        {
            Availability::Unsupported
        } else if matches!(status, ProxyStatus::Stale) {
            Availability::Stale
        } else {
            Availability::Missing
        }
    }

    fn proxy_generate(&mut self, ctx: &egui::Context) {
        if self.proxy_busy() {
            return;
        }
        let Some(source) = self.proxy19.chosen.clone().filter(|source| {
            self.assets
                .iter()
                .filter_map(media_video)
                .any(|media| media.path == *source)
        }) else {
            return;
        };
        let lang = self.proxy19.lang;
        let request = (|| -> Result<(MediaTools, ProxyCache)> {
            let tools = self.tools()?;
            if self.proxy19.cache.is_none() {
                self.proxy19.cache = Some(ProxyCache::new()?);
            }
            Ok((tools, self.proxy19.cache.as_ref().unwrap().clone()))
        })();
        let (tools, cache) = match request {
            Ok(request) => request,
            Err(error) => {
                self.proxy19.message(
                    format!(
                        "{}: {error:#}",
                        lang.t("Локальный кэш недоступен", "Local cache is unavailable")
                    ),
                    true,
                );
                return;
            }
        };
        let size = self.proxy19.size;
        let source_mark = file_mark(&source);
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicU32::new(0.0_f32.to_bits()));
        let (send, result) = mpsc::channel();
        let worker_source = source.clone();
        let worker_cancel = cancel.clone();
        let worker_progress = progress.clone();
        let repaint = ctx.clone();
        self.proxy19.notice = None;
        self.proxy_forget_rejection(&source, size);
        let started = thread::Builder::new()
            .name("kadrs-local-proxy".into())
            .spawn(move || {
                let mut last = -0.02_f32;
                let outcome =
                    cache.generate(&tools, &worker_source, size, &worker_cancel, |value| {
                        let Some(value) = normalized_progress(value) else {
                            return;
                        };
                        worker_progress.store(value.to_bits(), Ordering::Release);
                        if value - last >= 0.012 || value >= 1.0 {
                            last = value;
                            repaint.request_repaint();
                        }
                    });
                let _ = send.send(outcome);
                repaint.request_repaint();
            });
        match started {
            Ok(_) => {
                self.proxy19.job = Some(Job19 {
                    source,
                    size,
                    source_mark,
                    cancel,
                    progress,
                    result,
                })
            }
            Err(error) => self.proxy19.message(
                format!(
                    "{}: {error}",
                    lang.t(
                        "Не удалось запустить генерацию",
                        "Could not start generation"
                    )
                ),
                true,
            ),
        }
    }

    pub(super) fn proxy_window(&mut self, ctx: &egui::Context) {
        if !self.proxy19.open {
            return;
        }
        let assets: Vec<_> = self.assets.iter().filter_map(media_video).collect();
        let current = self.proxy19.chosen.as_deref().and_then(|source| {
            assets
                .iter()
                .copied()
                .find(|media| media.path.as_path() == source)
        });
        let availability = current.map_or(Availability::Missing, |media| {
            self.proxy_availability(&media.path)
        });
        let old_size = self.proxy19.size;
        let old_use = self.proxy19.use_ready;
        let observed_stale = current
            .filter(|_| availability == Availability::Stale)
            .map(|media| (media.path.clone(), old_size));
        let refresh_stale = self.proxy19.seen_stale != observed_stale
            && use_proxies(self.preview_quality, old_use)
            && observed_stale
                .as_ref()
                .is_some_and(|(path, _)| self.proxy_source_in_cut(path));
        self.proxy19.seen_stale = observed_stale;
        // A selected source can change on disk with no UI events.
        if current.is_some() {
            ctx.request_repaint_after(Duration::from_millis(450));
        }

        let width = (ctx.screen_rect().width() - 48.0).clamp(340.0, 664.0);
        let body = (ctx.screen_rect().height() - 187.0).clamp(194.0, 512.0);
        let frame = egui::Frame::popup(&ctx.style())
            .fill(design::PANEL)
            .stroke(Stroke::new(1.0_f32, design::LINE))
            .corner_radius(6_u8)
            .inner_margin(16);
        let response = egui::Modal::new(egui::Id::new(MODAL))
            .backdrop_color(C::from_black_alpha(157))
            .frame(frame)
            .show(ctx, |ui| {
                ui.set_width(width);
                show_proxy(
                    ui,
                    &mut self.proxy19,
                    &assets,
                    current,
                    availability,
                    self.preview_quality,
                    body,
                )
            });
        if refresh_stale
            || (self.preview_quality == PreviewQuality::Draft
                && (self.proxy19.use_ready != old_use
                    || (self.proxy19.use_ready && self.proxy19.size != old_size)))
        {
            self.invalidate();
            ctx.request_repaint();
        }
        if self.proxy_busy() {
            ctx.request_repaint_after(Duration::from_millis(90));
        }
        let close = response.should_close();
        match response.inner.or_else(|| close.then_some(Action::Close)) {
            Some(Action::Close) => self.proxy19.open = false,
            Some(Action::Generate) => {
                self.proxy_generate(ctx);
                ctx.request_repaint();
            }
            Some(Action::Cancel) => {
                self.proxy_cancel();
                ctx.request_repaint();
            }
            None => {}
        }
    }
}

fn source_label(path: &Path) -> String {
    let name = path
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy();
    if name.chars().count() > 57 {
        let mut shorter = name.chars().take(54).collect::<String>();
        shorter.push_str("...");
        shorter
    } else {
        name.into_owned()
    }
}

fn availability_badge(state: Availability, lang: Language) -> (&'static str, C, &'static str) {
    match state {
        Availability::Missing => (
            lang.t("Не создан", "Missing"),
            design::MUTED,
            lang.t(
                "Для этого профиля нет проверенной копии.",
                "There is no verified copy for this profile.",
            ),
        ),
        Availability::Ready => (
            lang.t("Готов", "Ready"),
            design::MINT,
            lang.t(
                "Проверенная локальная копия может использоваться в Draft.",
                "The verified local copy can be used in Draft.",
            ),
        ),
        Availability::Stale => (
            lang.t("Устарел", "Stale"),
            design::TITLE,
            lang.t(
                "Прежняя копия не подходит. При пересчёте используется оригинал.",
                "The old copy is invalid. The next render uses the original.",
            ),
        ),
        Availability::Unsupported => (
            lang.t("Не поддерживается", "Unsupported"),
            design::TITLE,
            lang.t(
                "Формат отклонён проверкой. Используется оригинал.",
                "The format check rejected this proxy. The original is used.",
            ),
        ),
    }
}

fn show_proxy(
    ui: &mut egui::Ui,
    state: &mut ProxyUi,
    assets: &[&Media],
    current: Option<&Media>,
    availability: Availability,
    quality: PreviewQuality,
    body: f32,
) -> Option<Action> {
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        ui.label(
            Rich::new(state.lang.t("Прокси медиа", "Media proxies"))
                .size(23.0)
                .strong()
                .color(design::TEXT),
        );
        ui.label(
            Rich::new("LOCAL / DRAFT")
                .small()
                .strong()
                .color(design::MINT),
        );
        ui.separator();
        ui.selectable_value(&mut state.lang, Language::Ru, "RU");
        ui.selectable_value(&mut state.lang, Language::En, "EN");
    });
    let lang = state.lang;
    ui.label(Rich::new(lang.t(
        "Локальные копии видео для чернового просмотра. Полный просмотр и экспорт всегда используют оригиналы.",
        "Local video copies for Draft preview. Full preview and export always use originals.",
    )).color(design::MUTED));
    ui.add_space(6.0);
    ui.separator();
    let mut choice_changed = false;
    egui::ScrollArea::vertical().id_salt("proxy19.body").max_height(body).auto_shrink([false, true]).show(ui, |ui| {
        ui.label(Rich::new(lang.t("Импортированное видео", "Imported video")).strong());
        let title = current.map_or_else(|| lang.t("Выберите видео", "Choose a video").to_owned(), |media| source_label(&media.path));
        let old_source = state.chosen.clone();
        let old_size = state.size;
        egui::ComboBox::from_id_salt("proxy19.source").selected_text(title).width(ui.available_width().min(560.0))
            .show_ui(ui, |ui| {
                for media in assets {
                    ui.selectable_value(&mut state.chosen, Some(media.path.clone()), source_label(&media.path))
                        .on_hover_text(media.path.display().to_string());
                }
            });
        if assets.is_empty() {
            ui.label(Rich::new(lang.t("Сначала импортируйте локальный видеофайл.", "Import a local video first.")).small().color(design::MUTED));
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(lang.t("Профиль", "Profile"));
            ui.selectable_value(&mut state.size, ProxySize::P360, "360p");
            ui.selectable_value(&mut state.size, ProxySize::P540, "540p");
        });
        choice_changed = old_source != state.chosen || old_size != state.size;
        if choice_changed {
            state.notice = None;
            ui.ctx().request_repaint();
        }
        if current.is_some() && !choice_changed {
            let (label, color, detail) = availability_badge(availability, lang);
            ui.horizontal_wrapped(|ui| {
                ui.label(Rich::new(label).strong().color(color));
                ui.label(Rich::new(detail).small().color(design::MUTED));
            });
        }
        ui.separator();
        ui.checkbox(&mut state.use_ready, lang.t("Использовать готовые прокси в Draft", "Use ready proxies in Draft"));
        if quality == PreviewQuality::Full {
            ui.label(Rich::new(lang.t("Сейчас включён полный просмотр: используются оригиналы.", "Full preview is active: originals are used.")).small().color(design::TITLE));
        }
        ui.label(Rich::new(lang.t(
            "Копии доступны только для совместимых клипов V1. V2+, звук и клипы без подходящего прокси используют оригиналы.",
            "Only eligible V1 clips can use proxies. V2+, audio, and clips without a valid proxy use originals.",
        )).small().color(design::MUTED));

        if let Some(job) = &state.job {
            ui.add_space(5.0);
            let ending = job.cancel.load(Ordering::Acquire);
            ui.horizontal_wrapped(|ui| {
                ui.spinner();
                ui.label(Rich::new(if ending { lang.t("Останавливаем…", "Stopping…") }
                    else { lang.t("Создаём прокси…", "Generating proxy…") }).strong());
                ui.label(Rich::new(format!("{} / {}", source_label(&job.source), proxy_profile(job.size))).small().color(design::MUTED));
            });
            let progress = f32::from_bits(job.progress.load(Ordering::Acquire));
            ui.add(egui::ProgressBar::new(progress).show_percentage().desired_width(ui.available_width()));
            ui.label(Rich::new(lang.t("Можно закрыть окно, генерация продолжится в фоне.", "You can close this window; generation continues in the background.")).small().color(design::MUTED));
        }
    });
    if let Some((notice, error)) = &state.notice {
        ui.add(
            egui::Label::new(Rich::new(notice).small().color(if *error {
                C::LIGHT_RED
            } else {
                design::MINT
            }))
            .truncate(),
        )
        .on_hover_text(notice);
    }
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if ui.button(lang.t("Закрыть", "Close")).clicked() {
            action = Some(Action::Close);
        }
        if let Some(job) = &state.job {
            if ui
                .add_enabled(
                    !job.cancel.load(Ordering::Acquire),
                    egui::Button::new(lang.t("Отменить генерацию", "Cancel generation")),
                )
                .clicked()
            {
                action = Some(Action::Cancel);
            }
        } else {
            let ready_to_start =
                !choice_changed && current.is_some() && availability != Availability::Ready;
            let name = if availability == Availability::Stale {
                lang.t("Пересоздать прокси", "Regenerate proxy")
            } else {
                lang.t("Создать прокси", "Generate proxy")
            };
            let generate = egui::Button::new(Rich::new(name).strong().color(design::MINT))
                .fill(design::MINT_DARK)
                .stroke(Stroke::new(1.0_f32, design::MINT.gamma_multiply(0.65)));
            if ui.add_enabled(ready_to_start, generate).clicked() {
                action = Some(Action::Generate);
            }
        }
    });
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_draft_with_opt_in_may_substitute_inputs() {
        let new = ProxyUi::default();
        assert!(!new.use_ready);
        assert!(new.cache.is_none());
        assert!(!use_proxies(PreviewQuality::Draft, false));
        assert!(use_proxies(PreviewQuality::Draft, true));
        assert!(!use_proxies(PreviewQuality::Full, false));
        assert!(!use_proxies(PreviewQuality::Full, true));
    }
    #[test]
    fn progress_ignores_nonfinite_and_limits_bounds() {
        assert_eq!(normalized_progress(f32::NAN), None);
        assert_eq!(normalized_progress(f32::INFINITY), None);
        assert_eq!(normalized_progress(-0.2), Some(0.0));
        assert_eq!(normalized_progress(1.2), Some(1.0));
    }
}
