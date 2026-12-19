//! Typed, click-only canvas wiring. All visible changes are detached until a
//! real, source-bound graph review is explicitly applied.
use super::*;
use kadrs::{
    transition_graph_review::{
        prepare_graph_topology_review, validate_graph_topology_authoring_scope,
        validate_graph_topology_review_scope, GraphTopologyReview,
    },
    transition_graph_wire::{connect_wire, reachable_topology_differs, WireTarget},
};
use std::sync::TryLockError;

const POLL: Duration = Duration::from_millis(100);
const LIVE_CHECK: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) struct WireUi {
    armed: Option<PortRef>,
    last: Option<(WireTarget, PortRef)>,
    engaged: bool,
    block_pending: bool,
    serial: u64,
    job: Option<Worker>,
    review: Option<Review>,
    message: Option<(String, bool)>,
}

impl Drop for WireUi {
    fn drop(&mut self) {
        self.retire_review();
    }
}

impl WireUi {
    pub(super) fn engaged(&self) -> bool {
        self.engaged
    }

    pub(super) fn block_pending(&self) -> bool {
        self.block_pending
    }

    pub(super) fn busy(&self) -> bool {
        self.job.is_some()
    }

    pub(super) fn active(&self) -> bool {
        self.engaged || self.armed.is_some() || self.busy()
    }

    pub(super) fn has_arm(&self) -> bool {
        self.armed.is_some()
    }

    pub(super) fn cancel_arm(&mut self, lang: Language) {
        if self.armed.take().is_some() {
            self.say(
                lang.t("Выбор порта отменён.", "Port selection cancelled."),
                false,
            );
        }
    }

    pub(super) fn discard(&mut self) {
        self.retire_review();
        self.armed = None;
        self.last = None;
        self.engaged = false;
        self.block_pending = false;
        self.message = None;
    }

    pub(super) fn stage_block_program(&mut self, root: NodeId, lang: Language) {
        self.retire_review();
        self.engaged = true;
        self.block_pending = true;
        self.last = Some((WireTarget::Output, PortRef::rgba(root)));
        self.say(
            format!(
                "{} #{}. {}",
                lang.t("Независимая копия в черновике:", "Independent draft copy:"),
                root.0,
                lang.t("Монтаж пока не изменён.", "The edit has not changed."),
            ),
            false,
        );
    }

    fn retire_review(&mut self) {
        self.serial = self.serial.wrapping_add(1);
        if let Some(worker) = &self.job {
            worker.cancel.store(true, Ordering::Release);
        }
        self.review = None;
    }

    pub(super) fn edited(&mut self, lang: Language) {
        let had_review = self.review.is_some()
            || self
                .job
                .as_ref()
                .is_some_and(|job| !job.cancel.load(Ordering::Acquire));
        self.retire_review();
        self.armed = None;
        if had_review {
            self.say(
                lang.t(
                    "Черновик изменился. Проверьте связи заново.",
                    "The draft changed. Review the wires again.",
                ),
                false,
            );
        }
    }

    fn say(&mut self, text: impl Into<String>, error: bool) {
        self.message = Some((text.into(), error));
    }

    pub(super) fn paint_state(&self) -> WirePaint {
        WirePaint {
            armed: self.armed,
            last: self.last,
        }
    }

    pub(super) fn canvas_click(
        &mut self,
        clicked: CanvasEvent,
        preset: &mut TransitionPreset,
        selected: &mut Pick,
        lang: Language,
    ) {
        match clicked {
            CanvasEvent::Source(source) => {
                if self.armed == Some(source) {
                    self.cancel_arm(lang);
                    return;
                }
                // Starting a new port gesture retires an earlier proof even
                // if Escape later cancels the gesture without changing bytes.
                self.retire_review();
                self.armed = Some(source);
                self.message = None;
                *selected = Pick::Node(source.node);
            }
            CanvasEvent::Target(target) => {
                let Some(source) = self.armed else {
                    self.say(
                        lang.t(
                            "Сначала нажмите выход справа на нужном узле.",
                            "Click an output on the right of a source node first.",
                        ),
                        false,
                    );
                    return;
                };
                if source.port != target.port() {
                    self.say(
                        format!(
                            "{}: {} / {}. {}",
                            lang.t("Несовместимые типы", "Incompatible port types"),
                            port_name(source.port, lang),
                            port_name(target.port(), lang),
                            lang.t("Старая связь сохранена.", "The existing wire is unchanged."),
                        ),
                        true,
                    );
                    return;
                }
                match connect_wire(preset, target, source) {
                    Ok(true) => {
                        self.retire_review();
                        self.engaged = true;
                        self.last = Some((target, source));
                        self.armed = None;
                        *selected = target_pick(target);
                        self.say(
                            format!(
                                "{}: #{} {}. {}",
                                lang.t("Связь в черновике", "Draft wire"),
                                source.node.0,
                                target_label(target, lang),
                                lang.t("Монтаж пока не изменён.", "The edit has not changed."),
                            ),
                            false,
                        );
                    }
                    Ok(false) => self.say(
                        lang.t(
                            "Эти порты уже связаны. Черновик не изменён.",
                            "These ports are already connected. The draft is unchanged.",
                        ),
                        false,
                    ),
                    Err(error) => self.say(
                        format!(
                            "{}: {error:#}. {}",
                            lang.t("Связь отклонена", "Wire rejected"),
                            lang.t("Старая связь сохранена.", "The existing wire is unchanged."),
                        ),
                        true,
                    ),
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct WirePaint {
    armed: Option<PortRef>,
    last: Option<(WireTarget, PortRef)>,
}

impl WirePaint {
    pub(super) fn highlights(self, source: PortRef, target: WireTarget) -> bool {
        self.last == Some((target, source))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CanvasEvent {
    Source(PortRef),
    Target(WireTarget),
}

pub(super) fn node_ports(node: &GraphNode) -> &'static [fn(NodeId) -> WireTarget] {
    use WireTarget::*;
    match node.kind {
        GraphNodeKind::Reveal { .. } => &[RevealProgress],
        GraphNodeKind::WeightCombine { .. } => &[CombineA, CombineB],
        GraphNodeKind::Crossfade { .. } => &[BlendA, BlendB, BlendWeight],
        _ => &[],
    }
}

fn target_pick(target: WireTarget) -> Pick {
    use WireTarget::*;
    match target {
        Output => Pick::Output,
        RevealProgress(id) | CombineA(id) | CombineB(id) | BlendA(id) | BlendB(id)
        | BlendWeight(id) => Pick::Node(id),
    }
}

fn target_label(target: WireTarget, lang: Language) -> String {
    use WireTarget::*;
    let (id, name) = match target {
        Output => return lang.t("выход Program", "Program sink").into(),
        RevealProgress(id) => (id, lang.t("ход раскрытия", "reveal progress")),
        CombineA(id) => (id, lang.t("маска 1", "mask 1")),
        CombineB(id) => (id, lang.t("маска 2", "mask 2")),
        BlendA(id) => (id, lang.t("вход A", "input A")),
        BlendB(id) => (id, lang.t("вход B", "input B")),
        BlendWeight(id) => (id, lang.t("вес смешивания", "blend weight")),
    };
    format!("#{} {name}", id.0)
}

pub(super) fn draw_canvas_ports(
    ui: &mut egui::Ui,
    p: &egui::Painter,
    graph: &TransitionGraph,
    tiles: &BTreeMap<NodeId, (usize, usize)>,
    tile: &impl Fn(usize, usize) -> Rect,
    output: Rect,
    lang: Language,
    paint: WirePaint,
) -> Option<CanvasEvent> {
    let mut clicked = None;
    let mut port = |center: egui::Pos2,
                    event: CanvasEvent,
                    typ: OutputPort,
                    hot: bool,
                    compatible: bool,
                    hint: String| {
        let hit = Rect::from_center_size(center, egui::vec2(16.0, 14.0)).intersect(ui.clip_rect());
        if !hit.is_positive() || !ui.clip_rect().contains(center) {
            return;
        }
        let id = match event {
            CanvasEvent::Source(source) => ui.id().with(("wire-source", source.node.0)),
            CanvasEvent::Target(target) => ui.id().with(("wire-target", target)),
        };
        let response = ui
            .interact(hit, id, Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(hint);
        if response.clicked() {
            clicked = Some(event);
        }
        let tint = port_color(typ);
        let ring = if hot {
            C::WHITE
        } else if response.hovered() && !compatible {
            C::LIGHT_RED
        } else if compatible || response.hovered() {
            tint
        } else {
            design::LINE
        };
        p.circle_filled(center, 5.2, design::MONITOR);
        p.circle_stroke(
            center,
            5.2,
            Stroke::new(if hot { 2.25_f32 } else { 1.3_f32 }, ring),
        );
        p.circle_filled(center, if hot { 3.2 } else { 2.8 }, tint);
    };
    for node in &graph.nodes {
        let Some(&(x, y)) = tiles.get(&node.id) else {
            continue;
        };
        let rect = tile(x, y);
        let source = PortRef {
            node: node.id,
            port: node.kind.output_port(),
        };
        port(
            egui::pos2(rect.right(), rect.center().y),
            CanvasEvent::Source(source),
            source.port,
            paint.armed == Some(source),
            true,
            format!(
                "{} · #{} / {}\n{}",
                lang.t("Выход", "Output"),
                node.id.0,
                port_name(source.port, lang),
                lang.t(
                    "Нажмите, затем выберите вход.",
                    "Click, then choose an input."
                )
            ),
        );
        let ports = node_ports(node);
        for (i, make) in ports.iter().enumerate() {
            let target = make(node.id);
            let hot = paint.last.is_some_and(|(last, source)| {
                last == target && target.current(graph) == Some(source)
            });
            port(
                egui::pos2(
                    rect.left(),
                    rect.top() + NODE_H * (i + 1) as f32 / (ports.len() + 1) as f32,
                ),
                CanvasEvent::Target(target),
                target.port(),
                hot,
                paint
                    .armed
                    .is_some_and(|source| source.port == target.port()),
                format!(
                    "{} / {}",
                    target_label(target, lang),
                    port_name(target.port(), lang)
                ),
            );
        }
    }
    let sink = WireTarget::Output;
    port(
        egui::pos2(output.left(), output.center().y),
        CanvasEvent::Target(sink),
        sink.port(),
        paint
            .last
            .is_some_and(|(last, source)| last == sink && source == graph.output),
        paint.armed.is_some_and(|source| source.port == sink.port()),
        lang.t("Выход Program · вход RGBA", "Program sink · RGBA input")
            .into(),
    );
    clicked
}

pub(super) struct WireGate {
    issue: Option<String>,
    other_worker: bool,
}

impl WireGate {
    pub(super) fn canvas_allowed(&self) -> bool {
        self.issue.is_none() && !self.other_worker
    }
}

#[derive(Clone, PartialEq)]
struct Scope {
    stamp: TwinStamp,
    choice: Option<Selection>,
    duration_ms: u64,
    preset: TransitionPreset,
}

impl Scope {
    fn matches(&self, app: &Studio) -> bool {
        app.transition17.open
            && app.transition17.view == LabView::Graph
            && app.transition17.wires.engaged()
            && self.stamp.matches(app)
            && self.choice == app.choice
            && app.transition17.draft.as_ref().is_some_and(|draft| {
                draft.duration_ms == self.duration_ms && draft.preset == self.preset
            })
    }
}

struct Worker {
    scope: Scope,
    serial: u64,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<GraphTopologyReview>>,
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

struct Review {
    scope: Scope,
    serial: u64,
    checked: GraphTopologyReview,
    picture: CatalogFrame,
    checked_at: Instant,
}

fn available(app: &Studio) -> bool {
    app.pending.is_none()
        && app.media_proof_switch.is_none()
        && !app.closing
        && !app.exiting
        && app.progress.is_none()
        && app.stream.is_none()
        && !app.autoplay
        && !app.recovery_blocks_editor()
        && !app.branch_busy()
}

impl Studio {
    pub(super) fn transition_wire_gate(&self) -> WireGate {
        let state = &self.transition17;
        let lang = state.lang;
        let status = (|| {
            let draft = state.draft.as_ref().context(lang.t(
                "Выберите уже применённый стык со статическим графом.",
                "Select a seam with an already applied static graph.",
            ))?;
            anyhow::ensure!(
                self.cut
                    .transitions
                    .iter()
                    .find(|t| t.after_id == draft.seam)
                    == draft.original_transition.as_ref()
                    && self.cut.transition_graph(draft.seam) == draft.original_preset.as_ref(),
                "{}",
                lang.t(
                    "Монтаж стыка изменился; откройте его заново.",
                    "The seam changed; reopen it."
                )
            );
            anyhow::ensure!(
                draft.preset.animation.is_none() && !draft.has_hold(),
                "{}",
                lang.t(
                    "Связи на холсте доступны только без анимации и Hold A.",
                    "Canvas wiring requires no animation or Hold A."
                )
            );
            validate_graph_topology_authoring_scope(&self.cut, draft.seam, draft.duration_ms)
        })();
        WireGate {
            issue: status.err().map(|error| {
                let reason = format!("{error:#}");
                match lang {
                    Language::Ru => reason,
                    Language::En => format!("Use one saved static two-clip V1 graph with its original overlap: {reason}"),
                }
            }),
            other_worker: state.quick.job.is_some()
                || state.twin.job.is_some() || state.catalog.job.is_some() || state.hold.job.is_some()
                || !available(self),
        }
    }

    fn transition_wire_scope(&self) -> Result<Scope> {
        let state = &self.transition17;
        let lang = state.lang;
        anyhow::ensure!(
            state.open
                && state.view == LabView::Graph
                && state.wires.engaged()
                && !state.wires.has_arm(),
            "{}",
            lang.t(
                "Нужен черновик связей без незавершённого выбора порта.",
                "Finish choosing port endpoints before reviewing this draft."
            )
        );
        let gate = self.transition_wire_gate();
        if let Some(issue) = gate.issue {
            bail!("{issue}");
        }
        anyhow::ensure!(
            !gate.other_worker,
            "{}",
            lang.t(
                "Дождитесь завершения текущей работы.",
                "Wait for the current operation to finish."
            )
        );
        let draft = state.draft.as_ref().context("Missing graph draft")?;
        validate_graph_topology_review_scope(
            &self.cut,
            draft.seam,
            draft.duration_ms,
            &draft.preset,
        )?;
        Ok(Scope {
            stamp: TwinStamp::of(self, draft.seam),
            choice: self.choice,
            duration_ms: draft.duration_ms,
            preset: draft.preset.clone(),
        })
    }

    pub(super) fn start_transition_wire_review(&mut self, ctx: &egui::Context) {
        if self.transition17.motion_preview_busy() {
            return;
        }
        let lang = self.transition17.lang;
        let scope = match self
            .transition_wire_scope()
            .and_then(|s| Ok((s, self.tools()?)))
        {
            Ok(scope) => scope,
            Err(error) => {
                self.transition17.wires.say(format!("{error:#}"), true);
                return;
            }
        };
        let (scope, tools) = scope;
        self.transition17.wires.retire_review();
        self.transition17.wires.message = None;
        let serial = self.transition17.wires.serial;
        if let Some(token) = &self.draft_cancel {
            token.store(true, Ordering::Release);
        }
        let before = self.cut.clone();
        let gate = self.render_gate.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = cancel.clone();
        let saved_scope = scope.clone();
        let wake = ctx.clone();
        let (tx, rx) = mpsc::channel();
        match thread::Builder::new()
            .name("kadrs-transition-wires-ab".into())
            .spawn(move || {
                let result = (|| {
                    let _guard = review_gate(&gate, &token)?;
                    prepare_graph_topology_review(
                        &tools,
                        &before,
                        saved_scope.stamp.seam,
                        saved_scope.duration_ms,
                        &saved_scope.preset,
                        &token,
                    )
                })();
                let _ = tx.send(result);
                wake.request_repaint();
            }) {
            Ok(_) => {
                self.transition17.wires.job = Some(Worker {
                    scope,
                    serial,
                    cancel,
                    rx,
                });
                ctx.request_repaint_after(POLL);
            }
            Err(error) => self.transition17.wires.say(
                format!(
                    "{}: {error}",
                    lang.t("Проверка не запущена", "Could not start the review")
                ),
                true,
            ),
        }
    }

    pub(super) fn cancel_transition_wire_review(&mut self) {
        let lang = self.transition17.lang;
        let wires = &mut self.transition17.wires;
        wires.retire_review();
        wires.say(
            lang.t(
                "Проверка отменена. Монтаж не изменён.",
                "Review cancelled. The edit is unchanged.",
            ),
            false,
        );
    }

    pub(super) fn tick_transition_wire_review(&mut self, ctx: &egui::Context) {
        let lang = self.transition17.lang;
        let wires = &self.transition17.wires;
        let stale = wires
            .review
            .as_ref()
            .is_some_and(|r| !r.scope.matches(self) || !available(self))
            || wires.job.as_ref().is_some_and(|j| {
                !j.cancel.load(Ordering::Acquire) && (!j.scope.matches(self) || !available(self))
            });
        if stale {
            let wires = &mut self.transition17.wires;
            wires.retire_review();
            wires.say(
                lang.t(
                    "Стык или проект изменился. Снова проверьте связи.",
                    "The seam or project changed. Review the wires again.",
                ),
                true,
            );
        }
        let result = self
            .transition17
            .wires
            .job
            .as_ref()
            .map(|job| job.rx.try_recv());
        match result {
            Some(Err(mpsc::TryRecvError::Empty)) => ctx.request_repaint_after(POLL),
            Some(result) => {
                let worker = self
                    .transition17
                    .wires
                    .job
                    .take()
                    .expect("polled wire worker");
                if !worker.cancel.load(Ordering::Acquire)
                    && worker.scope.matches(self)
                    && available(self)
                    && worker.serial == self.transition17.wires.serial
                {
                    let result = result
                        .unwrap_or_else(|_| {
                            Err(anyhow::anyhow!(
                                "{}",
                                lang.t("Проверка прервана.", "The review was interrupted.")
                            ))
                        })
                        .and_then(|checked| {
                            checked.revalidate_for(
                                &self.cut,
                                worker.scope.stamp.seam,
                                worker.scope.duration_ms,
                                &worker.scope.preset,
                            )?;
                            anyhow::ensure!(
                                (checked.frame.width, checked.frame.height, checked.frame.fps)
                                    == (
                                        self.cut.base.width,
                                        self.cut.base.height,
                                        self.cut.base.fps
                                    ),
                                "{}",
                                lang.t(
                                    "Кадр A/B не совпал с холстом проекта.",
                                    "The A/B frame does not match the project raster."
                                )
                            );
                            let picture = catalog_textures(ctx, &checked.frame)?;
                            Ok(Review {
                                scope: worker.scope.clone(),
                                serial: worker.serial,
                                checked,
                                picture,
                                checked_at: Instant::now(),
                            })
                        });
                    match result {
                        Ok(ready) => self.transition17.wires.review = Some(ready),
                        Err(error) => self.transition17.wires.say(
                            format!(
                                "{}: {error:#}",
                                lang.t("A/B связей не готов", "Wire A/B not ready")
                            ),
                            true,
                        ),
                    }
                }
            }
            None => {}
        }
        if let Some(review) = self.transition17.wires.review.as_mut() {
            if review.checked_at.elapsed() >= LIVE_CHECK {
                review.checked_at = Instant::now();
                let result = review.checked.revalidate_for(
                    &self.cut,
                    review.scope.stamp.seam,
                    review.scope.duration_ms,
                    &review.scope.preset,
                );
                if let Err(error) = result {
                    let wires = &mut self.transition17.wires;
                    wires.retire_review();
                    wires.say(
                        format!(
                            "{}: {error:#}",
                            lang.t("Проверка устарела", "Review is stale")
                        ),
                        true,
                    );
                    return;
                }
            }
            ctx.request_repaint_after(LIVE_CHECK);
        }
    }

    pub(super) fn apply_transition_wire_review(&mut self, ctx: &egui::Context) {
        let lang = self.transition17.lang;
        let result = (|| {
            anyhow::ensure!(
                !self.transition17.motion_preview_busy() && available(self),
                "{}",
                lang.t(
                    "Дождитесь завершения проверки.",
                    "Wait until the review finishes."
                )
            );
            let exact = self.transition_wire_scope()?;
            let reviewed = self.transition17.wires.review.take().context(lang.t(
                "Сначала проверьте эти связи в A/B.",
                "Review these exact wires in A/B first.",
            ))?;
            anyhow::ensure!(
                reviewed.serial == self.transition17.wires.serial
                    && reviewed.scope == exact
                    && exact.matches(self),
                "{}",
                lang.t(
                    "Черновик изменился; проверьте заново.",
                    "The draft changed; review it again."
                )
            );
            let id = exact.stamp.seam;
            reviewed
                .checked
                .revalidate_for(&self.cut, id, exact.duration_ms, &exact.preset)?;
            anyhow::ensure!(
                self.mutate(|timeline| timeline.set_transition_graph(
                    id,
                    exact.duration_ms,
                    exact.preset
                ))
                .is_some(),
                "{}",
                self.note.0
            );
            Ok(id)
        })();
        let id = match result {
            Ok(id) => id,
            Err(error) => {
                self.transition17.wires.retire_review();
                self.transition17.wires.say(format!("{error:#}"), true);
                return;
            }
        };
        if let Some(seam) = seam_list(&self.cut)
            .into_iter()
            .find(|target| target.after == id)
        {
            self.transition_lab_pick(&seam);
        } else {
            self.transition17.wires.discard();
        }
        self.sync_edit();
        let text = lang.t(
            "Проверенный граф применён. Перекрытие и звук не изменены. Отмена: Ctrl+Z после закрытия.",
            "Reviewed graph applied. Overlap and audio were not changed. Undo: Ctrl+Z after closing.",
        );
        self.transition17.status(text, false);
        self.note(text);
        ctx.request_repaint();
    }
}

fn review_gate<'a>(
    gate: &'a Mutex<()>,
    cancel: &AtomicBool,
) -> Result<std::sync::MutexGuard<'a, ()>> {
    loop {
        anyhow::ensure!(!cancel.load(Ordering::Acquire), "Graph review cancelled");
        match gate.try_lock() {
            Ok(held) => return Ok(held),
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(12)),
            Err(TryLockError::Poisoned(_)) => bail!("Shared renderer unavailable"),
        }
    }
}

pub(super) fn wire_banner(ui: &mut egui::Ui, wires: &WireUi, gate: &WireGate, lang: Language) {
    if let Some((notice, error)) = &wires.message {
        let response = ui.label(Rich::new(notice).small().color(if *error {
            C::LIGHT_RED
        } else {
            design::MINT
        }));
        if let Some(source) = wires.armed {
            response.on_hover_text(format!(
                "{} #{} / {}. {}",
                lang.t("Выбран выход", "Armed output"),
                source.node.0,
                port_name(source.port, lang),
                lang.t("Esc отменяет выбор.", "Esc cancels the selection."),
            ));
        }
    } else if let Some(source) = wires.armed {
        ui.label(
            Rich::new(format!(
                "{} #{} / {}. {}",
                lang.t("Выбран выход", "Armed output"),
                source.node.0,
                port_name(source.port, lang),
                lang.t(
                    "Выберите вход, Esc отменяет выбор.",
                    "Choose an input, Esc cancels the selection."
                )
            ))
            .small()
            .color(design::MINT),
        );
    } else if let Some(issue) = &gate.issue {
        ui.label(
            Rich::new(lang.t(
                "Связи на холсте недоступны; обычный редактор работает.",
                "Canvas wiring unavailable; the ordinary editor still works.",
            ))
            .small()
            .color(MUTE),
        )
        .on_hover_text(issue);
    } else {
        ui.weak(lang.t(
            "Нажмите выход справа от узла, затем вход слева или вход Program.",
            "Click a right-hand output, then a left-hand input or the Program sink.",
        ));
    }
}

pub(super) fn wire_review_panel(
    ui: &mut egui::Ui,
    wires: &WireUi,
    gate: &WireGate,
    lang: Language,
) {
    if wires.engaged {
        ui.separator();
        ui.label(
            Rich::new(if wires.block_pending {
                lang.t("Копия блока в черновике", "Block copy in draft")
            } else {
                lang.t("Связи черновика", "Draft wires")
            })
            .strong(),
        );
        ui.weak(lang.t(
            "Просмотрите текущий и новый граф на одном физическом кадре перед применением.",
            "Review the current and new graph on the same physical frame before applying.",
        ));
        if let Some(issue) = &gate.issue {
            ui.label(Rich::new(issue).small().color(C::LIGHT_RED));
        }
    }
    if let Some(job) = &wires.job {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.weak(if job.cancel.load(Ordering::Acquire) {
                lang.t("Останавливаем проверку…", "Stopping the review…")
            } else {
                lang.t(
                    "Проверяем оригиналы и готовим A/B связей…",
                    "Verifying originals and rendering wire A/B…",
                )
            });
        });
    }
    if let Some(review) = &wires.review {
        transition_ab_picture(
            ui,
            &review.picture,
            lang,
            if wires.block_pending {
                lang.t("После: граф с копией блока", "After: graph with block copy")
            } else {
                lang.t("После: черновик связей", "After: wire draft")
            },
        );
    }
}

pub(super) fn wire_buttons(
    ui: &mut egui::Ui,
    wires: &WireUi,
    gate: &WireGate,
    draft: Option<&Draft>,
    lang: Language,
    action: &mut Option<Action>,
) {
    let draft_changed = draft.is_some_and(|draft| {
        draft
            .original_preset
            .as_ref()
            .is_some_and(|old| reachable_topology_differs(&old.graph, &draft.preset.graph))
    });
    let ready_for_review =
        gate.canvas_allowed() && !wires.busy() && draft_changed && !wires.has_arm();
    let ready_for_apply = ready_for_review
        && wires
            .review
            .as_ref()
            .is_some_and(|r| r.serial == wires.serial);
    if ui
        .add_enabled(
            ready_for_review,
            egui::Button::new(if wires.block_pending {
                lang.t("Проверить граф A/B", "Review graph A/B")
            } else {
                lang.t("Проверить связи A/B", "Review wires A/B")
            }),
        )
        .on_disabled_hover_text(lang.t(
            "Нужно изменение выходного графа и завершённый выбор портов.",
            "A reachable graph change and a completed port selection are required.",
        ))
        .clicked()
    {
        *action = Some(Action::ReviewWires);
    }
    if ui
        .add_enabled(
            ready_for_apply,
            egui::Button::new(lang.t("Применить проверенный граф", "Apply reviewed graph")),
        )
        .on_disabled_hover_text(lang.t(
            "Сначала проверьте этот черновик.",
            "Review this exact draft first.",
        ))
        .clicked()
    {
        *action = Some(Action::Apply);
    }
    if wires
        .job
        .as_ref()
        .is_some_and(|j| !j.cancel.load(Ordering::Acquire))
        && ui
            .button(lang.t("Отменить проверку", "Cancel review"))
            .clicked()
    {
        *action = Some(Action::CancelWires);
    }
    if ui
        .button(if wires.block_pending {
            lang.t("Отклонить черновик", "Discard draft")
        } else {
            lang.t("Отклонить связи", "Discard wires")
        })
        .clicked()
    {
        *action = Some(Action::RejectWires);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Modifiers, PointerButton, Pos2, RawInput};

    #[test]
    fn typed_canvas_draft_latches_after_success_and_never_mutates_on_refusal() {
        let mut preset = TransitionPreset::weight_combine(WeightCombineOp::Min);
        let id = insert_node(&mut preset.graph, NewKind::Blend).expect("one new Blend");
        let lang = Language::Ru;
        let mut wires = WireUi::default();
        let mut selected = Pick::Output;
        let valid = preset.clone();
        let mut route = |w: &mut WireUi, p: &mut TransitionPreset, source, target| {
            w.canvas_click(CanvasEvent::Source(source), p, &mut selected, lang);
            w.canvas_click(CanvasEvent::Target(target), p, &mut selected, lang);
        };
        route(
            &mut wires,
            &mut preset,
            PortRef::weight(NodeId(3)),
            WireTarget::BlendA(id),
        );
        assert_eq!(preset, valid);
        assert!(wires.has_arm() && !wires.engaged());
        wires.cancel_arm(lang);
        route(
            &mut wires,
            &mut preset,
            PortRef::rgba(NodeId(4)),
            WireTarget::BlendA(id),
        );
        assert!(wires.engaged() && !wires.has_arm());
        assert!(!reachable_topology_differs(&valid.graph, &preset.graph));
        assert_eq!(
            WireTarget::BlendA(id).current(&preset.graph),
            Some(PortRef::rgba(NodeId(4)))
        );
        let one = preset.clone();
        route(
            &mut wires,
            &mut preset,
            PortRef::rgba(id),
            WireTarget::BlendA(id),
        );
        assert_eq!(preset, one);
        assert!(wires.engaged());
        wires.cancel_arm(lang);
        route(
            &mut wires,
            &mut preset,
            PortRef::rgba(id),
            WireTarget::Output,
        );
        assert_ne!(preset.graph.output, valid.graph.output);
        assert!(reachable_topology_differs(&valid.graph, &preset.graph));
        let serial = wires.serial;
        wires.canvas_click(
            CanvasEvent::Source(PortRef::rgba(NodeId(4))),
            &mut preset,
            &mut selected,
            lang,
        );
        wires.cancel_arm(lang);
        assert_ne!(wires.serial, serial);
        assert!(wires.engaged());
        wires.discard();
        assert!(!wires.engaged());
    }

    #[test]
    fn visible_port_hit_targets_receive_real_left_clicks() {
        let ctx = egui::Context::default();
        let graph = TransitionPreset::sweep().graph;
        let tiles: BTreeMap<_, _> = graph
            .nodes
            .iter()
            .enumerate()
            .map(|(i, node)| (node.id, (i, 0)))
            .collect();
        let tile = |x: usize, _| {
            Rect::from_min_size(
                egui::pos2(32.0 + x as f32 * 127.0, 100.0),
                egui::vec2(NODE_W, NODE_H),
            )
        };
        let sink = tile(6, 0);
        let paint = WireUi::default().paint_state();
        let draw = |events| {
            let mut clicked = None;
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1024.0, 420.0))),
                events,
                ..RawInput::default()
            };
            let _output = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let p = ui.painter().clone();
                    clicked =
                        draw_canvas_ports(ui, &p, &graph, &tiles, &tile, sink, Language::En, paint);
                });
            });
            clicked
        };
        let click = |at| {
            let button = |pressed| Event::PointerButton {
                pos: at,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            assert!(draw(vec![Event::PointerMoved(at), button(true)]).is_none());
            draw(vec![button(false)])
        };
        draw(vec![]);
        let a = tile(tiles[&NodeId(1)].0, 0);
        assert!(
            click(egui::pos2(a.right(), a.center().y))
                == Some(CanvasEvent::Source(PortRef::rgba(NodeId(1))))
        );
        assert!(
            click(egui::pos2(sink.left(), sink.center().y))
                == Some(CanvasEvent::Target(WireTarget::Output))
        );
        assert!(click(a.center()).is_none());
    }
}
