//! Transition Lab's detached Mix midpoint authoring from one installed marker.
use super::*;
use kadrs::{
    rhythm::BeatMarker,
    transition_beat_phase::BeatPhasePlan,
    transition_beat_review::{
        plan_beat_phase_for_marker, prepare_beat_phase_review, BeatPhaseReview,
    },
};

const WATCH: Duration = Duration::from_millis(650);
const POLL: Duration = Duration::from_millis(45);

#[derive(Default)]
pub(super) struct BeatUi {
    generation: u64,
    selected: Option<BeatMarker>,
    draft: Option<Planned>,
    job: Option<Job>,
    ready: Option<Ready>,
    notice: Option<(String, bool)>,
}

#[derive(Clone, PartialEq, Eq)]
struct Target {
    editor: TwinStamp,
    selection: Option<Selection>,
    duration_ms: u64,
    marker: BeatMarker,
    generation: u64,
}

#[derive(Clone)]
struct Planned {
    target: Target,
    applied: Vec<u8>,
    plan: BeatPhasePlan,
}

struct Job {
    draft: Planned,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<BeatPhaseReview>>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

struct Ready {
    draft: Planned,
    checked: BeatPhaseReview,
    picture: CatalogFrame,
    checked_at: Instant,
}

impl BeatUi {
    pub(super) fn busy(&self) -> bool {
        self.job.is_some()
    }

    pub(super) fn retire(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Release);
        }
        // Keep the shared worker admission gate occupied until the old
        // worker answers or disconnects. No previous choice can revive it.
        self.selected = None;
        self.draft = None;
        self.ready = None;
        self.notice = None;
    }

    fn say(&mut self, text: impl Into<String>, error: bool) {
        self.notice = Some((text.into(), error));
    }

    fn stale(&mut self, lang: Language) {
        self.retire();
        self.say(
            lang.t(
                "Проект, стык или метка изменились. Выберите метку и проверьте снова.",
                "The project, seam or marker changed. Select the marker and review again.",
            ),
            true,
        );
    }
}

/// The Quick editor still owns all other drafts. This is a visibility hint,
/// not a replacement for the engine's graph/clock validation on selection.
pub(super) fn visible(draft: Option<&Draft>) -> bool {
    let Some(preset) = draft.and_then(|draft| {
        draft
            .original_transition
            .as_ref()
            .filter(|seam| seam.kind == TransitionKind::Graph)?;
        draft.original_preset.as_ref()
    }) else {
        return false;
    };
    let [mix] = preset.published.as_slice() else {
        return false;
    };
    mix.field == PublishedField::ConstantValue && preset.can_animate_published(mix.node, mix.field)
}

/// The beat subview never owns another editor's pending input or draft.
pub(super) fn quick_draft_ready(draft: Option<&Draft>, rename_pending: bool) -> bool {
    !rename_pending && draft.is_some_and(Draft::is_saved)
}

pub(super) fn dismiss_action(
    was_beat: bool,
    is_beat: bool,
    escape: bool,
    should_close: bool,
) -> bool {
    (was_beat || is_beat) && (escape || should_close)
}

impl Studio {
    fn beat_interactive(&self) -> bool {
        self.transition17.open
            && self.transition17.view == LabView::Beat
            && !self.transition17.wires.active()
            && self.transition_node_inspection_available()
            && !self.importing
            && !self.rhythm15.is_open()
            && !self.impact14.is_open()
            && !self.temporal16.is_open()
            && !self.export13.is_open()
            && !self.matte47.is_open()
    }

    fn beat_layer_available(ctx: &egui::Context) -> bool {
        let lab = egui::LayerId::new(egui::Order::Foreground, egui::Id::new(MODAL));
        !ctx.input(|i| i.viewport().close_requested())
            && ctx.memory(|memory| memory.top_modal_layer().is_none_or(|layer| layer == lab))
    }

    pub(super) fn beat_ui_available(&self, ctx: &egui::Context) -> bool {
        self.beat_interactive() && Self::beat_layer_available(ctx)
    }

    fn beat_scope_now(&self, marker: BeatMarker) -> Option<Target> {
        let state = &self.transition17;
        let draft = state.draft.as_ref()?;
        if !self.beat_interactive()
            || !draft.is_saved()
            || state.beat.selected != Some(marker)
            || !self.cut.beat_markers.contains(&marker)
            || self
                .cut
                .transitions
                .iter()
                .find(|t| t.after_id == draft.seam)
                != draft.original_transition.as_ref()
            || self.cut.transition_graph(draft.seam) != draft.original_preset.as_ref()
        {
            return None;
        }
        Some(Target {
            editor: TwinStamp::of(self, draft.seam),
            selection: self.choice,
            duration_ms: draft.duration_ms,
            marker,
            generation: state.beat.generation,
        })
    }

    fn beat_current(&self, target: &Target) -> bool {
        self.beat_scope_now(target.marker).as_ref() == Some(target)
    }

    fn beat_exact(&self, plan: &Planned) -> Result<()> {
        let draft = self
            .transition17
            .draft
            .as_ref()
            .context("No Mix A/B draft")?;
        let saved = self
            .cut
            .transition_graph(draft.seam)
            .context("No applied Mix A/B")?;
        anyhow::ensure!(
            self.beat_current(&plan.target)
                && serde_json::to_vec(saved)? == plan.applied
                && serde_json::to_vec(&draft.preset)? == plan.applied,
            "The applied Mix, chosen marker or project changed"
        );
        Ok(())
    }

    pub(super) fn open_beat_phase(&mut self, ctx: &egui::Context) {
        if self.transition17.view != LabView::Quick
            || !visible(self.transition17.draft.as_ref())
            || !quick_draft_ready(
                self.transition17.draft.as_ref(),
                self.transition17.quick.rename.is_some(),
            )
            || self.transition17.motion_preview_busy()
            || !self.transition_node_inspection_available()
            || !Self::beat_layer_available(ctx)
        {
            return;
        }
        // A ready Quick view can be revisited unchanged by Back.
        self.transition17.beat.retire();
        self.transition17.view = LabView::Beat;
    }

    pub(super) fn choose_beat_phase(&mut self, ctx: &egui::Context, marker: BeatMarker) {
        let lang = self.transition17.lang;
        self.transition17.beat.retire();
        self.transition17.beat.selected = Some(marker);
        let result: Result<Planned> = (|| {
            anyhow::ensure!(
                self.beat_ui_available(ctx),
                "Another editor operation is active"
            );
            let target = self
                .beat_scope_now(marker)
                .context("The saved Mix or selected marker is no longer current")?;
            let applied = serde_json::to_vec(
                self.cut
                    .transition_graph(target.editor.seam)
                    .context("No applied Mix A/B")?,
            )?;
            let plan = plan_beat_phase_for_marker(
                &self.cut,
                target.editor.seam,
                target.duration_ms,
                marker,
            )?;
            Ok(Planned {
                target,
                applied,
                plan,
            })
        })();
        match result {
            Ok(draft) => self.transition17.beat.draft = Some(draft),
            Err(error) => self.transition17.beat.say(
                format!(
                    "{}: {error:#}",
                    lang.t(
                        "Метка недоступна для Mix",
                        "This marker cannot be used for Mix"
                    )
                ),
                true,
            ),
        }
    }

    pub(super) fn start_beat_phase_review(&mut self, ctx: &egui::Context) {
        if self.transition17.motion_preview_busy() || !self.beat_ui_available(ctx) {
            return;
        }
        let lang = self.transition17.lang;
        let Some(draft) = self.transition17.beat.draft.clone() else {
            return;
        };
        if let Err(error) = self.beat_exact(&draft) {
            self.transition17.beat.stale(lang);
            self.transition17.beat.say(format!("{error:#}"), true);
            return;
        }
        let tools = match self.tools() {
            Ok(tools) => tools,
            Err(error) => {
                self.transition17.beat.say(format!("{error:#}"), true);
                return;
            }
        };
        let timeline = self.cut.clone();
        let target = draft.target.clone();
        let gate = self.render_gate.clone();
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = cancel.clone();
        let wake = ctx.clone();
        self.transition17.beat.ready = None;
        self.transition17.beat.notice = None;
        match thread::Builder::new()
            .name("kadrs-transition-beat-phase".into())
            .spawn(move || {
                let result = (|| {
                    let _guard = twin_gate(&gate, &token)?;
                    prepare_beat_phase_review(
                        &tools,
                        &timeline,
                        target.editor.seam,
                        target.duration_ms,
                        target.marker,
                        &token,
                    )
                })();
                let _ = tx.send(result);
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.transition17.beat.job = Some(Job { draft, cancel, rx });
                ctx.request_repaint_after(POLL);
            }
            Err(error) => self.transition17.beat.say(
                format!(
                    "{}: {error}",
                    lang.t("Не удалось запустить проверку", "Could not start review")
                ),
                true,
            ),
        }
    }

    pub(super) fn cancel_beat_phase(&mut self) {
        let lang = self.transition17.lang;
        self.transition17.beat.retire();
        self.transition17.beat.say(
            lang.t(
                "Проверка отменена. Монтаж не изменён.",
                "Review cancelled. The edit is unchanged.",
            ),
            false,
        );
    }

    pub(super) fn tick_beat_phase(&mut self, ctx: &egui::Context) {
        let beat = &self.transition17.beat;
        let active = beat.selected.is_some() || beat.draft.is_some() || beat.ready.is_some();
        let stale = active && !self.beat_ui_available(ctx)
            || beat
                .draft
                .as_ref()
                .is_some_and(|draft| !self.beat_current(&draft.target))
            || beat.job.as_ref().is_some_and(|job| {
                !job.cancel.load(Ordering::Acquire) && !self.beat_current(&job.draft.target)
            });
        let lang = self.transition17.lang;
        if stale {
            self.transition17.beat.stale(lang);
        }
        let reply = self
            .transition17
            .beat
            .job
            .as_ref()
            .and_then(|job| match job.rx.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(anyhow::anyhow!(
                    "Mix review worker stopped without a response"
                ))),
                Err(mpsc::TryRecvError::Empty) => None,
            });
        if let Some(reply) = reply {
            let job = self
                .transition17
                .beat
                .job
                .take()
                .expect("polled Mix review worker");
            if !job.cancel.load(Ordering::Acquire)
                && self.beat_ui_available(ctx)
                && self.beat_current(&job.draft.target)
            {
                let result = reply.and_then(|checked| {
                    self.beat_exact(&job.draft)?;
                    let target = &job.draft.target;
                    checked.revalidate_for(&self.cut, target.editor.seam, target.duration_ms, target.marker)?;
                    let frame = checked.frame();
                    anyhow::ensure!(checked.plan().marker == job.draft.plan.marker
                        && checked.plan().anchor == job.draft.plan.anchor
                        && serde_json::to_vec(&checked.plan().preset)? == serde_json::to_vec(&job.draft.plan.preset)?
                        && (frame.width, frame.height, frame.fps, frame.frame)
                            == (self.cut.base.width, self.cut.base.height, self.cut.base.fps, job.draft.plan.anchor.frame),
                        "The reviewed Mix, checked raster or physical ordinal did not match the selected draft");
                    let picture = catalog_textures(ctx, frame)?;
                    checked.revalidate_sources()?;
                    Ok(Ready { draft: job.draft.clone(), checked, picture, checked_at: Instant::now() })
                });
                match result {
                    Ok(ready) => self.transition17.beat.ready = Some(ready),
                    Err(error) => self.transition17.beat.say(
                        format!(
                            "{}: {error:#}",
                            lang.t("Кадры Mix не готовы", "Mix stills unavailable")
                        ),
                        true,
                    ),
                }
            }
            ctx.request_repaint();
        }
        if let Some(ready) = &mut self.transition17.beat.ready {
            let elapsed = ready.checked_at.elapsed();
            if elapsed >= WATCH {
                if let Err(error) = ready.checked.revalidate_sources() {
                    self.transition17.beat.retire();
                    self.transition17.beat.say(
                        format!(
                            "{}: {error:#}",
                            lang.t(
                                "Исходник изменился. Выберите метку и проверьте заново",
                                "An original changed. Select the marker and review again"
                            )
                        ),
                        true,
                    );
                    return;
                }
                ready.checked_at = Instant::now();
            }
            ctx.request_repaint_after(WATCH.saturating_sub(ready.checked_at.elapsed()));
        }
        if self.transition17.beat.busy() {
            ctx.request_repaint_after(POLL);
        }
    }

    pub(super) fn apply_beat_phase(&mut self, ctx: &egui::Context) {
        if self.transition17.motion_preview_busy() || !self.beat_ui_available(ctx) {
            return;
        }
        let Some(ready) = self.transition17.beat.ready.take() else {
            return;
        };
        let lang = self.transition17.lang;
        let target = &ready.draft.target;
        let seam = target.editor.seam;
        let result = self.beat_exact(&ready.draft).and_then(|_| {
            ready
                .checked
                .revalidate_for(&self.cut, seam, target.duration_ms, target.marker)
        });
        if let Err(error) = result {
            self.transition17.beat.retire();
            self.transition17.beat.say(
                format!(
                    "{}: {error:#}",
                    lang.t("Проверка устарела", "This review is stale")
                ),
                true,
            );
            return;
        }
        if self
            .mutate(|timeline| {
                ready
                    .checked
                    .apply_to(timeline, seam, target.duration_ms, target.marker)
            })
            .is_none()
        {
            let error = self.note.0.clone();
            self.transition17.beat.retire();
            self.transition17.beat.say(error, true);
            return;
        }
        // Reload only the exact edited graph. transition_lab_pick would seek
        // Program and would hide the ordinary Quick curve editor.
        let preset = ready.draft.plan.preset;
        let original_transition = self
            .cut
            .transitions
            .iter()
            .find(|t| t.after_id == seam)
            .cloned();
        self.transition17.set_draft(Draft {
            seam,
            duration_ms: target.duration_ms,
            original_transition,
            original_preset: Some(preset.clone()),
            preset,
        });
        self.transition17.view = LabView::Quick;
        self.transition_lab_load_twin(seam);
        self.sync_edit();
        let message = lang.t(
            "Кривая Mix применена. Метка, курсор и звук не изменены. Кривую можно править здесь; Ctrl+Z после закрытия.",
            "Mix curve applied. The marker, playhead and audio are unchanged. Edit the curve here; Ctrl+Z after closing."
        );
        self.transition17.status(message, false);
        self.note(message);
        ctx.request_repaint();
    }
}

fn marker_text(marker: BeatMarker, lang: Language) -> String {
    format!(
        "#{} · {} {}",
        marker.id,
        marker.sample,
        lang.t("отсч.", "samples")
    )
}

pub(super) fn panel(
    ui: &mut egui::Ui,
    state: &TransitionLabUi,
    markers: &[BeatMarker],
    body: f32,
    available: bool,
) -> Option<Action> {
    let lang = state.lang;
    let beat = &state.beat;
    let mut action = None;
    let clean = state.draft.as_ref().is_some_and(Draft::is_saved);
    egui::ScrollArea::vertical().id_salt("transition36.beat.body").max_height(body)
        .auto_shrink([false, true]).show(ui, |ui| {
        section(ui, lang.t("MIX A/B ПО МЕТКЕ", "MIX A/B BY MARKER"), design::MINT);
        ui.weak(lang.t(
            "Выберите установленную метку ритма. На ближайшем допустимом кадре стыка доля B будет 50%. Метка и звук не сдвигаются.",
            "Pick an installed Rhythm marker. The nearest eligible overlap frame will be 50% B. The marker and audio do not move.",
        ));
        if !clean {
            ui.weak(lang.t(
                "Нужен применённый Mix без черновых изменений. Вернитесь в «Быстрые параметры» и завершите обычную правку.",
                "Use an applied Mix with no draft edits. Return to Quick parameters and finish the ordinary edit first.",
            ));
            return;
        }
        if markers.is_empty() {
            ui.weak(lang.t("В монтаже нет установленных меток ритма.", "There are no installed Rhythm markers in the edit."));
            return;
        }
        let selected = beat.selected;
        ui.add_enabled_ui(available, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(lang.t("Метка Rhythm · Program 48 кГц", "Rhythm marker · Program 48 kHz"));
                egui::ComboBox::from_id_salt("transition36.installed-marker").width(200.0)
                    .selected_text(selected.map_or_else(|| lang.t("Выберите метку", "Choose a marker").to_owned(),
                        |marker| marker_text(marker, lang)))
                    .show_ui(ui, |ui| {
                        for &marker in markers {
                            if ui.selectable_label(selected == Some(marker), marker_text(marker, lang)).clicked() {
                                action = Some(Action::SelectBeatMarker(marker));
                            }
                        }
                    });
            });
        });
        if action.is_some() {
            // A re-selection always wins over a click on Apply in this pass.
            return;
        }
        if let Some(draft) = &beat.draft {
            let anchor = draft.plan.anchor;
            ui.label(Rich::new(format!("{} #{} · {} {}/{} · Mix B 50%",
                lang.t("Кадр Program (от 0)", "Program frame (zero-based)"), anchor.frame,
                lang.t("в стыке (от 0)", "in overlap (zero-based)"), anchor.seam_frame, anchor.seam_frames))
                .strong().monospace());
            ui.label(format!("{} {} · {} {} · Δ {:+} {}",
                lang.t("Метка", "Marker"), draft.plan.marker.sample,
                lang.t("Старт кадра", "Frame start"), anchor.frame_sample, anchor.delta_samples,
                lang.t("отсч. · 48 кГц", "samples · 48 kHz")));
            if anchor.delta_samples != 0 {
                ui.weak(lang.t("Округлён только выбор кадра. Метка остаётся на точном отсчёте.",
                    "Only the picture selection was rounded. The marker stays on its exact sample."));
            }
            if draft.plan.preset.animation.as_ref().is_some_and(|curve| curve.keys.len() == 4) {
                ui.weak(lang.t("Два соседних ключа 50% дают один видимый кадр, не паузу в переходе.",
                    "Two neighboring 50% keys give one visible frame, not a held transition."));
            }
        }
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(available && !state.motion_preview_busy() && beat.draft.is_some(),
                egui::Button::new(lang.t("Проверить кадр Mix A/B", "Review Mix A/B frame"))).clicked() {
                action = Some(Action::ReviewBeat);
            }
            if let Some(job) = &beat.job {
                ui.spinner();
                ui.weak(if job.cancel.load(Ordering::Acquire) { lang.t("Останавливаем…", "Stopping…") }
                    else { lang.t("Готовим два точных кадра…", "Rendering two exact frames…") });
            }
            if (beat.busy() || beat.ready.is_some()) && ui.button(lang.t("Отменить проверку", "Cancel review")).clicked() {
                action = Some(Action::CancelBeat);
            }
        });
        if let Some(ready) = &beat.ready {
            transition_ab_picture(ui, &ready.picture, lang,
                lang.t("После: Mix 50% на кадре метки", "After: Mix 50% at the marker frame"));
        }
    });
    if let Some((notice, error)) = &beat.notice {
        ui.label(
            Rich::new(notice)
                .small()
                .color(if *error { C::LIGHT_RED } else { design::MINT }),
        );
    }
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if action.is_none()
            && ui
                .add_enabled(
                    available && !state.motion_preview_busy() && beat.ready.is_some(),
                    egui::Button::new(lang.t("Применить кривую Mix", "Apply Mix curve")),
                )
                .clicked()
        {
            action = Some(Action::ApplyBeat);
        }
        if ui
            .button(lang.t("Назад к параметрам", "Back to parameters"))
            .clicked()
        {
            action = Some(Action::LeaveBeat);
        }
        if ui.button(lang.t("Закрыть", "Close")).clicked() {
            action = Some(Action::Close);
        }
    });
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> Target {
        Target {
            editor: TwinStamp {
                rev: 7,
                file: Some(PathBuf::from("one.kadrs")),
                seam: 11,
            },
            selection: Some(Selection::Video(11)),
            duration_ms: 500,
            marker: BeatMarker {
                id: 8,
                sample: 16_600,
            },
            generation: 1,
        }
    }

    #[test]
    fn same_marker_id_is_not_authority_across_project_revision_or_picker_epoch() {
        let old = target();
        let mut elsewhere = old.clone();
        elsewhere.editor.file = Some(PathBuf::from("different.kadrs"));
        assert!(elsewhere != old);
        elsewhere = old.clone();
        elsewhere.editor.rev += 1; // Branch Restore or Undo with identical clock/marker.
        assert!(elsewhere != old);
        elsewhere = old.clone();
        elsewhere.marker.sample += 1;
        assert!(elsewhere != old);
        elsewhere = old.clone();
        elsewhere.generation += 1; // Rechoose, including returning to the same entry.
        assert!(elsewhere != old);
        elsewhere = old.clone();
        elsewhere.selection = Some(Selection::Video(22));
        assert!(elsewhere != old);
    }

    #[test]
    fn cancel_retires_authority_but_leaves_the_render_slot_until_reply() {
        let previous = target();
        let preset = TransitionPreset::keyframed_mix();
        let draft = Planned {
            target: previous.clone(),
            applied: vec![],
            plan: BeatPhasePlan {
                marker: previous.marker,
                anchor: kadrs::transition_beat_phase::BeatPhaseAnchor {
                    frame: 9,
                    seam_frame: 2,
                    seam_frames: 12,
                    frame_sample: 18_000,
                    delta_samples: 1_400,
                },
                preset,
            },
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let (_tx, rx) = mpsc::channel();
        let mut state = BeatUi {
            generation: previous.generation,
            selected: Some(previous.marker),
            draft: Some(draft.clone()),
            job: Some(Job {
                draft,
                cancel: cancel.clone(),
                rx,
            }),
            ..Default::default()
        };
        state.retire();
        assert!(cancel.load(Ordering::Acquire));
        assert!(state.busy());
        assert!(state.draft.is_none() && state.selected.is_none() && state.ready.is_none());
        assert_ne!(state.generation, previous.generation);
    }

    #[test]
    fn escape_and_modal_close_win_over_any_beat_action_without_reordering_old_modes() {
        assert!(dismiss_action(true, false, false, true));
        assert!(dismiss_action(false, true, true, false));
        assert!(!dismiss_action(false, false, true, true));
        assert!(!dismiss_action(true, true, false, false));
    }

    #[test]
    fn beat_does_not_consume_a_pending_quick_name_or_unapplied_draft() {
        let preset = TransitionPreset::keyframed_mix();
        let mut draft = Draft {
            seam: 11,
            duration_ms: 500,
            original_transition: Some(Transition {
                after_id: 11,
                duration_ms: 500,
                kind: TransitionKind::Graph,
            }),
            original_preset: Some(preset.clone()),
            preset,
        };
        assert!(quick_draft_ready(Some(&draft), false));
        assert!(!quick_draft_ready(Some(&draft), true));
        draft.preset = TransitionPreset::sweep();
        assert!(!quick_draft_ready(Some(&draft), false));
        assert!(!quick_draft_ready(None, false));
    }

    #[test]
    fn entry_is_an_applied_direct_mix_affordance_not_a_global_tool() {
        let preset = TransitionPreset::keyframed_mix();
        let mut draft = Draft {
            seam: 11,
            duration_ms: 500,
            original_transition: Some(Transition {
                after_id: 11,
                duration_ms: 500,
                kind: TransitionKind::Graph,
            }),
            original_preset: Some(preset.clone()),
            preset,
        };
        assert!(visible(Some(&draft)));
        draft.original_preset = Some(TransitionPreset::sweep());
        assert!(!visible(Some(&draft)));
        assert!(!visible(None));
    }
}
