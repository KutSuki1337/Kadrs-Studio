//! An editor-session-local value buffer, deliberately separate from draft and
//! source-bound review state. Pasting uses the existing checked graph path.
use super::*;
use kadrs::{
    transition_graph_block::TransitionGraphBlock,
    transition_graph_review::validate_graph_topology_review_scope,
};

fn clipboard_id() -> egui::Id {
    egui::Id::new("kadrs.transition-lab.block-clipboard")
}

fn clipboard(ctx: &egui::Context) -> Option<Arc<TransitionGraphBlock>> {
    ctx.data(|data| data.get_temp(clipboard_id()))
}

fn remember(ctx: &egui::Context, block: TransitionGraphBlock) {
    // Temp Context data is not persisted, and this one slot survives the
    // normal per-project reset of TransitionLabUi in the same app.
    ctx.data_mut(|data| data.insert_temp(clipboard_id(), Arc::new(block)));
}

fn selected_blend(preset: &TransitionPreset, selected: Pick) -> Option<NodeId> {
    let Pick::Node(id) = selected else {
        return None;
    };
    preset
        .graph
        .nodes
        .iter()
        .any(|node| node.id == id && matches!(node.kind, GraphNodeKind::Crossfade { .. }))
        .then_some(id)
}

fn static_alias_free(preset: &TransitionPreset) -> bool {
    preset.animation.is_none() && preset.outgoing_hold.is_none() && preset.published.is_empty()
}

fn operations_allowed(draft: &Draft, wires: &WireUi, gate: &WireGate) -> bool {
    gate.canvas_allowed()
        && !wires.busy()
        && !wires.has_arm()
        && static_alias_free(&draft.preset)
        && draft.original_preset.as_ref().is_some_and(|saved| {
            static_alias_free(saved) && saved.graph.version == draft.preset.graph.version
        })
}

pub(super) fn close_wins(block_pending: bool, action: Option<Action>) -> bool {
    block_pending || matches!(action, Some(Action::CopyBlock(_) | Action::PasteBlock))
}

pub(super) fn panel(
    ui: &mut egui::Ui,
    draft: &Draft,
    selected: Pick,
    wires: &WireUi,
    gate: &WireGate,
    lang: Language,
) -> Option<Action> {
    let allowed = operations_allowed(draft, wires, gate);
    let from = selected_blend(&draft.preset, selected);
    let block = clipboard(ui.ctx());
    let matching = block
        .as_ref()
        .is_some_and(|b| b.graph_version() == draft.preset.graph.version);
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        ui.weak(lang.t("Буфер блоков на сеанс", "Session block clipboard"))
            .on_hover_text(lang.t(
                "Один блок хранится до закрытия приложения, в том числе при открытии другого проекта. Это не системный буфер обмена.",
                "One block stays until the app exits, including when another project opens. It is not the system clipboard.",
            ));
        if let Some(block) = &block {
            ui.label(format!(
                "{}: {} · A + B / RGBA · v{}",
                lang.t("Узлы", "Nodes"), block.node_count(), block.graph_version()
            ));
        } else {
            ui.weak(lang.t("Пусто", "Empty"));
        }
        let copy = ui.add_enabled(allowed && from.is_some(), egui::Button::new(lang.t(
            "Копировать блок A/B", "Copy A/B block",
        ))).on_hover_text(lang.t(
            "Скопировать выбранное смешивание и связанные узлы без источников и медиа.",
            "Copy the selected Blend and its dependencies, without source nodes or media.",
        )).on_disabled_hover_text(lang.t(
            "Для копирования выберите узел «Смешивание» в сохранённом статическом стыке без опубликованных параметров. Завершите проверку или выбор порта.",
            "Select a Blend on a saved static seam without published parameters. Finish any review or port selection.",
        ));
        if let Some(node) = from.filter(|_| copy.clicked()) {
            action = Some(Action::CopyBlock(node));
        }
        let paste = ui.add_enabled(allowed && matching, egui::Button::new(lang.t(
            "Вставить копию в Program", "Paste copy into Program",
        ))).on_hover_text(lang.t(
            "Заменяет только входящую связь Program. Остальные узлы и связи сохраняются. Новые узлы — независимая копия в черновике. Монтаж не изменится до проверки A/B и применения.",
            "Replaces only Program's incoming wire. Existing nodes and other wires stay. New nodes are an independent draft copy. The edit changes only after A/B review and Apply.",
        )).on_disabled_hover_text(lang.t(
            "Нужны блок той же версии графа и сохранённый статический стык без опубликованных параметров. Завершите проверку или выбор порта.",
            "Requires a block of the same graph version and a saved static seam without published parameters. Finish any review or port selection.",
        ));
        if paste.clicked() {
            action = Some(Action::PasteBlock);
        }
    });
    action
}

impl Studio {
    fn transition_block_draft(&self) -> Result<&Draft> {
        let state = &self.transition17;
        let lang = state.lang;
        let unavailable = lang.t(
            "Блоки требуют сохранённого статического графа без опубликованных параметров и незавершённых действий.",
            "Blocks require a saved static graph without published parameters or pending actions.",
        );
        let draft = state.draft.as_ref().context(unavailable)?;
        anyhow::ensure!(
            state.open
                && state.view == LabView::Graph
                && operations_allowed(draft, &state.wires, &self.transition_wire_gate()),
            "{unavailable}"
        );
        Ok(draft)
    }

    pub(super) fn copy_transition_block(&mut self, ctx: &egui::Context, id: NodeId) {
        let lang = self.transition17.lang;
        let result = (|| {
            let draft = self.transition_block_draft()?;
            anyhow::ensure!(
                selected_blend(&draft.preset, self.transition17.selected) == Some(id),
                "{}",
                lang.t("Выберите смешивание.", "Select a Blend."),
            );
            TransitionGraphBlock::capture(&draft.preset, PortRef::rgba(id))
        })();
        match result {
            Ok(block) => {
                remember(ctx, block);
                self.transition17.status(
                    lang.t(
                        "Блок скопирован. Монтаж не изменён.",
                        "Block copied. The edit is unchanged.",
                    ),
                    false,
                );
            }
            Err(error) => self.transition17.status(
                format!(
                    "{}: {error:#}",
                    lang.t(
                        "Копирование отклонено; буфер не изменён",
                        "Copy rejected; clipboard unchanged"
                    ),
                ),
                true,
            ),
        }
    }

    pub(super) fn paste_transition_block(&mut self, ctx: &egui::Context) {
        let lang = self.transition17.lang;
        let result = (|| {
            let draft = self.transition_block_draft()?;
            let block = clipboard(ctx)
                .context(lang.t("Буфер блоков пуст.", "The block clipboard is empty."))?;
            let mut candidate = draft.preset.clone();
            let root = block.paste_into_program(&mut candidate)?;
            // Reject before replacing even the detached draft if an existing
            // property change would leave it outside the shared Review path.
            validate_graph_topology_review_scope(
                &self.cut,
                draft.seam,
                draft.duration_ms,
                &candidate,
            )?;
            let state = &mut self.transition17;
            let draft = state.draft.as_mut().context("Missing graph draft")?;
            draft.preset = candidate;
            state.selected = Pick::Node(root);
            state.wires.stage_block_program(root, lang);
            Ok::<_, anyhow::Error>(())
        })();
        match result {
            Ok(()) => self.transition17.status = None,
            Err(error) => self.transition17.status(
                format!(
                    "{}: {error:#}",
                    lang.t(
                        "Вставка отклонена; черновик не изменён",
                        "Paste rejected; draft unchanged"
                    ),
                ),
                true,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_discards_a_coalesced_block_action_without_changing_old_wires() {
        assert!(close_wins(true, Some(Action::Apply)));
        assert!(close_wins(true, Some(Action::ReviewWires)));
        assert!(close_wins(false, Some(Action::CopyBlock(NodeId(4)))));
        assert!(close_wins(false, Some(Action::PasteBlock)));
        assert!(!close_wins(false, Some(Action::Apply)));
        assert!(!close_wins(false, Some(Action::ReviewWires)));
    }

    #[test]
    fn internal_clipboard_outlives_project_state_but_not_its_context() -> Result<()> {
        let ctx = egui::Context::default();
        let donor = TransitionPreset::weight_combine(WeightCombineOp::Min);
        let mut old_state = TransitionLabUi::default();
        old_state
            .wires
            .stage_block_program(NodeId(23), Language::En);
        assert!(clipboard(&ctx).is_none());
        remember(
            &ctx,
            TransitionGraphBlock::capture(&donor, donor.graph.output)?,
        );
        drop(old_state); // Same transition state reset as a project opening.
        let mut state = TransitionLabUi::default();
        assert!(!state.wires.engaged());
        assert!(!state.wires.block_pending());
        assert!(clipboard(&egui::Context::default()).is_none());
        let block = clipboard(&ctx).context("session block disappeared")?;
        assert_eq!(block.node_count(), 5);
        let mut target = TransitionPreset::weight_combine(WeightCombineOp::Max);
        let root = block.paste_into_program(&mut target)?;
        state.selected = Pick::Node(root);
        state.wires.stage_block_program(root, Language::En);
        assert!(state.wires.engaged() && state.wires.block_pending());
        assert_eq!(selected_blend(&target, state.selected), Some(root));
        assert_eq!(target.graph.output, PortRef::rgba(root));
        state.wires.discard();
        assert!(!state.wires.engaged() && !state.wires.block_pending());
        assert!(clipboard(&ctx).is_some());
        Ok(())
    }
}
