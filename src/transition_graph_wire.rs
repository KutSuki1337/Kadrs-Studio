//! Checked authoring for existing Transition Lab ports. The graph's own
//! validation remains authoritative; this module adds no serialized state.

use crate::foundation::graph::{
    GraphNodeKind, NodeId, OutputPort, PortRef, TransitionGraph, TransitionPreset, MAX_GRAPH_NODES,
    MAX_PRESET_NAME_CHARS, MAX_PUBLISHED_LABEL_CHARS, MAX_PUBLISHED_PARAMETERS,
};
use anyhow::{ensure, Context, Result};
use std::collections::{btree_map::Entry, BTreeMap};

/// The existing named input slots and the RGBA sink. A `WireTarget` is an
/// address in a draft, not proof the current graph still has that input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WireTarget {
    Output,
    RevealProgress(NodeId),
    CombineA(NodeId),
    CombineB(NodeId),
    BlendA(NodeId),
    BlendB(NodeId),
    BlendWeight(NodeId),
}

impl WireTarget {
    pub const fn port(self) -> OutputPort {
        match self {
            Self::Output | Self::BlendA(_) | Self::BlendB(_) => OutputPort::Rgba,
            Self::RevealProgress(_)
            | Self::CombineA(_)
            | Self::CombineB(_)
            | Self::BlendWeight(_) => OutputPort::Weight,
        }
    }

    /// Read the existing reference without changing or repairing a draft.
    /// A missing, ambiguous or different-kind target has no such input.
    pub fn current(self, graph: &TransitionGraph) -> Option<PortRef> {
        if graph.nodes.len() > MAX_GRAPH_NODES {
            return None;
        }
        let Some(id) = self.node() else {
            return Some(graph.output);
        };
        let mut entries = graph.nodes.iter().filter(|n| n.id == id);
        let mut kind = entries.next()?.kind;
        if entries.next().is_some() {
            return None;
        }
        self.input_slot(&mut kind).copied()
    }

    const fn node(self) -> Option<NodeId> {
        match self {
            Self::Output => None,
            Self::RevealProgress(node)
            | Self::CombineA(node)
            | Self::CombineB(node)
            | Self::BlendA(node)
            | Self::BlendB(node)
            | Self::BlendWeight(node) => Some(node),
        }
    }

    fn input_slot(self, kind: &mut GraphNodeKind) -> Option<&mut PortRef> {
        match (self, kind) {
            (Self::RevealProgress(_), GraphNodeKind::Reveal { progress, .. }) => Some(progress),
            (Self::CombineA(_), GraphNodeKind::WeightCombine { a, .. })
            | (Self::BlendA(_), GraphNodeKind::Crossfade { a, .. }) => Some(a),
            (Self::CombineB(_), GraphNodeKind::WeightCombine { b, .. })
            | (Self::BlendB(_), GraphNodeKind::Crossfade { b, .. }) => Some(b),
            (Self::BlendWeight(_), GraphNodeKind::Crossfade { weight, .. }) => Some(weight),
            _ => None,
        }
    }
}

/// Replace exactly one edge of a valid static draft. `Ok(false)` is an
/// already-existing valid edge. On all errors, even a failed late graph or
/// render-budget check, leave the original preset and its envelope intact.
pub fn connect_wire(
    preset: &mut TransitionPreset,
    target: WireTarget,
    source: PortRef,
) -> Result<bool> {
    ensure!(
        preset.animation.is_none() && preset.outgoing_hold.is_none(),
        "Подключение на схеме доступно для статического графа без удержания A"
    );
    // These are public editing DTOs; fail on oversized values before either
    // cloning or scanning their strings in the validator.
    ensure!(
        preset.graph.nodes.len() <= MAX_GRAPH_NODES
            && preset.name.len() <= MAX_PRESET_NAME_CHARS * 4
            && preset.published.len() <= MAX_PUBLISHED_PARAMETERS
            && preset
                .published
                .iter()
                .all(|p| p.label.len() <= MAX_PUBLISHED_LABEL_CHARS * 4),
        "Граф или его подписи вышли за допустимый размер"
    );
    preset
        .validate()
        .context("Исходный черновик графа недействителен")?;

    let old = target
        .current(&preset.graph)
        .context("Разъём назначения больше не существует или изменил тип")?;
    ensure!(
        source.port == target.port(),
        "Несовместимые типы разъёмов: {:?} и {:?}",
        source.port,
        target.port(),
    );
    let source_node = preset
        .graph
        .nodes
        .iter()
        .find(|node| node.id == source.node)
        .context("Узел-источник больше не существует")?;
    ensure!(
        source_node.kind.output_port() == source.port,
        "Узел-источник не выдаёт указанный тип разъёма"
    );
    if old == source {
        return Ok(false);
    }

    let mut next = preset.clone();
    if let Some(id) = target.node() {
        let slot = next
            .graph
            .nodes
            .iter_mut()
            .find(|node| node.id == id)
            .and_then(|node| target.input_slot(&mut node.kind))
            .context("Разъём назначения больше не существует или изменил тип")?;
        *slot = source;
    } else {
        next.graph.output = source;
    }
    // This rejects cycles (including unreachable ones), loss of either input
    // or a published alias, and excess reachable expansion. Do not repair
    // unrelated fields, drop aliases, or infer another schema version.
    next.validate().context("Такое подключение недопустимо")?;
    *preset = next;
    Ok(true)
}

#[derive(PartialEq, Eq)]
enum TopologyNode {
    SourceA,
    SourceB,
    Progress,
    Constant,
    Reveal(PortRef),
    Combine(PortRef, PortRef),
    Blend(PortRef, PortRef, PortRef),
}

impl TopologyNode {
    fn of(kind: GraphNodeKind) -> Self {
        match kind {
            GraphNodeKind::SourceA => Self::SourceA,
            GraphNodeKind::SourceB => Self::SourceB,
            GraphNodeKind::Progress { .. } => Self::Progress,
            GraphNodeKind::Constant { .. } => Self::Constant,
            GraphNodeKind::Reveal { progress, .. } => Self::Reveal(progress),
            GraphNodeKind::WeightCombine { a, b, .. } => Self::Combine(a, b),
            GraphNodeKind::Crossfade { a, b, weight } => Self::Blend(a, b, weight),
        }
    }

    fn inputs(&self) -> impl Iterator<Item = PortRef> {
        match *self {
            Self::Reveal(progress) => [Some(progress), None, None],
            Self::Combine(a, b) => [Some(a), Some(b), None],
            Self::Blend(a, b, weight) => [Some(a), Some(b), Some(weight)],
            _ => [None; 3],
        }
        .into_iter()
        .flatten()
    }
}

#[derive(PartialEq, Eq)]
struct Topology {
    output: PortRef,
    reachable: BTreeMap<NodeId, TopologyNode>,
}

fn topology(graph: &TransitionGraph) -> Option<Topology> {
    if graph.nodes.len() > MAX_GRAPH_NODES {
        return None;
    }
    // Ignore nodes unreachable from the output only for the comparison.
    // Malformed public DTOs cannot serve as evidence of a reviewed graph.
    graph.validate().ok()?;
    let nodes: BTreeMap<_, _> = graph.nodes.iter().map(|n| (n.id, n.kind)).collect();
    let mut reachable = BTreeMap::new();
    let mut pending = vec![graph.output.node];
    while let Some(id) = pending.pop() {
        if let Entry::Vacant(slot) = reachable.entry(id) {
            let kind = TopologyNode::of(*nodes.get(&id)?);
            // Every accepted node is traversed once; bounded by three input
            // pushes per one of at most 64 distinct validated nodes.
            pending.extend(kind.inputs().map(|input| input.node));
            slot.insert(kind);
        }
    }
    Some(Topology {
        output: graph.output,
        reachable,
    })
}

/// Compare actual reachable typed connections, including named input roles,
/// not authored value/ease/shape/mode, node-array order, or inert nodes.
/// Invalid or oversized graphs fail closed and never authorize Review.
pub fn reachable_topology_differs(old: &TransitionGraph, new: &TransitionGraph) -> bool {
    match (topology(old), topology(new)) {
        (Some(old), Some(new)) => old != new,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foundation::graph::{
        GraphEase, GraphNode, HoldRect, OutgoingHold, PublishedCurveKey, PublishedField,
        RevealShape, WeightCombineOp,
    };

    fn node(graph: &mut TransitionGraph, id: u16, kind: GraphNodeKind) {
        graph.nodes.push(GraphNode {
            id: NodeId(id),
            kind,
        });
    }

    fn rgba(id: u16) -> PortRef {
        PortRef::rgba(NodeId(id))
    }

    fn weight(id: u16) -> PortRef {
        PortRef::weight(NodeId(id))
    }

    fn bytes(preset: &TransitionPreset) -> Vec<u8> {
        serde_json::to_vec(preset).unwrap()
    }

    fn rejected(preset: &mut TransitionPreset, target: WireTarget, source: PortRef, cause: &str) {
        let original = bytes(preset);
        let err = connect_wire(preset, target, source).unwrap_err();
        assert!(format!("{err:#}").contains(cause), "{err:#}");
        assert_eq!(bytes(preset), original);
    }

    #[test]
    fn named_ports_measure_two_real_connections_and_exact_graph_pixels() -> Result<()> {
        let mut preset = TransitionPreset::weight_combine(WeightCombineOp::Min);
        for entry in &mut preset.graph.nodes {
            if let GraphNodeKind::Reveal { feather, .. } = &mut entry.kind {
                *feather = 0.0;
            }
        }
        node(
            &mut preset.graph,
            8,
            GraphNodeKind::Reveal {
                progress: weight(3),
                shape: RevealShape::BottomToTop,
                feather: 0.0,
            },
        );
        node(&mut preset.graph, 9, GraphNodeKind::Constant { value: 0.8 });
        preset.validate()?;
        let before = preset.clone();
        let all_slots = [
            (WireTarget::Output, rgba(4)),
            (WireTarget::BlendA(NodeId(4)), rgba(1)),
            (WireTarget::BlendB(NodeId(4)), rgba(2)),
            (WireTarget::BlendWeight(NodeId(4)), weight(7)),
            (WireTarget::RevealProgress(NodeId(8)), weight(3)),
            (WireTarget::CombineA(NodeId(7)), weight(5)),
            (WireTarget::CombineB(NodeId(7)), weight(6)),
        ];
        for (target, old) in all_slots {
            assert_eq!(target.port(), old.port);
            assert_eq!(target.current(&preset.graph), Some(old));
        }
        assert!(connect_wire(
            &mut preset,
            WireTarget::CombineA(NodeId(7)),
            weight(8)
        )?);
        assert!(connect_wire(
            &mut preset,
            WireTarget::RevealProgress(NodeId(8)),
            weight(9)
        )?);
        assert_eq!(
            WireTarget::CombineA(NodeId(7)).current(&preset.graph),
            Some(weight(8))
        );
        assert_eq!(
            WireTarget::RevealProgress(NodeId(8)).current(&preset.graph),
            Some(weight(9))
        );
        let changed: Vec<_> = before
            .graph
            .nodes
            .iter()
            .zip(&preset.graph.nodes)
            .filter_map(|(a, b)| (a != b).then_some(a.id))
            .collect();
        assert_eq!(changed, [NodeId(7), NodeId(8)]);
        assert!(reachable_topology_differs(&before.graph, &preset.graph));
        assert_eq!(
            (
                preset.version,
                preset.graph.version,
                &preset.name,
                &preset.published
            ),
            (
                before.version,
                before.graph.version,
                &before.name,
                &before.published
            )
        );
        let old = before.graph.compile()?;
        let new = preset.graph.compile()?;
        // u=.705,v=.235, p=1/3. Old L→R∩top is false; new
        // bottom→top threshold .8 covers this sample ∩ the same top mask.
        assert_eq!(old.weight_at(100, 100, 70, 23, 1.0 / 3.0)?, 0.0);
        assert_eq!(new.weight_at(100, 100, 70, 23, 1.0 / 3.0)?, 1.0);
        assert_eq!(old.weight_at(100, 100, 70, 91, 1.0 / 3.0)?, 0.0);
        assert_eq!(new.weight_at(100, 100, 70, 91, 1.0 / 3.0)?, 0.0);
        let exact = bytes(&preset);
        assert!(!connect_wire(
            &mut preset,
            WireTarget::RevealProgress(NodeId(8)),
            weight(9)
        )?);
        assert_eq!(bytes(&preset), exact);
        Ok(())
    }

    #[test]
    fn rejects_forged_and_missing_ports_cycles_and_loss_of_an_input() -> Result<()> {
        let mut preset = TransitionPreset::sweep();
        node(
            &mut preset.graph,
            8,
            GraphNodeKind::Crossfade {
                a: rgba(4),
                b: rgba(2),
                weight: weight(3),
            },
        );
        node(
            &mut preset.graph,
            9,
            GraphNodeKind::Reveal {
                progress: weight(3),
                shape: RevealShape::Diagonal,
                feather: 0.0,
            },
        );
        preset.validate()?;
        rejected(&mut preset, WireTarget::Output, weight(3), "Несовместимые");
        rejected(
            &mut preset,
            WireTarget::BlendWeight(NodeId(4)),
            weight(1),
            "не выдаёт",
        );
        rejected(
            &mut preset,
            WireTarget::BlendWeight(NodeId(4)),
            weight(65000),
            "источник больше не существует",
        );
        rejected(
            &mut preset,
            WireTarget::CombineA(NodeId(4)),
            weight(5),
            "Разъём назначения",
        );
        rejected(
            &mut preset,
            WireTarget::BlendB(NodeId(99)),
            rgba(2),
            "Разъём назначения",
        );
        rejected(&mut preset, WireTarget::BlendA(NodeId(4)), rgba(4), "cycle");
        rejected(&mut preset, WireTarget::BlendA(NodeId(4)), rgba(8), "cycle");
        rejected(
            &mut preset,
            WireTarget::RevealProgress(NodeId(9)),
            weight(9),
            "cycle",
        );
        rejected(
            &mut preset,
            WireTarget::Output,
            rgba(1),
            "both Source A and Source B",
        );
        assert!(connect_wire(&mut preset, WireTarget::Output, rgba(8))?);
        assert_eq!(WireTarget::Output.current(&preset.graph), Some(rgba(8)));
        Ok(())
    }

    #[test]
    fn atomic_alias_cost_and_nonstatic_refusal() -> Result<()> {
        let mut alias = TransitionPreset::keyframed_mix();
        node(
            &mut alias.graph,
            5,
            GraphNodeKind::Progress {
                ease: GraphEase::Linear,
            },
        );
        rejected(
            &mut alias,
            WireTarget::BlendWeight(NodeId(4)),
            weight(5),
            "must be reachable",
        );
        alias.set_published_animation(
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
        rejected(&mut alias, WireTarget::Output, rgba(4), "статического");

        let mut held = TransitionPreset::twin_drift();
        held.graph.version = 1;
        held.set_outgoing_hold(Some(OutgoingHold::FirstOverlapA {
            rect: HoldRect {
                x0: 2000,
                y0: 2000,
                x1: 8000,
                y1: 8000,
            },
        }))?;
        rejected(&mut held, WireTarget::Output, rgba(4), "без удержания A");

        let mut costly = TransitionPreset::sweep();
        for i in 6..=8 {
            let prev = if i == 6 { 4 } else { i - 1 };
            node(
                &mut costly.graph,
                i,
                GraphNodeKind::Crossfade {
                    a: rgba(prev),
                    b: rgba(prev),
                    weight: weight(5),
                },
            );
        }
        costly.validate()?;
        rejected(
            &mut costly,
            WireTarget::Output,
            rgba(8),
            "stateless render cost",
        );
        Ok(())
    }

    #[test]
    fn comparator_ignores_values_order_and_unreachable_wires_but_not_edge_roles() -> Result<()> {
        let base = TransitionPreset::weight_combine(WeightCombineOp::Min);
        let mut candidate = base.clone();
        for entry in &mut candidate.graph.nodes {
            match &mut entry.kind {
                GraphNodeKind::Progress { ease } => *ease = GraphEase::Smooth,
                GraphNodeKind::Reveal { shape, feather, .. } => {
                    *shape = RevealShape::Radial;
                    *feather = 0.0;
                }
                GraphNodeKind::WeightCombine { op, .. } => *op = WeightCombineOp::Max,
                _ => {}
            }
        }
        node(
            &mut candidate.graph,
            8,
            GraphNodeKind::Constant { value: 0.25 },
        );
        node(
            &mut candidate.graph,
            9,
            GraphNodeKind::Reveal {
                progress: weight(3),
                shape: RevealShape::Diagonal,
                feather: 0.0,
            },
        );
        assert!(connect_wire(
            &mut candidate,
            WireTarget::RevealProgress(NodeId(9)),
            weight(8)
        )?);
        candidate.graph.nodes.reverse();
        assert!(!reachable_topology_differs(&base.graph, &candidate.graph));
        assert!(connect_wire(
            &mut candidate,
            WireTarget::CombineB(NodeId(7)),
            weight(9)
        )?);
        assert!(reachable_topology_differs(&base.graph, &candidate.graph));

        let mut swapped = base.graph.clone();
        let kind = &mut swapped
            .nodes
            .iter_mut()
            .find(|node| node.id == NodeId(4))
            .unwrap()
            .kind;
        let GraphNodeKind::Crossfade { a, b, .. } = kind else {
            unreachable!()
        };
        std::mem::swap(a, b);
        assert!(reachable_topology_differs(&base.graph, &swapped));

        let clean = TransitionPreset::keyframed_mix().graph;
        let mut other_envelope = clean.clone();
        other_envelope.version = 2;
        assert!(!reachable_topology_differs(&clean, &other_envelope));
        Ok(())
    }

    #[test]
    fn malformed_dtos_fail_closed_and_legacy_noop_is_byte_exact() -> Result<()> {
        let mut legacy = TransitionPreset::twin_drift();
        legacy.graph.version = 1;
        let exact = bytes(&legacy);
        assert!(!connect_wire(
            &mut legacy,
            WireTarget::BlendWeight(NodeId(4)),
            weight(3)
        )?);
        assert_eq!(bytes(&legacy), exact);
        let reopened: TransitionPreset = serde_json::from_slice(&exact)?;
        assert_eq!(bytes(&reopened), exact);
        let mut duplicate = legacy.clone();
        duplicate.graph.nodes.push(duplicate.graph.nodes[3]);
        assert_eq!(
            WireTarget::BlendA(NodeId(4)).current(&duplicate.graph),
            None
        );
        assert!(!reachable_topology_differs(&legacy.graph, &duplicate.graph));
        rejected(&mut duplicate, WireTarget::Output, rgba(4), "duplicate");
        let mut oversized = legacy.clone();
        for id in 5..=65 {
            node(
                &mut oversized.graph,
                id,
                GraphNodeKind::Constant { value: 0.5 },
            );
        }
        assert_eq!(WireTarget::Output.current(&oversized.graph), None);
        assert!(!reachable_topology_differs(&legacy.graph, &oversized.graph));
        rejected(
            &mut oversized,
            WireTarget::Output,
            rgba(4),
            "допустимый размер",
        );
        Ok(())
    }
}
