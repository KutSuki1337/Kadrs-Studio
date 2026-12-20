//! Detached root selection for a read-only Transition Lab picture. This
//! module does not open a file, edit a timeline, or authorize Apply.

use crate::foundation::graph::{
    GraphNodeKind, NodeId, PortRef, TransitionPreset, MAX_GRAPH_NODES, MAX_PRESET_NAME_CHARS,
};
use anyhow::{bail, ensure, Context, Result};
use std::collections::{BTreeMap, BTreeSet};

/// Select an existing intermediate Blend from the saved Program's image
/// dependency tree. Preserve the whole typed graph and preset envelope;
/// only the returned copy points its RGBA output at that Blend.
pub(crate) fn detached_blend_preset(
    saved: &TransitionPreset,
    node: NodeId,
) -> Result<TransitionPreset> {
    // Public editing DTOs can have been constructed without bounded serde.
    // Reject oversized/name/temporal/alias data before validation or clone.
    ensure!(
        saved.graph.nodes.len() <= MAX_GRAPH_NODES && saved.name.len() <= MAX_PRESET_NAME_CHARS * 4,
        "Граф или его имя вышли за допустимый размер"
    );
    ensure!(
        saved.published.is_empty() && saved.animation.is_none() && saved.outgoing_hold.is_none(),
        "Просмотр узла доступен только в статическом графе без опубликованных ручек, анимации и удержания A"
    );
    saved
        .validate()
        .context("Сохранённый граф недействителен")?;

    let root = saved.graph.output.node;
    ensure!(
        node != root,
        "Выберите промежуточный Blend, а не текущий выход Program"
    );
    let nodes: BTreeMap<_, _> = saved.graph.nodes.iter().map(|n| (n.id, n.kind)).collect();
    ensure!(
        matches!(
            nodes.get(&node).context("Выбранный узел не найден")?,
            GraphNodeKind::Crossfade { .. }
        ),
        "Для просмотра выберите изображение RGBA узла Blend"
    );

    // A validated Weight input cannot depend on an RGBA output. Only
    // Crossfade can introduce more RGBA dependencies; Source A/B end a
    // branch. Visit each of the <=64 distinct IDs at most once.
    let mut pending = vec![root];
    let mut reached = BTreeSet::new();
    while let Some(current) = pending.pop() {
        if current == node {
            let mut selected = saved.clone();
            selected.graph.output = PortRef::rgba(node);
            // Do not filter disconnected nodes: even an unused Combine
            // determines the saved whole-graph version. The ordinary
            // validator checks both A/B reachability and render bounds for
            // this new root, with the original entire typed graph intact.
            selected
                .validate()
                .context("Выбранный Blend недопустим как отдельное изображение A/B")?;
            return Ok(selected);
        }
        if reached.insert(current) {
            match nodes.get(&current).context("В графе нет нужного узла")? {
                GraphNodeKind::Crossfade { a, b, .. } => pending.extend([a.node, b.node]),
                GraphNodeKind::SourceA | GraphNodeKind::SourceB => {}
                _ => bail!("На пути изображения Program найден разъём не RGBA"),
            }
        }
    }
    bail!("Выбранный Blend не участвует в сохранённом выходе Program")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foundation::graph::{
        GraphEase, GraphNode, HoldRect, OutgoingHold, PublishedCurveKey, PublishedField,
        PublishedParameter, RevealShape, TransitionGraph, WeightCombineOp, PRESET_VERSION,
    };

    const A: NodeId = NodeId(1);
    const B: NodeId = NodeId(2);
    const PROGRESS: NodeId = NodeId(3);
    const ROOT: NodeId = NodeId(4);
    const QUARTER: NodeId = NodeId(500);
    const HALF: NodeId = NodeId(21);
    const SIGNED_ZERO: NodeId = NodeId(u16::MAX);
    const INNER: NodeId = NodeId(39);
    const MIDDLE: NodeId = NodeId(20);
    const REVEAL: NodeId = NodeId(941);
    const COMBINE: NodeId = NodeId(1000);
    const UNUSED: NodeId = NodeId(48);

    fn crossfade(a: NodeId, b: NodeId, weight: NodeId) -> GraphNodeKind {
        GraphNodeKind::Crossfade {
            a: PortRef::rgba(a),
            b: PortRef::rgba(b),
            weight: PortRef::weight(weight),
        }
    }

    fn set_node(preset: &mut TransitionPreset, id: NodeId, kind: GraphNodeKind) {
        if let Some(node) = preset.graph.nodes.iter_mut().find(|node| node.id == id) {
            node.kind = kind;
        } else {
            preset.graph.nodes.push(GraphNode { id, kind });
        }
    }

    fn fixture(graph_version: u32) -> TransitionPreset {
        let mut graph = TransitionGraph::crossfade(GraphEase::Linear);
        graph.version = graph_version;
        let mut preset = TransitionPreset {
            version: PRESET_VERSION,
            name: "Оригинал / literal graph".into(),
            graph,
            published: vec![],
            animation: None,
            outgoing_hold: None,
        };
        set_node(&mut preset, INNER, crossfade(A, B, QUARTER));
        set_node(&mut preset, MIDDLE, crossfade(INNER, B, HALF));
        set_node(
            &mut preset,
            QUARTER,
            GraphNodeKind::Constant { value: 0.25 },
        );
        set_node(&mut preset, HALF, GraphNodeKind::Constant { value: 0.5 });
        set_node(
            &mut preset,
            SIGNED_ZERO,
            GraphNodeKind::Constant { value: -0.0 },
        );
        set_node(&mut preset, UNUSED, crossfade(A, B, PROGRESS));
        if graph_version >= 2 {
            set_node(
                &mut preset,
                REVEAL,
                GraphNodeKind::Reveal {
                    progress: PortRef::weight(PROGRESS),
                    shape: RevealShape::Diagonal,
                    feather: 0.0769,
                },
            );
        }
        let root_weight = if graph_version == 3 {
            set_node(
                &mut preset,
                COMBINE,
                GraphNodeKind::WeightCombine {
                    a: PortRef::weight(PROGRESS),
                    b: PortRef::weight(HALF),
                    op: WeightCombineOp::Min,
                },
            );
            COMBINE
        } else {
            PROGRESS
        };
        set_node(&mut preset, ROOT, crossfade(A, MIDDLE, root_weight));
        preset.sync_graph_envelope();
        assert_eq!(preset.graph.version, graph_version);
        preset.validate().unwrap();
        preset
    }

    fn rejected(preset: &TransitionPreset, id: NodeId, message: &str) {
        let before = serde_json::to_vec(preset).unwrap();
        let error = detached_blend_preset(preset, id).unwrap_err();
        assert!(
            format!("{error:#}").contains(message),
            "Wrong refusal: {error:#}"
        );
        assert_eq!(serde_json::to_vec(preset).unwrap(), before);
    }

    #[test]
    fn only_output_changes_for_multiple_nested_blends_in_graphs_v1_v2_v3() -> Result<()> {
        for version in [1, 2, 3] {
            let mut saved = fixture(version);
            for _ in 0..2 {
                let bytes = serde_json::to_vec(&saved)?;
                let installed = saved.graph.compile()?;
                let expected_current = if version == 3 { 0.3125 } else { 0.46875 };
                assert_eq!(installed.weight_at(4, 2, 1, 1, 0.75)?, expected_current);
                for (id, expected_weight) in [(INNER, 0.25), (MIDDLE, 0.625)] {
                    let mut view = detached_blend_preset(&saved, id)?;
                    assert_eq!(view.version, saved.version);
                    assert_eq!(view.graph.version, version);
                    assert_eq!(view.graph.output, PortRef::rgba(id));
                    assert_eq!(
                        view.graph.compile()?.weight_at(4, 2, 1, 1, 0.75)?,
                        expected_weight
                    );
                    let signed = &view
                        .graph
                        .nodes
                        .iter()
                        .find(|n| n.id == SIGNED_ZERO)
                        .unwrap()
                        .kind;
                    assert!(
                        matches!(signed, GraphNodeKind::Constant { value } if value.to_bits() == (-0.0_f32).to_bits())
                    );
                    view.graph.output = saved.graph.output;
                    assert_eq!(serde_json::to_vec(&view)?, bytes);
                    assert_eq!(serde_json::to_vec(&saved)?, bytes);
                }
                // Independent storage order vs IDs: neither variant changes
                // the held order, declared version or float values.
                saved.graph.nodes.reverse();
            }
        }
        Ok(())
    }

    #[test]
    fn reject_root_disconnected_weight_source_and_missing() {
        let preset = fixture(3);
        rejected(&preset, ROOT, "текущий выход Program");
        rejected(&preset, UNUSED, "не участвует");
        for id in [A, B, PROGRESS, QUARTER, REVEAL, COMBINE] {
            rejected(&preset, id, "изображение RGBA узла Blend");
        }
        rejected(&preset, NodeId(0), "узел не найден");
        rejected(&preset, NodeId(9234), "узел не найден");
    }

    #[test]
    fn only_one_source_in_reachable_blend_is_not_an_inspectable_root() {
        let mut preset = fixture(1);
        set_node(&mut preset, INNER, crossfade(A, A, QUARTER));
        // Current Program still gets real B via the middle Blend.
        assert!(preset.validate().is_ok());
        rejected(
            &preset,
            INNER,
            "output must reach both Source A and Source B",
        );
        assert!(detached_blend_preset(&preset, MIDDLE).is_ok());
    }

    #[test]
    fn rejects_aliases_curves_hold_and_invalid_saved_envelopes() -> Result<()> {
        let mut alias = fixture(2);
        alias.publish_parameter(PublishedParameter {
            node: QUARTER,
            field: PublishedField::ConstantValue,
            label: "Inner mix".into(),
        })?;
        rejected(&alias, INNER, "без опубликованных ручек");

        let mut curve = TransitionPreset::keyframed_mix();
        curve.set_published_animation(
            NodeId(3),
            PublishedField::ConstantValue,
            Some(vec![
                PublishedCurveKey {
                    at_permille: 0,
                    value: 0.0,
                },
                PublishedCurveKey {
                    at_permille: 1000,
                    value: 1.0,
                },
            ]),
        )?;
        rejected(&curve, ROOT, "без опубликованных ручек");

        let mut hold = fixture(1);
        hold.set_outgoing_hold(Some(OutgoingHold::FirstOverlapA {
            rect: HoldRect {
                x0: 0,
                y0: 0,
                x1: 500,
                y1: 500,
            },
        }))?;
        rejected(&hold, INNER, "удержания A");

        let mut bad = fixture(3);
        bad.version = PRESET_VERSION;
        rejected(&bad, INNER, "Сохранённый граф недействителен");
        let mut bad = fixture(3);
        bad.graph.version = 2;
        rejected(&bad, INNER, "Сохранённый граф недействителен");
        Ok(())
    }

    #[test]
    fn rejects_forged_ports_cycles_and_unbounded_dtos_before_cloning() {
        let mut forged = fixture(1);
        forged.graph.output = PortRef::weight(ROOT);
        rejected(&forged, INNER, "Сохранённый граф недействителен");

        let mut cyclic = fixture(2);
        set_node(&mut cyclic, UNUSED, crossfade(UNUSED, A, PROGRESS));
        rejected(&cyclic, INNER, "cycle");

        let mut excessive = fixture(1);
        excessive.graph.nodes.resize(
            MAX_GRAPH_NODES + 1,
            GraphNode {
                id: NodeId(100),
                kind: GraphNodeKind::SourceA,
            },
        );
        rejected(&excessive, INNER, "допустимый размер");
        let mut name = fixture(1);
        name.name = "x".repeat(MAX_PRESET_NAME_CHARS * 4 + 1);
        rejected(&name, INNER, "допустимый размер");

        let mut expanded = fixture(1);
        let mut parent = INNER;
        for id in (70..78).map(NodeId) {
            set_node(&mut expanded, id, crossfade(parent, parent, PROGRESS));
            parent = id;
        }
        set_node(&mut expanded, ROOT, crossfade(parent, B, HALF));
        rejected(&expanded, INNER, "stateless render cost");
    }
}
