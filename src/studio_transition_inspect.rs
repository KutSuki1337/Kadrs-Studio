//! Read-only, stopped-frame inspection. This state never grants Apply authority.
use super::*;
use kadrs::transition_graph_review::{
    prepare_graph_node_inspection, validate_graph_node_inspection_scope, GraphNodeInspection,
};

const INTERVAL: Duration = Duration::from_millis(650);
const POLL: Duration = Duration::from_millis(125);

#[derive(Default)]
pub(super) struct InspectUi {
    generation: u64,
    job: Option<Job>,
    ready: Option<Ready>,
    notice: Option<(String, bool)>,
}

impl Drop for InspectUi {
    fn drop(&mut self) {
        self.discard();
    }
}

impl InspectUi {
    pub(super) fn busy(&self) -> bool {
        // A canceled worker retains the one slot until its reply is drained.
        self.job.is_some()
    }

    pub(super) fn active(&self) -> bool {
        self.ready.is_some() || self.busy()
    }

    pub(super) fn watching(&self) -> bool {
        self.ready.is_some()
            || self
                .job
                .as_ref()
                .is_some_and(|job| !job.cancel.load(Ordering::Acquire))
    }

    pub(super) fn discard(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Release);
        }
        self.ready = None;
        self.notice = None;
    }

    pub(super) fn retire_changed(&mut self, lang: Language) {
        if self.watching() {
            self.discard();
            self.say(
                lang.t(
                    "Выбор или граф изменились. Просмотрите кадр заново.",
                    "The selection or graph changed. Inspect the frame again.",
                ),
                false,
            );
        }
    }

    fn say(&mut self, text: impl Into<String>, error: bool) {
        self.notice = Some((text.into(), error));
    }
}

#[derive(Clone)]
struct Scope {
    stamp: TwinStamp,
    choice: Option<Selection>,
    node: NodeId,
    duration_ms: u64,
    // Serialized once on request and rechecked once on installation. This
    // distinguishes authored float bits even if UI PartialEq does not.
    draft_bytes: Vec<u8>,
}

impl Scope {
    fn matches(&self, app: &Studio) -> bool {
        let state = &app.transition17;
        state.open
            && state.view == LabView::Graph
            && !state.wires.active()
            && state.selected == Pick::Node(self.node)
            && self.stamp.matches(app)
            && self.choice == app.choice
            && app.transition_node_inspection_available()
            && state
                .draft
                .as_ref()
                .is_some_and(|draft| draft.duration_ms == self.duration_ms && draft.is_saved())
    }
}

struct Job {
    scope: Scope,
    generation: u64,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<GraphNodeInspection>>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

struct Ready {
    scope: Scope,
    checked: GraphNodeInspection,
    picture: CatalogFrame,
    checked_at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Inactive {
    SelectBlend,
    FinalOutput,
    Unsaved,
    Unsupported,
}

impl Inactive {
    fn label(self, lang: Language) -> &'static str {
        match self {
            Self::SelectBlend => lang.t(
                "Выберите промежуточный узел Blend. Источники и веса не показывают здесь кадр.",
                "Select an intermediate Blend. Sources and weights have no picture here.",
            ),
            Self::FinalOutput => lang.t(
                "Это конечный выход, а не промежуточный Blend. Он уже виден в Program.",
                "This is the final output, not an intermediate Blend. It is already shown in Program.",
            ),
            Self::Unsaved => lang.t(
                "Просмотр узла доступен только на уже применённом графе без черновых изменений.",
                "Inspect a node in an applied graph without draft changes.",
            ),
            Self::Unsupported => lang.t(
                "Для просмотра нужен статический граф без ручек, анимации и Hold A.",
                "Inspection requires a static graph with no published controls, animation or Hold A.",
            ),
        }
    }
}

fn selected_blend(draft: &Draft, pick: Pick) -> std::result::Result<NodeId, Inactive> {
    if !draft.is_saved() {
        return Err(Inactive::Unsaved);
    }
    if draft.has_hold() || draft.preset.animation.is_some() || !draft.preset.published.is_empty() {
        return Err(Inactive::Unsupported);
    }
    let Pick::Node(id) = pick else {
        return Err(Inactive::FinalOutput);
    };
    if draft.preset.graph.output.node == id {
        return Err(Inactive::FinalOutput);
    }
    draft
        .preset
        .graph
        .nodes
        .iter()
        .find(|node| node.id == id && matches!(node.kind, GraphNodeKind::Crossfade { .. }))
        .map(|node| node.id)
        .ok_or(Inactive::SelectBlend)
}

impl Studio {
    pub(super) fn transition_node_inspection_available(&self) -> bool {
        self.pending.is_none()
            && self.media_proof_switch.is_none()
            && !self.closing
            && !self.exiting
            && self.progress.is_none()
            && self.stream.is_none()
            && !self.autoplay
            && !self.recovery_blocks_editor()
            && !self.branch_busy()
            && !self.merge18.is_open()
            && !self.motion_stabilize.is_open()
    }

    fn node_inspection_scope(&self, node: NodeId) -> Result<Scope> {
        let state = &self.transition17;
        let lang = state.lang;
        anyhow::ensure!(
            state.open
                && state.view == LabView::Graph
                && self.transition_node_inspection_available()
                && !state.wires.active(),
            "{}",
            lang.t(
                "Сначала завершите текущую работу или выбор связи.",
                "Finish the current operation or port selection first."
            )
        );
        let draft = state.draft.as_ref().context("No transition graph")?;
        let picked = selected_blend(draft, state.selected)
            .map_err(|why| anyhow::anyhow!("{}", why.label(lang)))?;
        anyhow::ensure!(picked == node, "The selected node changed");
        let seam = draft.seam;
        validate_graph_node_inspection_scope(&self.cut, seam, draft.duration_ms, node)?;
        let saved = self
            .cut
            .transition_graph(seam)
            .context("No applied transition graph")?;
        let draft_bytes = serde_json::to_vec(&draft.preset)?;
        anyhow::ensure!(
            serde_json::to_vec(saved)? == draft_bytes,
            "{}",
            Inactive::Unsaved.label(lang)
        );
        Ok(Scope {
            stamp: TwinStamp::of(self, seam),
            choice: self.choice,
            node,
            duration_ms: draft.duration_ms,
            draft_bytes,
        })
    }

    pub(super) fn start_transition_node_inspection(&mut self, ctx: &egui::Context, node: NodeId) {
        if self.transition17.motion_preview_busy() {
            return;
        }
        let lang = self.transition17.lang;
        let result = self
            .node_inspection_scope(node)
            .and_then(|scope| Ok((scope, self.tools()?)));
        self.transition17.inspect.discard();
        let (scope, tools) = match result {
            Ok(value) => value,
            Err(error) => {
                self.transition17.inspect.say(
                    format!(
                        "{}: {error:#}",
                        lang.t("Кадр узла недоступен", "Node frame unavailable",)
                    ),
                    true,
                );
                return;
            }
        };
        let before = self.cut.clone();
        let seam = scope.stamp.seam;
        let duration = scope.duration_ms;
        let generation = self.transition17.inspect.generation;
        let gate = self.render_gate.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = cancel.clone();
        let wake = ctx.clone();
        let (tx, rx) = mpsc::channel();
        match thread::Builder::new()
            .name("kadrs-transition-node-inspect".into())
            .spawn(move || {
                let result = (|| {
                    let _guard = twin_gate(&gate, &token)?;
                    prepare_graph_node_inspection(&tools, &before, seam, duration, node, &token)
                })();
                let _ = tx.send(result);
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.transition17.inspect.job = Some(Job {
                    scope,
                    generation,
                    cancel,
                    rx,
                });
                ctx.request_repaint_after(POLL);
            }
            Err(error) => self.transition17.inspect.say(
                format!(
                    "{}: {error}",
                    lang.t(
                        "Не удалось запустить просмотр узла",
                        "Could not start node inspection",
                    )
                ),
                true,
            ),
        }
    }

    pub(super) fn dismiss_transition_node_inspection(&mut self) {
        let lang = self.transition17.lang;
        let inspecting = self.transition17.inspect.busy();
        self.transition17.inspect.discard();
        if inspecting {
            self.transition17.inspect.say(
                lang.t(
                    "Просмотр отменён. Монтаж не изменён.",
                    "Inspection cancelled. The edit is unchanged.",
                ),
                false,
            );
        }
    }

    pub(super) fn tick_transition_node_inspection(&mut self, ctx: &egui::Context) {
        let lang = self.transition17.lang;
        let state = &self.transition17.inspect;
        let stale = state
            .ready
            .as_ref()
            .is_some_and(|ready| !ready.scope.matches(self))
            || state
                .job
                .as_ref()
                .is_some_and(|job| !job.cancel.load(Ordering::Acquire) && !job.scope.matches(self));
        if stale {
            self.transition17.inspect.retire_changed(lang);
        }
        match self
            .transition17
            .inspect
            .job
            .as_ref()
            .map(|job| job.rx.try_recv())
        {
            Some(Err(mpsc::TryRecvError::Empty)) => ctx.request_repaint_after(POLL),
            Some(reply) => {
                let job = self
                    .transition17
                    .inspect
                    .job
                    .take()
                    .expect("polled node worker");
                if job.generation == self.transition17.inspect.generation
                    && !job.cancel.load(Ordering::Acquire)
                    && job.scope.matches(self)
                {
                    let result = reply
                        .unwrap_or_else(|_| {
                            Err(anyhow::anyhow!("Node inspection stopped without a frame"))
                        })
                        .and_then(|checked| {
                            let scope = &job.scope;
                            let draft =
                                self.transition17.draft.as_ref().context("No graph draft")?;
                            anyhow::ensure!(
                                serde_json::to_vec(&draft.preset)? == scope.draft_bytes,
                                "{}",
                                Inactive::Unsaved.label(lang)
                            );
                            checked.revalidate_for(
                                &self.cut,
                                scope.stamp.seam,
                                scope.duration_ms,
                                scope.node,
                            )?;
                            let frame = checked.frame();
                            anyhow::ensure!(
                                (frame.width, frame.height, frame.fps)
                                    == (
                                        self.cut.base.width,
                                        self.cut.base.height,
                                        self.cut.base.fps
                                    ),
                                "The inspected frame does not match the project raster"
                            );
                            let picture = catalog_textures(ctx, frame)?;
                            Ok((checked, picture))
                        });
                    match result {
                        Ok((checked, picture)) => {
                            // Worker drop still signals cancellation; the installed proof
                            // owns its independent bounded source witnesses and stills.
                            let scope = job.scope.clone();
                            self.transition17.inspect.ready = Some(Ready {
                                scope,
                                checked,
                                picture,
                                checked_at: Instant::now(),
                            });
                        }
                        Err(error) => self.transition17.inspect.say(
                            format!(
                                "{}: {error:#}",
                                lang.t("Кадр узла не готов", "Node frame not ready",)
                            ),
                            true,
                        ),
                    }
                }
                ctx.request_repaint();
            }
            None => {}
        }
        if let Some(ready) = self.transition17.inspect.ready.as_mut() {
            let elapsed = ready.checked_at.elapsed();
            if elapsed >= INTERVAL {
                ready.checked_at = Instant::now();
                if let Err(error) = ready.checked.revalidate_sources() {
                    let inspect = &mut self.transition17.inspect;
                    inspect.discard();
                    inspect.say(
                        format!(
                            "{}: {error:#}",
                            lang.t(
                                "Исходник изменился. Просмотрите кадр заново",
                                "An original changed. Inspect the frame again",
                            )
                        ),
                        true,
                    );
                    return;
                }
            }
            ctx.request_repaint_after(INTERVAL.saturating_sub(ready.checked_at.elapsed()));
        }
    }
}

pub(super) fn panel(
    ui: &mut egui::Ui,
    inspect: &InspectUi,
    draft: &Draft,
    pick: Pick,
    available: bool,
    lang: Language,
    action: &mut Option<Action>,
) {
    let selected = selected_blend(draft, pick);
    let disabled = if let Err(why) = selected {
        Some(why.label(lang))
    } else if !available || inspect.busy() {
        Some(lang.t(
            "Дождитесь завершения текущей работы.",
            "Wait for the current operation to finish.",
        ))
    } else {
        None
    };
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        let button = egui::Button::new(lang.t("Просмотреть кадр узла", "Inspect node frame"));
        if ui
            .add_enabled(disabled.is_none(), button)
            .on_hover_text(lang.t(
                "Кадр выбранного Blend рядом с тем же кадром Program. Монтаж не меняется.",
                "The selected Blend beside the same Program frame. The edit stays unchanged.",
            ))
            .on_disabled_hover_text(disabled.unwrap_or_default())
            .clicked()
        {
            if let Ok(node) = selected {
                *action = Some(Action::InspectNode(node));
            }
        }
        if let Ok(node) = selected {
            ui.weak(format!("Blend #{}", node.0));
        }
        if let Some(job) = &inspect.job {
            ui.spinner();
            if job.cancel.load(Ordering::Acquire) {
                ui.weak(lang.t("Останавливаем…", "Stopping…"));
            } else {
                ui.weak(lang.t("Готовим два точных кадра…", "Rendering two exact frames…"));
                if ui
                    .button(lang.t("Отменить просмотр", "Cancel inspection"))
                    .clicked()
                {
                    *action = Some(Action::DismissNodeInspection);
                }
            }
        } else if inspect.ready.is_some()
            && ui.button(lang.t("Скрыть кадры", "Hide stills")).clicked()
        {
            *action = Some(Action::DismissNodeInspection);
        }
    });
    if let Some((notice, error)) = &inspect.notice {
        ui.label(
            Rich::new(notice)
                .small()
                .color(if *error { C::LIGHT_RED } else { MUTE }),
        );
    }
    if let Some(ready) = &inspect.ready {
        let picture = &ready.picture;
        ui.label(
            Rich::new(format!(
                "{} #{} · {} fps",
                lang.t("Кадр Program", "Program frame"),
                picture.frame,
                picture.fps
            ))
            .strong()
            .monospace(),
        );
        let node = format!("{} #{} · Blend", lang.t("Узел", "Node"), ready.scope.node.0);
        let captions = [
            lang.t("Program (сохранённый граф)", "Program (saved graph)"),
            &node,
        ];
        super::transition_still_tiles(ui, picture, captions);
        ui.weak(lang.t(
            "Только просмотр. Один физический кадр, без воспроизведения звука и без изменений в проекте.",
            "Inspection only. The same physical frame, with no audio playback or changes to the project.",
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_selected_internal_blend_of_a_clean_saved_graph_is_an_entry() {
        let mut preset = TransitionPreset::weight_combine(WeightCombineOp::Min);
        assert_eq!(preset.graph.output.node, NodeId(4));
        assert!(preset.published.is_empty());
        preset.graph.nodes.push(GraphNode {
            id: NodeId(8),
            kind: GraphNodeKind::Crossfade {
                a: PortRef::rgba(NodeId(4)),
                b: PortRef::rgba(NodeId(2)),
                weight: PortRef::weight(NodeId(3)),
            },
        });
        preset.graph.output = PortRef::rgba(NodeId(8));
        preset.validate().unwrap();
        let mut draft = Draft {
            seam: 11,
            duration_ms: 500,
            original_transition: Some(Transition {
                after_id: 11,
                kind: TransitionKind::Graph,
                duration_ms: 500,
            }),
            original_preset: Some(preset.clone()),
            preset,
        };
        assert_eq!(selected_blend(&draft, Pick::Node(NodeId(4))), Ok(NodeId(4)));
        assert_eq!(
            selected_blend(&draft, Pick::Node(NodeId(8))),
            Err(Inactive::FinalOutput)
        );
        assert_eq!(
            selected_blend(&draft, Pick::Node(NodeId(7))),
            Err(Inactive::SelectBlend)
        );
        assert_eq!(
            selected_blend(&draft, Pick::Output),
            Err(Inactive::FinalOutput)
        );
        draft.duration_ms += 1;
        assert_eq!(
            selected_blend(&draft, Pick::Node(NodeId(4))),
            Err(Inactive::Unsaved)
        );
    }

    #[test]
    fn ready_guard_keeps_canceled_job_in_its_slot_and_retires_epoch() {
        let mut ui = InspectUi::default();
        let (_tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        ui.job = Some(Job {
            scope: Scope {
                stamp: TwinStamp {
                    rev: 1,
                    file: None,
                    seam: 11,
                },
                choice: None,
                node: NodeId(4),
                duration_ms: 500,
                draft_bytes: Vec::new(),
            },
            generation: ui.generation,
            cancel: cancel.clone(),
            rx,
        });
        assert!(ui.watching() && ui.busy());
        ui.retire_changed(Language::Ru);
        assert!(ui.busy() && !ui.watching() && cancel.load(Ordering::Acquire));
        assert_ne!(ui.generation, ui.job.as_ref().unwrap().generation);
        let canceled = ui.generation;
        ui.retire_changed(Language::Ru);
        assert_eq!(ui.generation, canceled);
    }
}
