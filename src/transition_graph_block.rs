//! Copy a bounded value of ordinary Transition Lab operations and expand it
//! into another draft. Blocks have no serialized identity or live linkage.

use crate::foundation::graph::{
    GraphNode, GraphNodeKind, NodeId, OutputPort, PortRef, TransitionPreset, MAX_GRAPH_NODES,
    MAX_PRESET_NAME_CHARS,
};
use anyhow::{bail, ensure, Context, Result};
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_TRANSITION_BLOCK_NODES: usize = 8;

/// The two source roles are references only: no media, presets, or project
/// state are copied. The selected operations are independent of their donor.
#[derive(Clone, Debug)]
pub struct TransitionGraphBlock {
    graph_version: u32,
    source_a: NodeId,
    source_b: NodeId,
    output: NodeId,
    operations: Vec<GraphNode>,
}

impl TransitionGraphBlock {
    /// Capture one selected Blend and its dependency operations, bound to one
    /// Source A and one Source B in that closure. The selected Blend need not
    /// currently reach Program, but is validated as a virtual Program root.
    pub fn capture(preset: &TransitionPreset, output: PortRef) -> Result<Self> {
        check_preset(preset).context("Не удалось скопировать блок A/B")?;
        let graph = &preset.graph;
        let nodes: BTreeMap<_, _> = graph.nodes.iter().map(|node| (node.id, *node)).collect();
        let selected = nodes
            .get(&output.node)
            .context("Выбранный узел блока больше не существует")?;
        ensure!(
            output.port == OutputPort::Rgba
                && matches!(selected.kind, GraphNodeKind::Crossfade { .. }),
            "Для блока A/B выберите выход RGBA узла Blend"
        );

        let mut pending = vec![output.node];
        let mut visited = BTreeSet::new();
        let (mut source_a, mut source_b) = (None, None);
        let mut operations = Vec::new();
        while let Some(id) = pending.pop() {
            if !visited.insert(id) {
                continue;
            }
            // The preset validator already checked dependency IDs, actual
            // ports, and disconnected cycles. Visit each dependency once.
            let node = *nodes.get(&id).context("Отсутствует узел блока A/B")?;
            match node.kind {
                GraphNodeKind::SourceA => ensure!(
                    source_a.replace(id).is_none(),
                    "Блок не может ссылаться на несколько узлов Source A"
                ),
                GraphNodeKind::SourceB => ensure!(
                    source_b.replace(id).is_none(),
                    "Блок не может ссылаться на несколько узлов Source B"
                ),
                kind => {
                    ensure!(
                        operations.len() < MAX_TRANSITION_BLOCK_NODES,
                        "Блок A/B поддерживает до {MAX_TRANSITION_BLOCK_NODES} операций"
                    );
                    pending.extend(inputs(kind).map(|port| port.node));
                    operations.push(node);
                }
            }
        }
        ensure!(
            operations.len() >= 2,
            "Блоку A/B нужны хотя бы две операции"
        );
        let source_a = source_a.context("Блоку A/B нужен Source A")?;
        let source_b = source_b.context("Блоку A/B нужен Source B")?;
        if output != graph.output {
            let mut virtual_preset = preset.clone();
            virtual_preset.graph.output = output;
            // Preserve the entire bounded graph for version validation. In
            // particular v3 can contain a Combine outside the selection;
            // only the selected Program closure pays the expanded cost.
            virtual_preset
                .validate()
                .context("Выбранный блок недопустим как выход Program")?;
        }
        // Stable across equivalent storage order, with no sequential ID
        // assumption about the donor or its topological ordering.
        operations.sort_unstable_by_key(|node| node.id);
        Ok(Self {
            graph_version: graph.version,
            source_a,
            source_b,
            output: output.node,
            operations,
        })
    }

    pub fn node_count(&self) -> usize {
        self.operations.len()
    }

    pub fn graph_version(&self) -> u32 {
        self.graph_version
    }

    /// Append an independent clone, changing only Program's incoming RGBA
    /// link. Preserve every prior node and its wire, value, ID and order.
    /// Failure leaves the full preset untouched.
    pub fn paste_into_program(&self, preset: &mut TransitionPreset) -> Result<NodeId> {
        check_preset(preset).context("Не удалось вставить блок A/B")?;
        ensure!(
            preset.graph.version == self.graph_version,
            "Для блока A/B нужна та же версия Graph ({})",
            self.graph_version
        );
        let previous = &preset.graph.nodes;
        ensure!(
            previous.len() + self.operations.len() <= MAX_GRAPH_NODES,
            "Вставка блока превысит предел в {MAX_GRAPH_NODES} узлов"
        );
        let unique = |role, name: &str| -> Result<NodeId> {
            let mut matches = previous.iter().filter(|node| node.kind == role);
            let id = matches
                .next()
                .with_context(|| format!("В графе назначения нужен узел {name}"))?
                .id;
            ensure!(
                matches.next().is_none(),
                "В графе назначения должен быть ровно один узел {name}"
            );
            Ok(id)
        };
        let mut remap = BTreeMap::from([
            (self.source_a, unique(GraphNodeKind::SourceA, "Source A")?),
            (self.source_b, unique(GraphNodeKind::SourceB, "Source B")?),
        ]);
        let occupied: BTreeSet<_> = previous.iter().map(|node| node.id).collect();
        // With <=64 total nodes, 1..=64 always has enough free slots even
        // if some of the destination's authored u16 IDs are much larger.
        let mut available = (1..=MAX_GRAPH_NODES as u16)
            .map(NodeId)
            .filter(|id| !occupied.contains(id));
        for node in &self.operations {
            let fresh = available
                .next()
                .context("Нет свободного ID для блока A/B")?;
            remap.insert(node.id, fresh);
        }
        let mapped = |id| {
            remap
                .get(&id)
                .copied()
                .context("Не найдена связь блока A/B")
        };
        let port = |p: PortRef| -> Result<PortRef> {
            Ok(PortRef {
                node: mapped(p.node)?,
                port: p.port,
            })
        };
        let mut next = preset.clone();
        for node in &self.operations {
            let kind = match node.kind {
                GraphNodeKind::Progress { .. } | GraphNodeKind::Constant { .. } => node.kind,
                GraphNodeKind::Reveal {
                    progress,
                    shape,
                    feather,
                } => GraphNodeKind::Reveal {
                    progress: port(progress)?,
                    shape,
                    feather,
                },
                GraphNodeKind::WeightCombine { a, b, op } => GraphNodeKind::WeightCombine {
                    a: port(a)?,
                    b: port(b)?,
                    op,
                },
                GraphNodeKind::Crossfade { a, b, weight } => GraphNodeKind::Crossfade {
                    a: port(a)?,
                    b: port(b)?,
                    weight: port(weight)?,
                },
                GraphNodeKind::SourceA | GraphNodeKind::SourceB => {
                    bail!("Блок A/B должен ссылаться на источники назначения по роли")
                }
            };
            next.graph.nodes.push(GraphNode {
                id: mapped(node.id)?,
                kind,
            });
        }
        let root = mapped(self.output)?;
        next.graph.output = PortRef::rgba(root);
        next.validate().context("Раскрытый блок A/B недопустим")?;
        *preset = next;
        Ok(root)
    }
}

fn check_preset(preset: &TransitionPreset) -> Result<()> {
    ensure!(
        preset.published.is_empty() && preset.animation.is_none() && preset.outgoing_hold.is_none(),
        "Блок A/B доступен для статического графа без опубликованных ручек, анимации и удержания A"
    );
    // Protect the validator/clone even when public DTOs were assembled in
    // memory without going through the bounded file reader.
    ensure!(
        preset.graph.nodes.len() <= MAX_GRAPH_NODES
            && preset.name.len() <= MAX_PRESET_NAME_CHARS * 4,
        "Граф или его имя вышли за допустимый размер"
    );
    preset.validate()
}

fn inputs(kind: GraphNodeKind) -> impl Iterator<Item = PortRef> {
    match kind {
        GraphNodeKind::Reveal { progress, .. } => [Some(progress), None, None],
        GraphNodeKind::WeightCombine { a, b, .. } => [Some(a), Some(b), None],
        GraphNodeKind::Crossfade { a, b, weight } => [Some(a), Some(b), Some(weight)],
        GraphNodeKind::SourceA
        | GraphNodeKind::SourceB
        | GraphNodeKind::Progress { .. }
        | GraphNodeKind::Constant { .. } => [None; 3],
    }
    .into_iter()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foundation::graph::{GraphEase, TransitionGraph, WeightCombineOp, PRESET_VERSION};

    fn plain(graph_version: u32) -> TransitionPreset {
        let mut graph = TransitionGraph::crossfade(GraphEase::Linear);
        graph.version = graph_version;
        TransitionPreset {
            version: PRESET_VERSION,
            name: "Fixture".into(),
            graph,
            published: vec![],
            animation: None,
            outgoing_hold: None,
        }
    }

    fn rgba(id: u16) -> PortRef {
        PortRef::rgba(NodeId(id))
    }

    fn weight(id: u16) -> PortRef {
        PortRef::weight(NodeId(id))
    }

    fn node(preset: &mut TransitionPreset, id: u16, kind: GraphNodeKind) {
        preset.graph.nodes.push(GraphNode {
            id: NodeId(id),
            kind,
        });
    }

    fn blend(preset: &mut TransitionPreset, id: u16, a: u16, b: u16, w: u16) {
        node(
            preset,
            id,
            GraphNodeKind::Crossfade {
                a: rgba(a),
                b: rgba(b),
                weight: weight(w),
            },
        );
    }

    #[test]
    fn detached_capture_maps_roles_and_lowest_ids_without_sharing_f32_values() -> Result<()> {
        let mut donor = plain(1);
        node(&mut donor, 83, GraphNodeKind::Constant { value: -0.0 });
        blend(&mut donor, 15, 2, 1, 83);
        donor.graph.nodes.reverse();
        let bytes = serde_json::to_vec(&donor)?;
        let block = TransitionGraphBlock::capture(&donor, rgba(15))?;
        assert_eq!(block.node_count(), 2);
        assert_eq!(block.graph_version(), 1);
        assert_eq!(serde_json::to_vec(&donor)?, bytes);
        donor
            .graph
            .nodes
            .iter_mut()
            .find(|node| node.id == NodeId(83))
            .unwrap()
            .kind = GraphNodeKind::Constant { value: 0.9 };

        let mut dest = plain(1);
        dest.graph.nodes[0].id = NodeId(90);
        dest.graph.nodes[1].id = NodeId(300);
        dest.graph.nodes[3].kind = GraphNodeKind::Crossfade {
            a: rgba(90),
            b: rgba(300),
            weight: weight(3),
        };
        let before = dest.clone();
        let root = block.paste_into_program(&mut dest)?;
        assert_eq!(
            root,
            NodeId(1),
            "old operation 15 sorts before old weight 83"
        );
        assert_eq!(dest.graph.output, rgba(1));
        assert_eq!(
            dest.graph.nodes[4].kind,
            GraphNodeKind::Crossfade {
                a: rgba(300),
                b: rgba(90),
                weight: weight(2),
            }
        );
        let GraphNodeKind::Constant { value } = dest.graph.nodes[5].kind else {
            panic!("cloned signed-zero constant")
        };
        assert_eq!(value.to_bits(), (-0.0_f32).to_bits());
        let first = serde_json::to_vec(&dest.graph.nodes)?;
        assert_eq!(block.paste_into_program(&mut dest)?, NodeId(5));
        assert_eq!(serde_json::to_vec(&dest.graph.nodes[..6])?, first);
        dest.graph.nodes[7].kind = GraphNodeKind::Constant { value: 0.25 };
        assert_eq!(serde_json::to_vec(&dest.graph.nodes[..6])?, first);
        dest.graph.nodes.truncate(4);
        dest.graph.output = before.graph.output;
        assert_eq!(serde_json::to_vec(&dest)?, serde_json::to_vec(&before)?);
        Ok(())
    }

    #[test]
    fn shared_spatial_dependencies_are_captured_once() -> Result<()> {
        let donor = TransitionPreset::weight_combine(WeightCombineOp::Max);
        let copied = TransitionGraphBlock::capture(&donor, donor.graph.output)?;
        assert_eq!(copied.node_count(), 5); // Blend, Combine, two Reveal, shared Progress.
        let mut target = TransitionPreset::weight_combine(WeightCombineOp::Min);
        let original = target.clone();
        assert_eq!(copied.paste_into_program(&mut target)?, NodeId(9));
        assert_eq!(target.graph.version, 3);
        assert_eq!(target.version, original.version);
        assert_eq!(target.name, original.name);
        assert_eq!(&target.graph.nodes[..7], &original.graph.nodes);
        assert!(matches!(
            target.graph.nodes[11].kind,
            GraphNodeKind::WeightCombine {
                op: WeightCombineOp::Max,
                ..
            }
        ));
        target.validate()
    }

    #[test]
    fn refuses_hidden_render_expansion_and_bad_output_before_copying() -> Result<()> {
        let mut donor = plain(2);
        let mut previous = 4;
        for id in 10..=13 {
            blend(&mut donor, id, previous, previous, 3);
            previous = id;
        }
        donor.validate()?; // Expensive branch isn't Program yet.
        assert!(TransitionGraphBlock::capture(&donor, rgba(4)).is_ok());
        let error = TransitionGraphBlock::capture(&donor, rgba(13)).unwrap_err();
        assert!(format!("{error:#}").contains("stateless render cost"));
        for wrong in [rgba(1), weight(4), rgba(91)] {
            assert!(TransitionGraphBlock::capture(&donor, wrong).is_err());
        }
        // Entire validated donor is required, including hidden cycles.
        blend(&mut donor, 14, 14, 4, 3);
        assert!(TransitionGraphBlock::capture(&donor, rgba(4)).is_err());
        Ok(())
    }

    #[test]
    fn roles_version_capacity_and_alias_refusals_leave_every_byte_unchanged() -> Result<()> {
        let mut donor = plain(1);
        let block = TransitionGraphBlock::capture(&donor, rgba(4))?;
        node(&mut donor, 90, GraphNodeKind::SourceA);
        // A duplicate elsewhere in the donor is not part of this block.
        assert!(TransitionGraphBlock::capture(&donor, rgba(4)).is_ok());
        blend(&mut donor, 8, 1, 90, 3);
        blend(&mut donor, 9, 8, 2, 3);
        donor.validate()?;
        assert!(TransitionGraphBlock::capture(&donor, rgba(9)).is_err());
        let mut crowded = plain(1);
        for id in 5..=63 {
            node(&mut crowded, id, GraphNodeKind::Constant { value: -0.0 });
        }
        let mut fits_exactly = crowded.clone();
        fits_exactly.graph.nodes.pop();
        assert!(block.paste_into_program(&mut fits_exactly).is_ok());
        assert_eq!(fits_exactly.graph.nodes.len(), MAX_GRAPH_NODES);
        for mut invalid in [donor, crowded, plain(2), TransitionPreset::keyframed_mix()] {
            let before = serde_json::to_vec(&invalid)?;
            assert!(block.paste_into_program(&mut invalid).is_err());
            assert_eq!(serde_json::to_vec(&invalid)?, before);
        }
        Ok(())
    }
}
