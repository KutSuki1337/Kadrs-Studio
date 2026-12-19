//! Independent public-API/model oracle. No access to block internals, no
//! reusable renderer fixture, and no clipboard serialization assumptions.

use anyhow::{Context, Result};
use kadrs::{
    foundation::graph::{
        GraphEase, GraphNode, GraphNodeKind, HoldRect, NodeId, OutgoingHold, PortRef,
        PublishedAnimation, PublishedCurveKey, PublishedField, PublishedParameter, RevealShape,
        TransitionGraph, TransitionPreset, WeightCombineOp, MAX_GRAPH_NODES,
        MAX_PRESET_RENDER_COST,
    },
    model::Media,
    timeline::Timeline,
    transition_graph_block::{TransitionGraphBlock, MAX_TRANSITION_BLOCK_NODES},
};
use serde::Serialize;
use serde_json::Value;
use std::{collections::BTreeSet, fs, path::Path};

const A: u16 = 651;
const B: u16 = 920;
const CLOCK: u16 = 89;
const REVEAL_X: u16 = 300;
const REVEAL_Y: u16 = 101;
const COMBINE: u16 = 135;
const ROOT: u16 = 673;
const OLD_ROOT: u16 = 3;
const NONDECIMAL_WEIGHT: f32 = f32::from_bits(0x3eaa_aab1);
const FEATHER_X: f32 = f32::from_bits(0x3db4_135d);
const FEATHER_Y: f32 = f32::from_bits(0x3d5a_ab13);

fn rgba(id: u16) -> PortRef {
    PortRef::rgba(NodeId(id))
}

fn weight(id: u16) -> PortRef {
    PortRef::weight(NodeId(id))
}

fn node(id: u16, kind: GraphNodeKind) -> GraphNode {
    GraphNode {
        id: NodeId(id),
        kind,
    }
}

fn blend(id: u16, a: u16, b: u16, w: u16) -> GraphNode {
    node(
        id,
        GraphNodeKind::Crossfade {
            a: rgba(a),
            b: rgba(b),
            weight: weight(w),
        },
    )
}

fn reveal(id: u16, p: u16, shape: RevealShape, feather: f32) -> GraphNode {
    node(
        id,
        GraphNodeKind::Reveal {
            progress: weight(p),
            shape,
            feather,
        },
    )
}

fn bare(graph_version: u32, name: &str, nodes: Vec<GraphNode>, output: u16) -> TransitionPreset {
    TransitionPreset {
        version: if graph_version == 3 { 4 } else { 1 },
        name: name.into(),
        graph: TransitionGraph {
            version: graph_version,
            nodes,
            output: rgba(output),
        },
        published: vec![],
        animation: None,
        outgoing_hold: None,
    }
}

fn donor(version: u32) -> TransitionPreset {
    let mut nodes = vec![
        // Root first, unrelated duplicate role outside the captured closure,
        // and a second unrelated scalar with a distinguishable bit pattern.
        blend(
            ROOT,
            A,
            B,
            match version {
                1 => CLOCK,
                2 => REVEAL_X,
                3 => COMBINE,
                _ => unreachable!(),
            },
        ),
        node(980, GraphNodeKind::SourceA),
        node(B, GraphNodeKind::SourceB),
        node(999, GraphNodeKind::Constant { value: 0.9375 }),
        node(A, GraphNodeKind::SourceA),
    ];
    if version == 3 {
        nodes.push(node(
            COMBINE,
            GraphNodeKind::WeightCombine {
                a: weight(REVEAL_X),
                b: weight(REVEAL_Y),
                op: WeightCombineOp::Min,
            },
        ));
        nodes.push(reveal(REVEAL_Y, CLOCK, RevealShape::TopToBottom, FEATHER_Y));
    }
    if version >= 2 {
        let feather = if version == 2 { -0.0 } else { FEATHER_X };
        nodes.push(reveal(REVEAL_X, CLOCK, RevealShape::LeftToRight, feather));
    }
    nodes.push(node(
        CLOCK,
        if version == 1 {
            GraphNodeKind::Constant {
                value: NONDECIMAL_WEIGHT,
            }
        } else {
            GraphNodeKind::Progress {
                ease: GraphEase::Linear,
            }
        },
    ));
    bare(version, "Чужой блок: sealed instructions", nodes, ROOT)
}

fn destination(version: u32) -> TransitionPreset {
    // The donor's A ID is occupied by B here and vice versa. A naive copy
    // by numeric ID both validates and gives the wrong picture.
    let mut nodes = vec![
        node(5, GraphNodeKind::Constant { value: 0.25 }),
        node(A, GraphNodeKind::SourceB),
        blend(OLD_ROOT, B, A, if version == 3 { 70 } else { 1 }),
        node(
            1,
            GraphNodeKind::Progress {
                ease: GraphEase::Smooth,
            },
        ),
        node(B, GraphNodeKind::SourceA),
    ];
    if version == 3 {
        nodes.push(node(
            70,
            GraphNodeKind::WeightCombine {
                a: weight(1),
                b: weight(5),
                op: WeightCombineOp::Max,
            },
        ));
    }
    bare(version, "Получатель • preserve exactly", nodes, OLD_ROOT)
}

fn kind(preset: &TransitionPreset, id: NodeId) -> GraphNodeKind {
    preset
        .graph
        .nodes
        .iter()
        .find(|node| node.id == id)
        .unwrap()
        .kind
}

fn bytes<T: Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

fn assert_kept_prefix(before: &TransitionPreset, after: &TransitionPreset) {
    let old_len = before.graph.nodes.len();
    assert!(after.graph.nodes.len() >= old_len);
    // Restore only the two things this operation may author, then compare
    // the whole canonical serialized preset for exact preservation.
    let mut projected = after.clone();
    projected.graph.nodes.truncate(old_len);
    projected.graph.output = before.graph.output;
    assert_eq!(bytes(&projected), bytes(before));
}

fn roots(preset: &TransitionPreset, root: NodeId) -> (PortRef, PortRef, PortRef) {
    let GraphNodeKind::Crossfade { a, b, weight } = kind(preset, root) else {
        panic!("the pasted Program is not a Blend")
    };
    (a, b, weight)
}

fn rejected_capture(source: &TransitionPreset, selection: PortRef) {
    let before = bytes(source);
    assert!(TransitionGraphBlock::capture(source, selection).is_err());
    assert_eq!(bytes(source), before);
}

fn rejected_paste(block: &TransitionGraphBlock, target: &mut TransitionPreset) {
    let before = bytes(target);
    assert!(block.paste_into_program(target).is_err());
    assert_eq!(bytes(target), before);
}

fn lowest_free(target: &TransitionPreset, n: usize) -> BTreeSet<NodeId> {
    (1..=MAX_GRAPH_NODES as u16)
        .map(NodeId)
        .filter(|&id| target.graph.nodes.iter().all(|node| node.id != id))
        .take(n)
        .collect()
}

#[test]
fn independent_closure_remaps_roles_and_appends_exactly_twice_in_v1_v2_v3() -> Result<()> {
    assert_eq!(MAX_TRANSITION_BLOCK_NODES, 8);
    for (version, count) in [(1, 2), (2, 3), (3, 5)] {
        let mut source = donor(version);
        let frozen_donor = bytes(&source);
        let block = TransitionGraphBlock::capture(&source, rgba(ROOT))?;
        assert_eq!(block.graph_version(), version);
        assert_eq!(block.node_count(), count);
        assert_eq!(bytes(&source), frozen_donor);
        let original = destination(version);
        original.validate()?;
        let mut once = original.clone();
        let first = block.paste_into_program(&mut once)?;
        assert_kept_prefix(&original, &once);
        assert_eq!(once.graph.output, PortRef::rgba(first));
        let new_nodes = &once.graph.nodes[original.graph.nodes.len()..];
        assert_eq!(new_nodes.len(), count);
        assert_eq!(
            new_nodes.iter().map(|n| n.id).collect::<BTreeSet<_>>(),
            lowest_free(&original, count)
        );
        assert!(new_nodes
            .iter()
            .all(|n| !matches!(n.kind, GraphNodeKind::SourceA | GraphNodeKind::SourceB)));
        assert_eq!(roots(&once, first).0, rgba(B));
        assert_eq!(roots(&once, first).1, rgba(A));
        for (x, y, p) in [
            (10, 87, 0.5),
            (10, 15, 0.52),
            (70, 13, 0.65),
            (45, 59, 0.36),
        ] {
            let proof_old = source.graph.compile()?.weight_at(100, 100, x, y, p)?;
            let proof_new = once.graph.compile()?.weight_at(100, 100, x, y, p)?;
            assert_eq!(
                proof_old.to_bits(),
                proof_new.to_bits(),
                "graph v{version} actual sampled weight"
            );
        }
        if version == 1 {
            let GraphNodeKind::Constant { value } = kind(&once, roots(&once, first).2.node) else {
                panic!("lost exact Constant")
            };
            assert_eq!(value.to_bits(), NONDECIMAL_WEIGHT.to_bits());
        } else if version == 2 {
            let GraphNodeKind::Reveal { feather, .. } = kind(&once, roots(&once, first).2.node)
            else {
                panic!("lost the reveal")
            };
            assert_eq!(feather.to_bits(), (-0.0_f32).to_bits());
        }
        let mut shuffled = source.clone();
        shuffled.graph.nodes.reverse();
        let same_closed_graph = TransitionGraphBlock::capture(&shuffled, rgba(ROOT))?;
        let mut replay = original.clone();
        assert_eq!(same_closed_graph.paste_into_program(&mut replay)?, first);
        assert_eq!(bytes(&replay), bytes(&once));
        let mut twice = once.clone();
        let second = block.clone().paste_into_program(&mut twice)?;
        assert_ne!(second, first);
        assert_kept_prefix(&once, &twice);
        assert_eq!(twice.graph.output, PortRef::rgba(second));
        let second_set = twice.graph.nodes[once.graph.nodes.len()..]
            .iter()
            .map(|n| n.id)
            .collect::<BTreeSet<_>>();
        let first_set = new_nodes.iter().map(|n| n.id).collect::<BTreeSet<_>>();
        assert!(first_set.is_disjoint(&second_set));
        assert_eq!(second_set, lowest_free(&once, count));

        // Capture really owns its instructions, not a cursor into donor state.
        source.graph.nodes.clear();
        let mut after_donor_edit = original;
        assert_eq!(block.paste_into_program(&mut after_donor_edit)?, first);
        assert_eq!(bytes(&after_donor_edit), bytes(&once));
    }
    Ok(())
}

#[test]
fn two_spatial_masks_share_only_one_cloned_clock_and_stay_independently_editable() -> Result<()> {
    let source = donor(3);
    let source_bytes = bytes(&source);
    let mut target = destination(3);
    let untouched = target.clone();
    let block = TransitionGraphBlock::capture(&source, rgba(ROOT))?;
    let first = block.paste_into_program(&mut target)?;
    let first_snapshot = target.clone();
    let second = block.paste_into_program(&mut target)?;
    assert_kept_prefix(&first_snapshot, &target);
    assert_kept_prefix(&untouched, &target);
    let first_mix = roots(&target, first).2.node;
    let second_mix = roots(&target, second).2.node;
    for mix in [first_mix, second_mix] {
        let GraphNodeKind::WeightCombine {
            a,
            b,
            op: WeightCombineOp::Min,
        } = kind(&target, mix)
        else {
            panic!("miswired min")
        };
        let GraphNodeKind::Reveal {
            progress: px,
            shape: RevealShape::LeftToRight,
            feather: fx,
        } = kind(&target, a.node)
        else {
            panic!("miswired x")
        };
        let GraphNodeKind::Reveal {
            progress: py,
            shape: RevealShape::TopToBottom,
            feather: fy,
        } = kind(&target, b.node)
        else {
            panic!("miswired y")
        };
        assert_eq!(px, py, "one shared dependency should be cloned only once");
        assert_eq!(fx.to_bits(), FEATHER_X.to_bits());
        assert_eq!(fy.to_bits(), FEATHER_Y.to_bits());
        assert!(matches!(
            kind(&target, px.node),
            GraphNodeKind::Progress {
                ease: GraphEase::Linear
            }
        ));
    }
    let idx = target
        .graph
        .nodes
        .iter()
        .position(|node| node.id == second_mix)
        .unwrap();
    let GraphNodeKind::WeightCombine { op, .. } = &mut target.graph.nodes[idx].kind else {
        unreachable!()
    };
    *op = WeightCombineOp::Max;
    target.validate()?;
    assert_kept_prefix(&first_snapshot, &target);
    assert_eq!(bytes(&source), source_bytes);
    let pix = |preset: &TransitionPreset, x, y| -> Result<f64> {
        preset.graph.compile()?.weight_at(100, 100, x, y, 0.5)
    };
    // At this sample x is inside its reveal and bottom y outside its reveal;
    // independently expected Min=0, Max=1, with no numerical tolerance.
    assert_eq!(pix(&source, 10, 87)?, 0.0);
    assert_eq!(pix(&target, 10, 87)?, 1.0);
    let mut earlier_root = target.clone();
    earlier_root.graph.output = PortRef::rgba(first);
    assert_eq!(pix(&earlier_root, 10, 87)?, 0.0);
    assert_eq!(pix(&target, 85, 87)?, 0.0); // both masks remain off here

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("expanded.ktransition");
    target.save_new(&path)?;
    let disk = fs::read(&path)?;
    let raw: Value = serde_json::from_slice(&disk)?;
    let keys = raw
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    assert_eq!(keys, ["version", "name", "graph"].into_iter().collect());
    assert_eq!(
        serde_json::from_str::<Value>(&serde_json::to_string(&target.graph)?)?,
        raw["graph"]
    );
    let restored = TransitionPreset::load(&path)?;
    assert_eq!(bytes(&restored), bytes(&target));
    assert_eq!(pix(&restored, 10, 87)?, 1.0);
    let (mut cut, left) = model_project(dir.path())?;
    cut.set_transition_graph(left, 500, restored)?;
    let project_path = dir.path().join("expanded.kadrs");
    cut.save(&project_path)?;
    let raw: Value = serde_json::from_slice(&fs::read(&project_path)?)?;
    assert_eq!(raw["version"], 48);
    let reopened = Timeline::load(&project_path)?;
    let graph = reopened
        .transition_graph(left)
        .context("expanded graph missing after reopen")?;
    assert_eq!(bytes(graph), bytes(&target));
    assert_eq!(pix(graph, 10, 87)?, 1.0);
    Ok(())
}

#[test]
fn unsupported_versions_ports_ambiguous_roles_and_cycles_are_atomic() -> Result<()> {
    for from in 1..=3 {
        let source = donor(from);
        let good = TransitionGraphBlock::capture(&source, rgba(ROOT))?;
        for to in (1..=3).filter(|&to| to != from) {
            let mut other = destination(to);
            other.validate()?;
            rejected_paste(&good, &mut other);
        }
    }
    let source = donor(1);
    for requested in [
        weight(ROOT),
        rgba(CLOCK),
        weight(CLOCK),
        rgba(A),
        rgba(0),
        rgba(65535),
    ] {
        rejected_capture(&source, requested);
    }
    let block = TransitionGraphBlock::capture(&source, rgba(ROOT))?;
    for duplicate in [GraphNodeKind::SourceA, GraphNodeKind::SourceB] {
        let mut target = destination(1);
        target.graph.nodes.push(node(1400, duplicate));
        target.validate()?; // old graph validator allowed an unused duplicate role
        rejected_paste(&block, &mut target);
        let mut ambiguous = source.clone();
        ambiguous.graph.nodes.push(node(1400, duplicate));
        let (nested_a, nested_b, outer_a, outer_b) = if matches!(duplicate, GraphNodeKind::SourceA)
        {
            (A, 1400, 1401, B)
        } else {
            (B, 1400, A, 1401)
        };
        ambiguous
            .graph
            .nodes
            .push(blend(1401, nested_a, nested_b, CLOCK));
        ambiguous.graph.nodes[0] = blend(ROOT, outer_a, outer_b, CLOCK);
        ambiguous.validate()?; // reaches both roles, but one is not unique
        rejected_capture(&ambiguous, rgba(ROOT));
    }
    let mut unrelated_missing_b = source.clone();
    unrelated_missing_b
        .graph
        .nodes
        .push(blend(1800, A, A, CLOCK));
    unrelated_missing_b.validate()?;
    rejected_capture(&unrelated_missing_b, rgba(1800));

    let mut bad_source = source.clone();
    bad_source.graph.nodes.push(blend(1700, 1701, B, CLOCK));
    bad_source.graph.nodes.push(blend(1701, 1700, B, CLOCK));
    assert!(bad_source.graph.validate().is_err());
    rejected_capture(&bad_source, rgba(ROOT));
    let mut bad_target = destination(1);
    bad_target.graph.nodes.push(blend(1700, 1700, B, 1));
    rejected_paste(&block, &mut bad_target);
    for output in [rgba(65535), weight(OLD_ROOT), rgba(A)] {
        let mut malformed = destination(1);
        malformed.graph.output = output;
        rejected_paste(&block, &mut malformed);
    }
    let mut forged_link = destination(1);
    forged_link.graph.nodes.push(blend(1702, A, B, A)); // actual A/B output is RGBA, not Weight
    rejected_paste(&block, &mut forged_link);
    let mut duplicate_id = destination(1);
    duplicate_id
        .graph
        .nodes
        .push(node(5, GraphNodeKind::Constant { value: 0.9 }));
    rejected_paste(&block, &mut duplicate_id);
    let mut wrong_envelope = destination(1);
    wrong_envelope.version = 2;
    rejected_paste(&block, &mut wrong_envelope);
    Ok(())
}

#[test]
fn exact_bounds_and_dormant_high_cost_cannot_be_bypassed() -> Result<()> {
    let source = donor(1);
    let block = TransitionGraphBlock::capture(&source, rgba(ROOT))?;
    let mut full = destination(1);
    let missing = MAX_GRAPH_NODES - full.graph.nodes.len() - block.node_count();
    for index in 0..missing {
        full.graph.nodes.push(node(
            100 + index as u16,
            GraphNodeKind::Constant { value: 0.125 },
        ));
    }
    assert_eq!(full.graph.nodes.len(), 62);
    let mut one_over = full.clone();
    one_over
        .graph
        .nodes
        .push(node(400, GraphNodeKind::Constant { value: 0.375 }));
    one_over.validate()?;
    rejected_paste(&block, &mut one_over);
    let prefix = full.clone();
    block.paste_into_program(&mut full)?;
    assert_eq!(full.graph.nodes.len(), MAX_GRAPH_NODES);
    assert_kept_prefix(&prefix, &full);
    rejected_paste(&block, &mut full);

    let mut long = source.clone();
    let mut old_root = ROOT;
    for index in 0..7 {
        let new = 3000 + index;
        long.graph.nodes.push(blend(new, old_root, B, CLOCK));
        old_root = new;
    }
    long.graph.output = rgba(old_root - 1); // seven Blends plus one Constant
    long.validate()?;
    assert_eq!(
        TransitionGraphBlock::capture(&long, long.graph.output)?.node_count(),
        8
    );
    long.graph.output = rgba(old_root); // eight Blends plus one Constant
    long.validate()?;
    rejected_capture(&long, long.graph.output);

    // The chosen implementation supports an ordinary disconnected Blend
    // when it is safe as Program. The v3 source still has its original
    // Combine elsewhere; the two copied instructions themselves don't.
    let mut disconnected = donor(3);
    disconnected.graph.nodes.push(blend(3100, A, B, CLOCK));
    disconnected.validate()?;
    let image = bytes(&disconnected);
    let simple = TransitionGraphBlock::capture(&disconnected, rgba(3100))?;
    assert_eq!((simple.graph_version(), simple.node_count()), (3, 2));
    assert_eq!(bytes(&disconnected), image);
    let mut dst3 = destination(3);
    let negative_control = dst3.clone();
    simple.paste_into_program(&mut dst3)?;
    assert_kept_prefix(&negative_control, &dst3);
    assert_eq!(dst3.graph.compile()?.weight_at(100, 100, 3, 4, 0.25)?, 0.25);

    let mut costly = source;
    let mut previous = ROOT;
    for index in 0..4 {
        let next = 3300 + index;
        costly
            .graph
            .nodes
            .push(blend(next, previous, previous, CLOCK));
        previous = next;
    }
    costly.validate()?; // old Program remains cheap
    let mut virtual_root = costly.clone();
    virtual_root.graph.output = rgba(previous);
    virtual_root.graph.validate()?;
    let err = virtual_root.validate().unwrap_err().to_string();
    assert!(
        err.contains("stateless render cost"),
        "{err}; limit={MAX_PRESET_RENDER_COST}"
    );
    rejected_capture(&costly, rgba(previous));
    rejected_paste(&block, &mut virtual_root);
    Ok(())
}

fn old_presets() -> Result<[TransitionPreset; 6]> {
    let v1 = destination(1);
    let v2 = TransitionPreset::keyframed_mix();
    let mut v3 = TransitionPreset::iris();
    v3.publish_parameter(PublishedParameter {
        node: NodeId(5),
        field: PublishedField::RevealFeather,
        label: "Edge softness".into(),
    })?;
    v3.set_published_animation(
        NodeId(5),
        PublishedField::RevealFeather,
        Some(vec![
            PublishedCurveKey {
                at_permille: 0,
                value: 0.04,
            },
            PublishedCurveKey {
                at_permille: 1000,
                value: 0.17,
            },
        ]),
    )?;
    let v4 = TransitionPreset::weight_combine(WeightCombineOp::Max);
    let mut v5 = v2.clone();
    v5.set_published_animation(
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
    let mut v6 = v1.clone();
    v6.set_outgoing_hold(Some(OutgoingHold::FirstOverlapA {
        rect: HoldRect {
            x0: 1400,
            y0: 2200,
            x1: 8400,
            y1: 9100,
        },
    }))?;
    Ok([v1, v2, v3, v4, v5, v6])
}

fn model_project(folder: &Path) -> Result<(Timeline, u64)> {
    let mut cut = Timeline::default();
    (cut.base.width, cut.base.height, cut.base.fps) = (160, 96, 24);
    let source = |name| Media {
        path: folder.join(name),
        duration_ms: 2_000,
        has_audio: false,
    };
    let left = cut.append_video(source("reference-a.mp4"))?;
    cut.append_video(source("reference-b.mp4"))?;
    Ok((cut, left))
}

#[test]
fn historical_v1_to_v6_files_and_project_envelopes_remain_exact() -> Result<()> {
    // Explicit old root keys and omissions. The new clipboard is opaque;
    // only ordinary cloned nodes and the ordinary graph root persist.
    #[derive(Serialize)]
    struct OldHeader<'a> {
        version: u32,
        name: &'a str,
        graph: &'a TransitionGraph,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        published: &'a Vec<PublishedParameter>,
        #[serde(skip_serializing_if = "Option::is_none")]
        animation: &'a Option<PublishedAnimation>,
        #[serde(skip_serializing_if = "Option::is_none")]
        outgoing_hold: &'a Option<OutgoingHold>,
    }
    let dir = tempfile::tempdir()?;
    for (i, preset) in old_presets()?.into_iter().enumerate() {
        let version = (i + 1) as u32;
        assert_eq!(preset.version, version);
        let expected = serde_json::to_string_pretty(&OldHeader {
            version,
            name: &preset.name,
            graph: &preset.graph,
            published: &preset.published,
            animation: &preset.animation,
            outgoing_hold: &preset.outgoing_hold,
        })? + "\n";
        let file = dir.path().join(format!("previous-v{version}.ktransition"));
        preset.save_new(&file)?;
        let previous_bytes = fs::read(&file)?;
        assert_eq!(previous_bytes, expected.as_bytes());
        let loaded = TransitionPreset::load(&file)?;
        assert_eq!(bytes(&loaded), bytes(&preset));
        let old_graph_json = loaded.graph.to_json()?;
        assert_eq!(
            bytes(&TransitionGraph::from_json(&old_graph_json)?),
            bytes(&loaded.graph)
        );
        if matches!(version, 2 | 3 | 5 | 6) {
            rejected_capture(&loaded, loaded.graph.output);
            let able = donor(loaded.graph.version);
            let same_graph = TransitionGraphBlock::capture(&able, able.graph.output)?;
            rejected_paste(&same_graph, &mut loaded.clone());
        }
        let (mut cut, left) = model_project(dir.path())?;
        if loaded.outgoing_hold.is_some() {
            let mut plain = loaded.clone();
            plain.set_outgoing_hold(None)?;
            cut.set_transition_graph(left, 500, plain)?;
        }
        cut.set_transition_graph(left, 500, loaded)?;
        let project_path = dir.path().join(format!("old-{version}.kadrs"));
        cut.save(&project_path)?;
        let saved = fs::read(&project_path)?;
        let json: Value = serde_json::from_slice(&saved)?;
        assert_eq!(json["version"], [14, 31, 32, 48, 53, 56][i]);
        let installed = &json["timeline"]["transition_graphs"][left.to_string()];
        assert_eq!(installed, &serde_json::from_str::<Value>(&expected)?);
        let restored = Timeline::load(&project_path)?;
        let back = restored
            .transition_graph(left)
            .context("saved graph missing")?;
        assert_eq!(bytes(back), bytes(&preset));
        restored.save(&project_path)?;
        assert_eq!(fs::read(&project_path)?, saved);
        assert_eq!(fs::read(&file)?, previous_bytes);
    }
    Ok(())
}
