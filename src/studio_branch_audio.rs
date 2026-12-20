//! Read-only listening to the same Program interval in two saved siblings.
use super::*;
use kadrs::{
    audio_range::dbfs,
    branches_audio::{prepare_branch_audio, BranchAudioReview, Side},
    player::BranchAudition,
};

const WATCH: Duration = Duration::from_millis(650);
const POLL: Duration = Duration::from_millis(40);

#[derive(Default)]
pub(super) struct AudioUi {
    left: Option<RevisionId>,
    right: Option<RevisionId>,
    start: String,
    end: String,
    generation: u64,
    running: Option<(AudioStamp, AudioWork)>,
    ready: Option<Ready>,
    notice: Option<(String, bool)>,
    worker: Option<Worker>,
    // Native X may request Quit just before this child finishes. The host
    // normally refuses switches while a branch worker occupies the slot.
    quit_after_drain: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Request {
    left: RevisionId,
    right: RevisionId,
    start: u64,
    end: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AudioStamp {
    project: PathBuf,
    editor_rev: u64,
    generation: u64,
    request: Request,
}

#[derive(Clone, Copy)]
enum AudioWork {
    Prepare,
    Play(Side),
}

struct Ready {
    stamp: AudioStamp,
    checked: Arc<BranchAudioReview>,
    checked_at: Instant,
}

struct Worker {
    join: Option<thread::JoinHandle<()>>,
    cancel: Arc<AtomicBool>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Defensive for an exceptional whole-modal reset as well as an app
        // drop. Normal retirement keeps the shared Pending occupied until
        // the worker answers *after* the backend has reaped its FFplay.
        self.cancel.store(true, Ordering::Release);
        self.wait();
    }
}

impl Worker {
    fn wait(&mut self) {
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl AudioUi {
    fn request(&self, revisions: &[Revision]) -> Option<Request> {
        let (left, right) = (self.left?, self.right?);
        let (start, end) = (parse_frame(&self.start)?, parse_frame(&self.end)?);
        if left == right || start >= end {
            return None;
        }
        let parent = |id| revisions.iter().find(|row| row.id == id)?.parent;
        // The labels only help the user choose. Actual v2 ancestry and
        // exact original identity are held by the backend review receipt.
        (parent(left)? == parent(right)?).then_some(Request {
            left,
            right,
            start,
            end,
        })
    }

    pub(super) fn retire(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.stop_worker();
        self.running = None;
        self.ready = None;
        self.notice = None;
    }

    fn stop_worker(&self) {
        if let Some(worker) = &self.worker {
            worker.cancel.store(true, Ordering::Release);
        }
    }

    pub(super) fn attach_worker(&mut self, join: thread::JoinHandle<()>, cancel: Arc<AtomicBool>) {
        debug_assert!(self.worker.is_none(), "one shared branch worker slot");
        self.worker = Some(Worker {
            join: Some(join),
            cancel,
        });
    }

    pub(super) fn finish_worker(&mut self) {
        // The reply/disconnect is already observed. No editor or UI state
        // is captured by the worker, and the media child is already reaped.
        if let Some(mut worker) = self.worker.take() {
            worker.wait();
        }
    }

    fn say(&mut self, text: impl Into<String>, error: bool) {
        self.notice = Some((text.into(), error));
    }

    fn stale(&mut self, lang: Language) {
        self.retire();
        self.say(
            lang.t(
                "Снимки, диапазон, проект или оригинал изменились. Подготовьте звук заново.",
                "The snapshots, range, project, or original changed. Prepare audio again.",
            ),
            true,
        );
    }

    fn stale_error(&mut self, lang: Language, error: anyhow::Error) {
        self.stale(lang);
        if let Some((text, _)) = &mut self.notice {
            *text = format!("{text} {error:#}");
        }
    }
}

fn parse_frame(s: &str) -> Option<u64> {
    (!s.is_empty() && s.len() <= 20 && s.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| s.parse::<u64>().ok())
        .flatten()
}

impl Studio {
    pub(super) fn branch_audio_available(&self) -> bool {
        // Compare entry already pauses Program. Wait for its previous
        // player to actually exit before admitting another audio device.
        self.branch_visual_available() && self.players == 0
    }

    fn branch_audio_stamp_matches(&self, stamp: &AudioStamp) -> bool {
        let modal = &self.merge18;
        modal.open
            && modal.mode == MergeMode::Audio
            && self.branch_audio_available()
            && self.file.as_deref() == Some(stamp.project.as_path())
            && self.rev == stamp.editor_rev
            && modal.audio.generation == stamp.generation
            && modal.audio.request(&modal.revisions) == Some(stamp.request)
    }

    pub(super) fn start_branch_audio(&mut self, ctx: &egui::Context) {
        if self.branch_busy()
            || !self.merge18.open
            || self.merge18.mode != MergeMode::Audio
            || !self.branch_audio_available()
            || ctx.input(|i| i.viewport().close_requested())
        {
            return;
        }
        let Some(request) = self.merge18.audio.request(&self.merge18.revisions) else {
            return;
        };
        let Some(project) = self.file.clone() else {
            return;
        };
        let tools = match self.tools() {
            Ok(tools) => tools,
            Err(error) => {
                self.merge18.audio.retire();
                self.merge18.audio.say(format!("{error:#}"), true);
                return;
            }
        };
        self.merge18.audio.retire();
        self.merge18.notice = None;
        let stamp = AudioStamp {
            project,
            editor_rev: self.rev,
            request,
            generation: self.merge18.audio.generation,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let worker_stamp = stamp.clone();
        let gate = self.render_gate.clone();
        self.branch_merge_launch(ctx, Stage::AudioPrepare, Some(cancel), move || {
            let result = (|| {
                let _guard = audio_render_gate(&gate, &worker_cancel)?;
                let store = BranchStore::for_project(&worker_stamp.project)?;
                prepare_branch_audio(
                    &tools,
                    &store,
                    request.left,
                    request.right,
                    request.start,
                    request.end,
                    &worker_cancel,
                )
            })();
            Reply::AudioPrepared(worker_stamp, result)
        });
        if self.branch_merge_busy() {
            self.merge18.audio.running = Some((stamp, AudioWork::Prepare));
        }
    }

    pub(super) fn start_branch_audition(&mut self, ctx: &egui::Context, side: Side) {
        if self.branch_busy() || ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        let Some(ready) = self.merge18.audio.ready.as_ref() else {
            return;
        };
        let lang = self.merge18.lang;
        if !self.branch_audio_stamp_matches(&ready.stamp) {
            self.merge18.audio.stale(lang);
            return;
        }
        let tools = match self.tools() {
            Ok(tools) if tools.ffplay().is_some() => tools,
            Ok(_) => {
                self.merge18.audio.say(lang.t(
                    "FFplay недоступен. Измеренные уровни сохранены; звук не запущен.",
                    "FFplay is unavailable. Measurements are still available; audio did not start.",
                ), true);
                return;
            }
            Err(error) => {
                self.merge18.audio.say(format!("{error:#}"), true);
                return;
            }
        };
        let stamp = ready.stamp.clone();
        let checked = ready.checked.clone();
        let store = match BranchStore::for_project(&stamp.project).and_then(|store| {
            checked.revalidate_identity(&store)?;
            Ok(store)
        }) {
            Ok(store) => store,
            Err(error) => {
                self.merge18.audio.stale_error(lang, error);
                return;
            }
        };
        self.merge18.audio.notice = None;
        self.merge18.notice = None;
        let worker_stamp = stamp.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        self.branch_merge_launch(ctx, Stage::AudioPlay, Some(cancel), move || {
            let result = checked.audition(&tools, &store, side, &worker_cancel);
            Reply::AudioPlayed(worker_stamp, side, result)
        });
        if self.branch_merge_busy() {
            self.merge18.audio.running = Some((stamp, AudioWork::Play(side)));
        }
    }

    pub(super) fn branch_audio_stop(&mut self) {
        if matches!(
            self.merge18.audio.running.as_ref(),
            Some((_, AudioWork::Play(_)))
        ) {
            // STOP won't discard a valid ready pair. Another side must still
            // wait for the real child to stop and be reaped.
            self.merge18.audio.stop_worker();
        } else {
            self.merge18.audio.retire();
        }
    }

    pub(super) fn finish_branch_audio(
        &mut self,
        stamp: AudioStamp,
        result: Result<BranchAudioReview>,
    ) {
        let running = self.merge18.audio.running.take();
        if !self.branch_audio_stamp_matches(&stamp)
            || !matches!(running, Some((live, AudioWork::Prepare)) if live == stamp)
        {
            return;
        }
        let lang = self.merge18.lang;
        let result = result.and_then(|checked| {
            let store = BranchStore::for_project(&stamp.project)?;
            checked.revalidate_identity(&store)?;
            let [a, b] = checked.revisions();
            let range = checked.range();
            let clock = checked.clock();
            anyhow::ensure!(
                [a.id, b.id] == [stamp.request.left, stamp.request.right]
                    && (range.start_frame(), range.end_frame())
                        == (stamp.request.start, stamp.request.end)
                    && (12_000..=144_000).contains(&range.sample_count())
                    && matches!(clock.fps(), 24 | 60 | 120),
                "Prepared audio did not match the selected revisions and frame range"
            );
            range.validate_for(clock)?;
            Ok(Ready {
                stamp,
                checked: Arc::new(checked),
                checked_at: Instant::now(),
            })
        });
        match result {
            Ok(ready) => self.merge18.audio.ready = Some(ready),
            Err(error) => self.merge18.audio.say(
                format!(
                    "{}: {error:#}",
                    lang.t("Сравнение звука недоступно", "Audio comparison unavailable")
                ),
                true,
            ),
        }
    }

    pub(super) fn finish_branch_audition(
        &mut self,
        stamp: AudioStamp,
        side: Side,
        result: Result<BranchAudition>,
    ) {
        let running = self.merge18.audio.running.take();
        if !self.branch_audio_stamp_matches(&stamp)
            || !matches!(running, Some((live, AudioWork::Play(which))) if live == stamp && which == side)
        {
            return;
        }
        let lang = self.merge18.lang;
        let current = self.merge18.audio.ready.as_ref().map(|ready| {
            BranchStore::for_project(&stamp.project)
                .and_then(|store| ready.checked.revalidate_identity(&store))
        });
        match current {
            Some(Ok(())) => {}
            Some(Err(error)) => {
                self.merge18.audio.stale_error(lang, error);
                return;
            }
            None => return,
        }
        match result {
            Ok(BranchAudition::Completed) => self.merge18.audio.say(
                format!(
                    "{} · {}",
                    side_label(side),
                    lang.t(
                        "FFplay завершил воспроизведение диапазона.",
                        "FFplay completed playback of the range."
                    )
                ),
                false,
            ),
            Ok(BranchAudition::Cancelled) => self.merge18.audio.say(
                lang.t("Воспроизведение остановлено.", "Playback stopped."),
                false,
            ),
            Err(error) => self.merge18.audio.say(
                format!(
                    "{}: {error:#}",
                    lang.t("Не удалось воспроизвести звук", "Could not play audio")
                ),
                true,
            ),
        }
    }

    pub(super) fn tick_branch_audio(&mut self, ctx: &egui::Context) {
        let close = ctx.input(|input| input.viewport().close_requested());
        if close && self.merge18.open && self.merge18.mode == MergeMode::Audio {
            self.merge18.audio.quit_after_drain |= self
                .merge18
                .job
                .as_ref()
                .is_some_and(|job| job.stage.is_audio());
            self.merge18.audio.retire();
            self.merge18.open = false;
        } else if close
            && self
                .merge18
                .job
                .as_ref()
                .is_some_and(|job| job.stage.is_audio())
        {
            // A switch away from Audio may already be draining this child.
            self.merge18.audio.quit_after_drain = true;
            self.merge18.audio.stop_worker();
        }
        if self.merge18.audio.quit_after_drain && !close && !self.branch_busy() {
            self.merge18.audio.quit_after_drain = false;
            if !self.closing && !self.exiting && self.pending.is_none() {
                self.request_switch(Switch::Quit, ctx);
            }
            return;
        }
        let state = &self.merge18.audio;
        if state.running.is_none() && state.ready.is_none() {
            return;
        }
        let stale = state
            .running
            .as_ref()
            .is_some_and(|(stamp, _)| !self.branch_audio_stamp_matches(stamp))
            || state
                .ready
                .as_ref()
                .is_some_and(|ready| !self.branch_audio_stamp_matches(&ready.stamp));
        let lang = self.merge18.lang;
        if stale {
            self.merge18.audio.stale(lang);
            return;
        }
        if let Some(ready) = &mut self.merge18.audio.ready {
            if ready.checked_at.elapsed() >= WATCH {
                let result = BranchStore::for_project(&ready.stamp.project)
                    .and_then(|store| ready.checked.revalidate_identity(&store));
                if let Err(error) = result {
                    self.merge18.audio.stale_error(lang, error);
                    return;
                }
                ready.checked_at = Instant::now();
            }
            ctx.request_repaint_after(WATCH.saturating_sub(ready.checked_at.elapsed()));
        }
        if self.merge18.audio.running.is_some() {
            ctx.request_repaint_after(POLL);
        }
    }
}

fn audio_render_gate<'a>(
    gate: &'a Mutex<()>,
    cancel: &AtomicBool,
) -> Result<std::sync::MutexGuard<'a, ()>> {
    loop {
        anyhow::ensure!(
            !cancel.load(Ordering::Acquire),
            "Branch audio preparation cancelled"
        );
        match gate.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(12)),
            Err(std::sync::TryLockError::Poisoned(_)) => bail!("Branch audio renderer unavailable"),
        }
    }
}

fn side_label(side: Side) -> &'static str {
    match side {
        Side::A => "A",
        Side::B => "B",
    }
}

fn dbfs_label(amplitude: f64) -> String {
    dbfs(amplitude).map_or_else(|| "−∞".to_owned(), |d| format!("{d:.2}"))
}

pub(super) fn panel(
    ui: &mut egui::Ui,
    state: &mut BranchMergeUi,
    available: bool,
    playable: bool,
) -> Option<Action> {
    let lang = state.lang;
    let busy = state.job.is_some();
    let mut changed = false;
    let mut action = None;
    ui.label(lang.t(
        "Два сохранённых снимка одного родителя используют общий исходник, доступный сейчас. В снимках нет копий звука. Монтаж и курсор не меняются.",
        "Two saved children of one parent use the shared source available now. Snapshots contain no audio copies. The live edit and playhead stay unchanged.",
    ));
    ui.horizontal_wrapped(|ui| {
        ui.label(lang.t("Снимок A", "Snapshot A"));
        changed |= child_choice(
            ui,
            "audio-left",
            &state.revisions,
            &mut state.audio.left,
            state.audio.right,
            lang,
        );
        ui.label(lang.t("Снимок B", "Snapshot B"));
        changed |= child_choice(
            ui,
            "audio-right",
            &state.revisions,
            &mut state.audio.right,
            state.audio.left,
            lang,
        );
        if ui
            .add_enabled(
                state.audio.left.is_some() && state.audio.right.is_some(),
                egui::Button::new(lang.t("Поменять A/B", "Swap A/B")),
            )
            .clicked()
        {
            std::mem::swap(&mut state.audio.left, &mut state.audio.right);
            changed = true;
        }
    });
    ui.horizontal_wrapped(|ui| {
        ui.label(lang.t(
            "Начальный кадр Program (от 0)",
            "First Program frame (from 0)",
        ));
        changed |= ui
            .add(
                egui::TextEdit::singleline(&mut state.audio.start)
                    .id_salt("branch34.start")
                    .desired_width(70.0)
                    .char_limit(64),
            )
            .changed();
        ui.label(lang.t("Конечный кадр (не входит)", "End frame (exclusive)"));
        changed |= ui
            .add(
                egui::TextEdit::singleline(&mut state.audio.end)
                    .id_salt("branch34.end")
                    .desired_width(70.0)
                    .char_limit(64),
            )
            .changed();
    });
    ui.weak(lang.t(
        "0,25–3 с · конец Program допустим. Один короткий клип V1, различается только громкость. Только проверенные PCM в MOV или AAC-LC в MP4, стерео 48 кГц.",
        "0.25–3 s · Program EOF allowed. One short V1 clip; only gain differs. Verified inputs only: PCM in MOV or AAC-LC in MP4, stereo at 48 kHz.",
    ));
    if changed {
        if state.audio.ready.is_some() || state.audio.running.is_some() {
            state.audio.stale(lang);
        } else {
            state.audio.retire();
        }
    }
    let complete = state.audio.request(&state.revisions).is_some();
    ui.horizontal_wrapped(|ui| {
        if ui.add_enabled(!busy && available && complete,
            egui::Button::new(lang.t("Подготовить звук A/B", "Prepare audio A/B")))
            .on_disabled_hover_text(if !complete {
                lang.t("Выберите два разных дочерних снимка одного родителя и целые кадры: начало раньше конца.",
                       "Choose two different children of one parent and whole frames, with start before end.")
            } else {
                lang.t("Дождитесь окончания текущей операции.", "Wait for the current operation to finish.")
            }).clicked() {
            action = Some(Action::PrepareAudio);
        }
        let listen = !busy && available && playable && state.audio.ready.is_some();
        for (side, label) in [(Side::A, lang.t("Слушать A", "Play A")), (Side::B, lang.t("Слушать B", "Play B"))] {
            if ui.add_enabled(listen, egui::Button::new(label)).clicked() {
                action = Some(Action::PlayAudio(side));
            }
        }
        if let Some(job) = state.job.as_ref().filter(|job| job.stage.is_audio()) {
            ui.spinner();
            let cancelling = job.cancel.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire));
            let playing = matches!(job.stage, Stage::AudioPlay);
            if cancelling {
                ui.weak(lang.t("Останавливаем…", "Stopping…"));
            } else if let Some((_, AudioWork::Play(side))) = &state.audio.running {
                ui.weak(format!("{} {}…", lang.t("FFplay: запуск и вывод", "FFplay: starting and playing"), side_label(*side)));
            } else if !playing {
                ui.weak(lang.t("Проверяем снимки и готовим два звуковых диапазона…", "Checking snapshots and preparing both audio ranges…"));
            }
            if ui.add_enabled(!cancelling, egui::Button::new(if playing {
                lang.t("Стоп", "Stop")
            } else { lang.t("Отменить подготовку", "Cancel preparation") })).clicked() {
                action = Some(Action::StopAudio);
            }
        }
    });
    if let Some((text, error)) = state.audio.notice.as_ref().or(state.notice.as_ref()) {
        ui.label(
            Rich::new(text)
                .small()
                .color(if *error { C::LIGHT_RED } else { design::MUTED }),
        );
    }
    if let Some(ready) = &state.audio.ready {
        let range = ready.checked.range();
        let clock = ready.checked.clock();
        ui.label(
            Rich::new(format!(
                "Program [{}, {}) · {} fps · {} {}",
                range.start_frame(),
                range.end_frame(),
                clock.fps(),
                range.sample_count(),
                lang.t("стереопар · 48 кГц", "stereo pairs · 48 kHz")
            ))
            .monospace()
            .strong(),
        );
        ui.weak(format!(
            "{} [{}, {})",
            lang.t("Отсчёты Program", "Program samples"),
            range.start_sample(),
            range.end_sample()
        ));
        let revisions = ready.checked.revisions();
        egui::Grid::new("branch34.levels")
            .spacing([14.0, 3.0])
            .show(ui, |ui| {
                ui.weak(lang.t("Снимок", "Snapshot"));
                ui.weak("L · Peak / RMS");
                ui.weak("R · Peak / RMS");
                ui.end_row();
                for (i, side) in [Side::A, Side::B].into_iter().enumerate() {
                    let title = format!(
                        "{} · {} · ×{:.3}",
                        side_label(side),
                        revision_title(revisions[i]),
                        ready.checked.gain(side)
                    );
                    ui.add(egui::Label::new(title.as_str()).truncate())
                        .on_hover_text(title.as_str());
                    for channel in ready.checked.levels(side).channels {
                        ui.monospace(format!(
                            "{} / {}",
                            dbfs_label(channel.sample_peak),
                            dbfs_label(channel.rms)
                        ));
                    }
                    ui.end_row();
                }
            });
        ui.weak(lang.t(
            "Уровни dBFS по отсчётам штатного MP4 после декодирования AAC, без нормализации. A и B начинают с одного отсчёта; звук на устройстве не проверяется.",
            "Sample dBFS from the standard MP4 after AAC decoding, without normalization. A and B start at the same sample; physical output is not verified.",
        ));
        if !playable {
            ui.weak(lang.t(
                "FFplay недоступен. Уровни можно сравнить без прослушивания.",
                "FFplay is unavailable. Levels can still be compared without playback.",
            ));
        }
    }
    ui.separator();
    if ui.button(lang.t("Закрыть", "Close")).clicked() {
        action = Some(Action::Close);
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(value: u32) -> RevisionId {
        RevisionId::new(value).unwrap()
    }

    fn fixture() -> BranchMergeUi {
        let revisions = [
            (1, None),
            (2, Some(id(1))),
            (3, Some(id(1))),
            (4, Some(id(2))),
        ]
        .into_iter()
        .map(|(value, parent)| Revision {
            id: id(value),
            name: format!("Stored #{value}"),
            created_unix_seconds: 0,
            duration_ms: 1500,
            parent,
        })
        .collect();
        BranchMergeUi {
            open: true,
            mode: MergeMode::Audio,
            revisions,
            audio: AudioUi {
                left: Some(id(2)),
                right: Some(id(3)),
                start: "0".into(),
                end: "36".into(),
                ..AudioUi::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn exact_frame_pair_requires_distinct_confirmed_parent_candidates_and_ordered_input() {
        let mut state = fixture();
        let request = state.audio.request(&state.revisions).unwrap();
        assert_eq!(
            (request.left, request.right, request.start, request.end),
            (id(2), id(3), 0, 36)
        );
        for invalid in [
            "",
            "-1",
            "+6",
            "36",
            "37",
            "0.5",
            "0 ",
            " 0",
            "18446744073709551616",
        ] {
            state.audio.start = invalid.into();
            assert!(
                state.audio.request(&state.revisions).is_none(),
                "{invalid:?}"
            );
        }
        state.audio.start = "0".into();
        for invalid in [
            "0",
            "36.0",
            "18446744073709551615extra",
            "0000000000000000000064",
        ] {
            state.audio.end = invalid.into();
            assert!(
                state.audio.request(&state.revisions).is_none(),
                "{invalid:?}"
            );
        }
        state.audio.end = "36".into();
        for invalid in [None, Some(id(1)), Some(id(2)), Some(id(4))] {
            state.audio.right = invalid;
            assert!(state.audio.request(&state.revisions).is_none());
        }
        assert!(!state.can_commit());
    }

    #[test]
    fn switch_retires_authority_but_does_not_admit_a_second_shared_worker() {
        let mut state = fixture();
        let request = state.audio.request(&state.revisions).unwrap();
        let generation = state.audio.generation;
        let stamp = AudioStamp {
            project: PathBuf::from("Project.kadrs"),
            editor_rev: 1,
            generation,
            request,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let (_tx, rx) = mpsc::channel();
        state.job = Some(Pending {
            stage: Stage::AudioPlay,
            rx,
            cancel: Some(cancel.clone()),
        });
        state
            .audio
            .attach_worker(thread::spawn(|| {}), cancel.clone());
        state.audio.running = Some((stamp, AudioWork::Play(Side::A)));
        state.mode = MergeMode::Legacy;
        state.after_mode_choice(MergeMode::Audio);
        assert!(cancel.load(Ordering::Acquire));
        assert!(state.job.as_ref().is_some_and(|job| job.stage.is_audio()));
        assert!(state.audio.worker.is_some());
        assert!(state.audio.running.is_none());
        state.mode = MergeMode::Audio;
        state.after_mode_choice(MergeMode::Legacy);
        assert_eq!(state.audio.request(&state.revisions), Some(request));
        assert_ne!(state.audio.generation, generation);
    }

    #[test]
    fn whole_reset_cancels_and_waits_for_the_branch_worker() {
        let mut state = fixture();
        let cancel = Arc::new(AtomicBool::new(false));
        let seen_closed = Arc::new(AtomicBool::new(false));
        let (worker_cancel, worker_done) = (cancel.clone(), seen_closed.clone());
        let join = thread::spawn(move || {
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(2) {
                if worker_cancel.load(Ordering::Acquire) {
                    worker_done.store(true, Ordering::Release);
                    return;
                }
                thread::sleep(Duration::from_millis(1));
            }
        });
        state.audio.attach_worker(join, cancel);
        drop(state);
        assert!(seen_closed.load(Ordering::Acquire));
    }

    #[test]
    fn modal_close_wins_over_coalesced_audio_prepare_or_play() {
        for action in [Action::PrepareAudio, Action::PlayAudio(Side::A)] {
            assert!(matches!(
                visual_ui::modal_action(true, false, true, true, Some(action)),
                Some(Action::Close)
            ));
            assert!(matches!(
                visual_ui::modal_action(false, true, true, true, Some(action)),
                Some(Action::Close)
            ));
        }
    }
}
