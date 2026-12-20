//! Physical, read-only comparison of exactly two stored revisions.
use super::*;
use kadrs::branches_visual_frame::{prepare_branch_visual_frame, BranchVisualFrame};

const WATCH: Duration = Duration::from_millis(650);
const POLL: Duration = Duration::from_millis(40);

#[derive(Default)]
pub(super) struct VisualUi {
    left: Option<RevisionId>,
    right: Option<RevisionId>,
    number: String,
    generation: u64,
    running: Option<Flight>,
    ready: Option<Ready>,
    notice: Option<(String, bool)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Request {
    left: RevisionId,
    right: RevisionId,
    frame: u64,
}

#[derive(Clone)]
pub(super) struct VisualStamp {
    project: PathBuf,
    editor_rev: u64,
    request: Request,
    generation: u64,
}

struct Flight {
    stamp: VisualStamp,
    cancel: Arc<AtomicBool>,
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

struct Ready {
    stamp: VisualStamp,
    checked: BranchVisualFrame,
    parts: [egui::TextureHandle; 2],
    checked_at: Instant,
    same_pixels: bool,
}

impl VisualUi {
    pub(super) fn retire(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        // Flight cancels immediately. Only the shared branch worker slot
        // controls admission of another job, including during cancellation.
        self.running = None;
        self.ready = None;
        self.notice = None;
    }

    fn retire_stale(&mut self, lang: Language) {
        self.retire();
        self.say(
            lang.t(
                "Условия сравнения изменились. Запросите кадр заново.",
                "The comparison changed. Request the frame again.",
            ),
            false,
        );
    }

    fn say(&mut self, text: impl Into<String>, error: bool) {
        self.notice = Some((text.into(), error));
    }

    fn request(&self, revisions: &[Revision]) -> Option<Request> {
        let (left, right) = (self.left?, self.right?);
        if left == right
            || self.number.is_empty()
            || self.number.len() > 20
            || !self.number.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        let parent = |id| revisions.iter().find(|row| row.id == id)?.parent;
        let a = parent(left)?;
        let b = parent(right)?;
        // This is only a usability filter; displayed parent IDs are not proof.
        if a != b {
            return None;
        }
        Some(Request {
            left,
            right,
            frame: self.number.parse().ok()?,
        })
    }
}

/// A close must not be overridden by a click on Render or any old merge
/// control coalesced with a mode change in the same modal input pass.
pub(super) fn modal_action(
    was_visual: bool,
    is_visual: bool,
    should_close: bool,
    close_allowed: bool,
    inside: Option<Action>,
) -> Option<Action> {
    if should_close && close_allowed && (was_visual || is_visual) {
        Some(Action::Close)
    } else {
        inside.or_else(|| (should_close && close_allowed).then_some(Action::Close))
    }
}

impl Studio {
    pub(super) fn branch_visual_available(&self) -> bool {
        self.file.is_some()
            && self.pending.is_none()
            && self.media_proof_switch.is_none()
            && !self.closing
            && !self.exiting
            && self.progress.is_none()
            && !self.importing
            && self.stream.is_none()
            && !self.autoplay
            && !self.recovery_blocks_editor()
            && !self.matte47.is_open()
    }

    fn branch_visual_matches(&self, stamp: &VisualStamp) -> bool {
        let modal = &self.merge18;
        modal.open
            && modal.mode == MergeMode::VisualFrame
            && self.branch_visual_available()
            && self.file.as_deref() == Some(stamp.project.as_path())
            && self.rev == stamp.editor_rev
            && modal.visual.generation == stamp.generation
            && modal.visual.request(&modal.revisions) == Some(stamp.request)
    }

    pub(super) fn start_branch_visual(&mut self, ctx: &egui::Context) {
        if self.branch_busy()
            || !self.merge18.open
            || self.merge18.mode != MergeMode::VisualFrame
            || !self.branch_visual_available()
        {
            return;
        }
        let Some(request) = self.merge18.visual.request(&self.merge18.revisions) else {
            return;
        };
        let Some(project) = self.file.clone() else {
            return;
        };
        let lang = self.merge18.lang;
        let tools = match self.tools() {
            Ok(tools) => tools,
            Err(error) => {
                self.merge18.visual.retire();
                self.merge18.visual.say(format!("{error:#}"), true);
                return;
            }
        };
        self.merge18.visual.retire();
        self.merge18.notice = None;
        let stamp = VisualStamp {
            project,
            editor_rev: self.rev,
            request,
            generation: self.merge18.visual.generation,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let work_cancel = cancel.clone();
        let work_stamp = stamp.clone();
        let gate = self.render_gate.clone();
        // No live cut, Program seek/stop, preview cancel, preview quality or
        // mutable branch capability is captured by this specialized worker.
        self.branch_merge_launch(ctx, Stage::VisualFrame, Some(cancel.clone()), move || {
            let result = (|| {
                let _guard = visual_gate(&gate, &work_cancel)?;
                let store = BranchStore::for_project(&work_stamp.project)?;
                prepare_branch_visual_frame(
                    &tools,
                    &store,
                    request.left,
                    request.right,
                    request.frame,
                    &work_cancel,
                )
            })();
            Reply::VisualFrame(work_stamp, result)
        });
        if self.merge18.job.is_some() {
            self.merge18.visual.running = Some(Flight { stamp, cancel });
            ctx.request_repaint_after(POLL);
        } else {
            // The common launcher reports actual spawn failures through the
            // common notice. Do not retain a phantom in-flight visual stamp.
            if let Some((notice, error)) = self.merge18.notice.take() {
                self.merge18.visual.say(notice, error);
            } else {
                self.merge18.visual.say(
                    lang.t(
                        "Не удалось запустить просмотр кадра.",
                        "Could not start frame comparison.",
                    ),
                    true,
                );
            }
        }
    }

    pub(super) fn finish_branch_visual(
        &mut self,
        ctx: &egui::Context,
        stamp: VisualStamp,
        result: Result<BranchVisualFrame>,
    ) {
        let valid = self.branch_visual_matches(&stamp)
            && self.merge18.visual.running.as_ref().is_some_and(|job| {
                job.stamp.generation == stamp.generation && !job.cancel.load(Ordering::Acquire)
            });
        if !valid {
            return;
        }
        let _completed = self.merge18.visual.running.take();
        if ctx.input(|input| input.viewport().close_requested()) {
            self.merge18.visual.retire();
            return;
        }
        let result = result.and_then(|checked| {
            let store = BranchStore::for_project(&stamp.project)?;
            checked.revalidate_identity(&store)?;
            let [a, b] = checked.revisions();
            anyhow::ensure!(
                [a.id, b.id] == [stamp.request.left, stamp.request.right]
                    && checked.frame().frame == stamp.request.frame,
                "The rendered comparison is not the selected frame and revision order"
            );
            let parts = upload(ctx, checked.frame())?;
            let same_pixels = checked.frame().before == checked.frame().after;
            // No CPU encoding work occurs here. Recheck after texture creation
            // so a source/store replacement cannot publish a known stale pair.
            checked.revalidate_identity(&store)?;
            Ok(Ready {
                stamp,
                checked,
                parts,
                checked_at: Instant::now(),
                same_pixels,
            })
        });
        match result {
            Ok(ready) => {
                self.merge18.visual.ready = Some(ready);
                ctx.request_repaint_after(WATCH);
            }
            Err(error) => {
                let lang = self.merge18.lang;
                self.merge18.visual.say(
                    format!(
                        "{}: {error:#}",
                        lang.t("Кадр сравнения недоступен", "Comparison frame unavailable")
                    ),
                    true,
                );
            }
        }
        ctx.request_repaint();
    }

    pub(super) fn tick_branch_visual(&mut self, ctx: &egui::Context) {
        let state = &self.merge18.visual;
        if state.running.is_none() && state.ready.is_none() {
            return;
        }
        if ctx.input(|input| input.viewport().close_requested()) {
            self.merge18.visual.retire();
            return;
        }
        let stale = state
            .running
            .as_ref()
            .is_some_and(|job| !self.branch_visual_matches(&job.stamp))
            || state
                .ready
                .as_ref()
                .is_some_and(|ready| !self.branch_visual_matches(&ready.stamp));
        if stale {
            self.merge18.visual.retire_stale(self.merge18.lang);
            return;
        }
        let Some(ready) = self.merge18.visual.ready.as_mut() else {
            return;
        };
        if ready.checked_at.elapsed() >= WATCH {
            let result = BranchStore::for_project(&ready.stamp.project)
                .and_then(|store| ready.checked.revalidate_identity(&store));
            ready.checked_at = Instant::now();
            if let Err(error) = result {
                let lang = self.merge18.lang;
                self.merge18.visual.retire();
                self.merge18.visual.say(
                    format!(
                        "{}: {error:#}",
                        lang.t(
                            "Снимок, проект или оригинал изменился. Запросите кадр заново",
                            "A snapshot, the project, or the original changed. Request the frame again",
                        )
                    ),
                    true,
                );
                return;
            }
        }
        ctx.request_repaint_after(WATCH.saturating_sub(ready.checked_at.elapsed()));
    }
}

fn visual_gate<'a>(
    gate: &'a Mutex<()>,
    cancel: &AtomicBool,
) -> Result<std::sync::MutexGuard<'a, ()>> {
    loop {
        anyhow::ensure!(
            !cancel.load(Ordering::Acquire),
            "Branch frame comparison cancelled"
        );
        match gate.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(12)),
            Err(std::sync::TryLockError::Poisoned(_)) => bail!("Branch frame renderer unavailable"),
        }
    }
}

fn upload(ctx: &egui::Context, frame: &ImpactAbFrame) -> Result<[egui::TextureHandle; 2]> {
    let (width, height) = (frame.width as usize, frame.height as usize);
    let extent = width.checked_mul(height).and_then(|n| n.checked_mul(4));
    anyhow::ensure!(
        (80..=640).contains(&width)
            && (80..=360).contains(&height)
            && matches!(frame.fps, 24 | 60 | 120)
            && extent == Some(frame.before.len())
            && extent == Some(frame.after.len()),
        "Invalid full-size Branches pictures"
    );
    let texture = |name, rgba: &[u8]| {
        ctx.load_texture(
            name,
            egui::ColorImage::from_rgba_unmultiplied([width, height], rgba),
            egui::TextureOptions::LINEAR,
        )
    };
    Ok([
        texture("Saved revision A", &frame.before),
        texture("Saved revision B", &frame.after),
    ])
}

pub(super) fn panel(
    ui: &mut egui::Ui,
    state: &mut BranchMergeUi,
    rows_h: f32,
    available: bool,
) -> Option<Action> {
    let lang = state.lang;
    let busy = state.job.is_some();
    let mut changed = false;
    let mut action = None;
    ui.label(lang.t(
        "Два сохранённых дочерних снимка одного родителя. Оба кадра берутся из снимков, а не из текущего монтажа.",
        "Two saved children of one parent. Both pictures come from the snapshots, not the live edit.",
    ));
    ui.horizontal_wrapped(|ui| {
        ui.label(lang.t("Снимок A", "Snapshot A"));
        changed |= child_choice(
            ui,
            "visual-left",
            &state.revisions,
            &mut state.visual.left,
            state.visual.right,
            lang,
        );
        ui.label(lang.t("Снимок B", "Snapshot B"));
        changed |= child_choice(
            ui,
            "visual-right",
            &state.revisions,
            &mut state.visual.right,
            state.visual.left,
            lang,
        );
        if ui
            .add_enabled(
                state.visual.left.is_some() && state.visual.right.is_some(),
                egui::Button::new(lang.t("Поменять A/B", "Swap A/B")),
            )
            .clicked()
        {
            std::mem::swap(&mut state.visual.left, &mut state.visual.right);
            changed = true;
        }
    });
    ui.horizontal_wrapped(|ui| {
        ui.label(lang.t("Кадр Program (от 0)", "Program frame (zero-based)"));
        changed |= ui
            .add(
                egui::TextEdit::singleline(&mut state.visual.number)
                    .id_salt("branch25.program-frame")
                    .hint_text(lang.t("Номер кадра", "Frame number"))
                    .desired_width(104.0)
                    .char_limit(20),
            )
            .changed();
    });
    if changed {
        // Retire before painting, even when input is edited and restored
        // while the prior job is still draining. No stale picture flashes.
        if state.visual.ready.is_some() || state.visual.running.is_some() {
            state.visual.retire_stale(lang);
        } else {
            state.visual.retire();
        }
    }
    let complete = state.visual.request(&state.revisions).is_some();
    let help = if !complete {
        lang.t(
            "Нужны два разных дочерних снимка одного родителя и целый номер кадра от 0.",
            "Choose two different children of one parent and a whole frame number from zero.",
        )
    } else {
        lang.t(
            "Дождитесь окончания работы. Для сравнения Program должен быть на паузе.",
            "Finish the current operation. Program must be paused.",
        )
    };
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(
                !busy && available && complete,
                egui::Button::new(lang.t("Показать кадр A/B", "Show frame A/B")),
            )
            .on_disabled_hover_text(help)
            .clicked()
        {
            action = Some(Action::RenderVisualFrame);
        }
        if let Some(job) = &state.job {
            ui.spinner();
            if job
                .cancel
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
            {
                ui.weak(lang.t("Останавливаем сравнение…", "Stopping comparison…"));
            } else {
                ui.weak(lang.t(
                    "Проверяем снимки и готовим два точных кадра…",
                    "Verifying the snapshots and rendering both exact frames…",
                ));
                if ui
                    .button(lang.t("Отменить просмотр", "Cancel comparison"))
                    .clicked()
                {
                    action = Some(Action::CancelProof);
                }
            }
        } else if state.visual.ready.is_some()
            && ui.button(lang.t("Скрыть кадры", "Hide stills")).clicked()
        {
            action = Some(Action::HideVisualFrame);
        }
    });
    if let Some((text, error)) = &state.visual.notice {
        ui.label(
            Rich::new(text)
                .small()
                .color(if *error { C::LIGHT_RED } else { design::MUTED }),
        );
    } else if let Some((text, error)) = &state.notice {
        ui.label(
            Rich::new(text)
                .small()
                .color(if *error { C::LIGHT_RED } else { design::MUTED }),
        );
    }
    if let Some(ready) = &state.visual.ready {
        let f = ready.checked.frame();
        ui.label(
            Rich::new(format!(
                "{} #{} · {} fps",
                lang.t("Кадр Program (от 0)", "Program frame (zero-based)"),
                f.frame,
                f.fps
            ))
            .strong()
            .monospace(),
        );
        let revisions = ready.checked.revisions();
        let side = |ui: &mut egui::Ui, i: usize, available: f32| {
            let tag = if i == 0 { "A" } else { "B" };
            let name = format!("{tag} · {}", revision_title(revisions[i]));
            ui.add(egui::Label::new(name.as_str()).truncate())
                .on_hover_text(name.as_str());
            let texture = &ready.parts[i];
            let size = texture.size_vec2();
            let scale = (available / size.x).min(172.0 / size.y).min(1.0);
            ui.add(egui::Image::new((texture.id(), size * scale)));
        };
        egui::ScrollArea::vertical()
            .id_salt("branch25.still-pair")
            .max_height(rows_h)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                let width = ui.available_width();
                if width >= 430.0 {
                    let half = (width - ui.spacing().item_spacing.x) * 0.5;
                    ui.horizontal_top(|ui| {
                        for i in [0, 1] {
                            ui.allocate_ui_with_layout(
                                egui::vec2(half, 0.0),
                                egui::Layout::top_down(egui::Align::Min),
                                |ui| side(ui, i, half),
                            );
                        }
                    });
                } else {
                    for i in [0, 1] {
                        side(ui, i, width);
                    }
                }
            });
        if ready.same_pixels {
            ui.weak(lang.t(
                "Пиксели этих двух кадров совпадают.",
                "The pixels in these two pictures match.",
            ));
        }
        ui.weak(lang.t(
            "Один и тот же кадр. Без воспроизведения звука и без изменений в проекте.",
            "The same frame in both snapshots. No audio playback or changes to the project.",
        ));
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

    fn revisions() -> Vec<Revision> {
        let get = |n| RevisionId::new(n).unwrap();
        [
            (1, None),
            (2, Some(get(1))),
            (3, Some(get(1))),
            (4, Some(get(3))),
        ]
        .into_iter()
        .map(|(id, parent)| Revision {
            id: get(id),
            name: format!("Stored #{id}"),
            created_unix_seconds: 0,
            duration_ms: 1500,
            parent,
        })
        .collect()
    }

    #[test]
    fn request_requires_explicit_distinct_pair_and_unrounded_frame() {
        let rows = revisions();
        let id = |n| RevisionId::new(n);
        let mut ui = VisualUi {
            left: id(2),
            right: id(3),
            ..Default::default()
        };
        assert!(ui.request(&rows).is_none());
        for text in ["-1", "1.5", "+2", "1 ", "18446744073709551616"] {
            ui.number = text.into();
            assert!(ui.request(&rows).is_none(), "{text}");
        }
        ui.number = "0".into();
        assert_eq!(ui.request(&rows).unwrap().frame, 0);
        ui.number = "18".into();
        let request = ui.request(&rows).unwrap();
        assert_eq!(
            (request.left, request.right, request.frame),
            (id(2).unwrap(), id(3).unwrap(), 18)
        );
        std::mem::swap(&mut ui.left, &mut ui.right);
        assert_eq!(ui.request(&rows).unwrap().left, request.right);
        for bad in [id(1), id(3), id(4), None] {
            ui.right = bad;
            assert!(ui.request(&rows).is_none());
        }
    }

    #[test]
    fn retirement_cancels_the_held_worker_and_changes_epoch_even_if_input_returns() {
        let rows = revisions();
        let mut state = BranchMergeUi {
            open: true,
            mode: MergeMode::VisualFrame,
            revisions: rows,
            ..Default::default()
        };
        state.visual.left = RevisionId::new(2);
        state.visual.right = RevisionId::new(3);
        state.visual.number = "12".into();
        let request = state.visual.request(&state.revisions).unwrap();
        let old = state.visual.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        let (_tx, rx) = mpsc::channel();
        state.job = Some(Pending {
            stage: Stage::VisualFrame,
            rx,
            cancel: Some(cancel.clone()),
        });
        state.visual.running = Some(Flight {
            stamp: VisualStamp {
                project: PathBuf::from("Project.kadrs"),
                editor_rev: 1,
                generation: old,
                request,
            },
            cancel: cancel.clone(),
        });
        state.mode = MergeMode::Legacy;
        state.after_mode_choice(MergeMode::VisualFrame);
        assert!(cancel.load(Ordering::Acquire));
        assert!(state.job.is_some());
        assert!(!state.can_commit());
        state.mode = MergeMode::VisualFrame;
        state.after_mode_choice(MergeMode::Legacy);
        assert_eq!(state.visual.request(&state.revisions), Some(request));
        assert_ne!(state.visual.generation, old);
        assert!(!state.can_commit());
    }

    #[test]
    fn inspection_close_wins_but_old_modes_keep_their_order() {
        assert!(matches!(
            modal_action(true, false, true, true, Some(Action::Commit)),
            Some(Action::Close)
        ));
        assert!(matches!(
            modal_action(false, true, true, true, Some(Action::RenderVisualFrame)),
            Some(Action::Close)
        ));
        assert!(matches!(
            modal_action(false, false, true, true, Some(Action::Commit)),
            Some(Action::Commit)
        ));
        assert!(modal_action(false, false, true, false, None).is_none());
    }
}
