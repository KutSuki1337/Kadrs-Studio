//! Closed, typed graphs shared by the standalone CPU oracle and Transition Lab.
//! Version 1 accepts only frame A/B, normalized progress/constants, and
//! crossfades. Version 2 adds spatial reveals. Version 3 adds typed Weight
//! Combine. No version can load code, shaders, files, network or functions.
//!
//! The standalone evaluator blends straight encoded RGBA8 components (not
//! linear light or premultiplied alpha). All image nodes reduce to an ideal
//! weight over the two input samples. Channels are rounded to the nearest byte
//! once, including alpha. The timeline's FFmpeg path uses its own pixel format.

use anyhow::{anyhow, ensure, Context, Result};
use serde::de::{
    value::MapAccessDeserializer, Error as _, IgnoredAny, MapAccess, SeqAccess, Visitor,
};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::Path;

pub const GRAPH_VERSION: u32 = 2;
pub const WEIGHT_COMBINE_GRAPH_VERSION: u32 = 3;
pub const PRESET_VERSION: u32 = 1;
pub const PARAMETRIC_PRESET_VERSION: u32 = 2;
pub const ANIMATED_PRESET_VERSION: u32 = 3;
pub const WEIGHT_COMBINE_PRESET_VERSION: u32 = 4;
pub const ANIMATED_CONSTANT_PRESET_VERSION: u32 = 5;
pub const OUTGOING_HOLD_PRESET_VERSION: u32 = 6;
pub const MAX_PUBLISHED_CURVE_KEYS: usize = 4;
pub const MAX_PUBLISHED_PARAMETERS: usize = 8;
pub const MAX_PUBLISHED_LABEL_CHARS: usize = 40;
pub const MAX_PRESET_NAME_CHARS: usize = 80;
pub const MAX_PRESET_JSON_BYTES: usize = 64 * 1024;
/// Reachable stateless-expression work budget. This is separate from the
/// standalone graph node cap: shared DAGs can expand exponentially.
pub const MAX_PRESET_RENDER_COST: u32 = 128;
pub const MAX_GRAPH_NODES: usize = 64;
pub const MAX_GRAPH_JSON_BYTES: usize = 64 * 1024;
pub const MAX_FRAME_DIMENSION: u32 = 8_192;
pub const MAX_FRAME_PIXELS: usize = 3_840 * 2_160;

/// Stable document ID, independent of array position. Zero is reserved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NodeId(pub u16);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputPort {
    Rgba,
    Weight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortRef {
    pub node: NodeId,
    pub port: OutputPort,
}

impl PortRef {
    pub const fn rgba(node: NodeId) -> Self {
        Self {
            node,
            port: OutputPort::Rgba,
        }
    }

    pub const fn weight(node: NodeId) -> Self {
        Self {
            node,
            port: OutputPort::Weight,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphEase {
    Linear,
    Smooth,
}

impl GraphEase {
    fn evaluate(self, t: f64) -> f64 {
        match self {
            Self::Linear => t,
            Self::Smooth => t * t * (3.0 - 2.0 * t),
        }
    }
}

/// Distance fields use pixel centers over the supplied canvas, not padded
/// source UVs. Diagonal sweeps from the upper-left; Radial opens from center.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevealShape {
    LeftToRight,
    RightToLeft,
    TopToBottom,
    BottomToTop,
    Diagonal,
    Radial,
}

impl RevealShape {
    fn weight(self, p: f64, feather: f64, u: f64, v: f64) -> f64 {
        // Preserve clean endpoints even when feathered or when an odd-sized
        // radial canvas puts its center exactly at distance zero.
        if p <= 0.0 {
            return 0.0;
        }
        if p >= 1.0 {
            return 1.0;
        }
        let d = match self {
            Self::LeftToRight => u,
            Self::RightToLeft => 1.0 - u,
            Self::TopToBottom => v,
            Self::BottomToTop => 1.0 - v,
            Self::Diagonal => (u + v) * 0.5,
            Self::Radial => (2.0 * u - 1.0).hypot(2.0 * v - 1.0) * std::f64::consts::FRAC_1_SQRT_2,
        };
        if feather == 0.0 {
            return if p >= d { 1.0 } else { 0.0 };
        }
        let t = ((p * (1.0 + 2.0 * feather) - d) / (2.0 * feather)).clamp(0.0, 1.0);
        GraphEase::Smooth.evaluate(t)
    }
}

/// Numeric intersection/union of two normalized weight fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WeightCombineOp {
    Min,
    Max,
}

/// Serialized as `{"type":"crossfade","a":…, "b":…, "weight":…}` (nested
/// in a node's `kind` field). Input names and types are part of the wire contract.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GraphNodeKind {
    SourceA,
    SourceB,
    Progress {
        ease: GraphEase,
    },
    Constant {
        value: f32,
    },
    Reveal {
        progress: PortRef,
        shape: RevealShape,
        feather: f32,
    },
    WeightCombine {
        a: PortRef,
        b: PortRef,
        op: WeightCombineOp,
    },
    Crossfade {
        a: PortRef,
        b: PortRef,
        weight: PortRef,
    },
}

// Serde's unit variants can accept extra keys even with deny_unknown_fields.
// Decode source nodes as empty structs so their closed schema is enforced too.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum GraphNodeWire {
    SourceA {},
    SourceB {},
    Progress {
        ease: GraphEase,
    },
    Constant {
        value: f32,
    },
    Reveal {
        progress: PortRef,
        shape: RevealShape,
        feather: f32,
    },
    WeightCombine {
        a: PortRef,
        b: PortRef,
        op: WeightCombineOp,
    },
    Crossfade {
        a: PortRef,
        b: PortRef,
        weight: PortRef,
    },
}

impl<'de> Deserialize<'de> for GraphNodeKind {
    fn deserialize<D: Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
        Ok(match GraphNodeWire::deserialize(de)? {
            GraphNodeWire::SourceA {} => Self::SourceA,
            GraphNodeWire::SourceB {} => Self::SourceB,
            GraphNodeWire::Progress { ease } => Self::Progress { ease },
            GraphNodeWire::Constant { value } => Self::Constant { value },
            GraphNodeWire::Reveal {
                progress,
                shape,
                feather,
            } => Self::Reveal {
                progress,
                shape,
                feather,
            },
            GraphNodeWire::WeightCombine { a, b, op } => Self::WeightCombine { a, b, op },
            GraphNodeWire::Crossfade { a, b, weight } => Self::Crossfade { a, b, weight },
        })
    }
}

impl GraphNodeKind {
    pub const fn output_port(self) -> OutputPort {
        match self {
            Self::SourceA | Self::SourceB | Self::Crossfade { .. } => OutputPort::Rgba,
            Self::Progress { .. }
            | Self::Constant { .. }
            | Self::Reveal { .. }
            | Self::WeightCombine { .. } => OutputPort::Weight,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraphNode {
    pub id: NodeId,
    pub kind: GraphNodeKind,
}

/// Only public data is persisted. Keep a `CompiledGraph` for repeated frames.
/// Serde deserialization (not just `from_json`) validates the entire graph and
/// bounds node allocation. `from_json` additionally limits the document bytes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "GraphWire")]
pub struct TransitionGraph {
    pub version: u32,
    pub nodes: Vec<GraphNode>,
    pub output: PortRef,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GraphWire {
    version: u32,
    #[serde(deserialize_with = "bounded_nodes")]
    nodes: Vec<GraphNode>,
    output: PortRef,
}

fn bounded_nodes<'de, D: Deserializer<'de>>(
    de: D,
) -> std::result::Result<Vec<GraphNode>, D::Error> {
    struct Nodes;
    impl<'de> Visitor<'de> for Nodes {
        type Value = Vec<GraphNode>;

        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                out,
                "a sequence of at most {MAX_GRAPH_NODES} transition nodes"
            )
        }

        fn visit_seq<S: SeqAccess<'de>>(
            self,
            mut seq: S,
        ) -> std::result::Result<Self::Value, S::Error> {
            let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(MAX_GRAPH_NODES));
            while let Some(node) = seq.next_element()? {
                if out.len() == MAX_GRAPH_NODES {
                    return Err(S::Error::custom(format!(
                        "transition graph exceeds {MAX_GRAPH_NODES} nodes"
                    )));
                }
                out.push(node);
            }
            Ok(out)
        }
    }
    de.deserialize_seq(Nodes)
}

impl TryFrom<GraphWire> for TransitionGraph {
    type Error = anyhow::Error;

    fn try_from(wire: GraphWire) -> Result<Self> {
        let graph = Self {
            version: wire.version,
            nodes: wire.nodes,
            output: wire.output,
        };
        graph.validate()?;
        Ok(graph)
    }
}

#[derive(Clone, Copy, Debug)]
enum Op {
    SourceA,
    SourceB,
    Progress(GraphEase),
    Constant(f64),
    Reveal {
        progress: usize,
        shape: RevealShape,
        feather: f64,
    },
    WeightCombine {
        a: usize,
        b: usize,
        op: WeightCombineOp,
    },
    Crossfade {
        a: usize,
        b: usize,
        weight: usize,
    },
}

impl Op {
    fn dependencies(self) -> impl Iterator<Item = usize> {
        match self {
            Self::Crossfade { a, b, weight } => [Some(a), Some(b), Some(weight)],
            Self::Reveal { progress, .. } => [Some(progress), None, None],
            Self::WeightCombine { a, b, .. } => [Some(a), Some(b), None],
            _ => [None; 3],
        }
        .into_iter()
        .flatten()
    }
}

struct Checked {
    ops: Vec<Op>,
    order: Vec<usize>,
    output: usize,
}

/// Validated execution form. All image nodes blend the same two frame
/// samples, so each output uses one equivalent B weight. Uniform graphs
/// evaluate once per frame; spatial graphs never allocate intermediate images.
#[derive(Clone, Debug)]
pub struct CompiledGraph {
    steps: Vec<(usize, Op)>,
    output: usize,
    spatial: bool,
}

impl TransitionGraph {
    pub fn crossfade(ease: GraphEase) -> Self {
        let (a, b, clock, output) = (NodeId(1), NodeId(2), NodeId(3), NodeId(4));
        Self {
            version: GRAPH_VERSION,
            nodes: vec![
                GraphNode {
                    id: a,
                    kind: GraphNodeKind::SourceA,
                },
                GraphNode {
                    id: b,
                    kind: GraphNodeKind::SourceB,
                },
                GraphNode {
                    id: clock,
                    kind: GraphNodeKind::Progress { ease },
                },
                GraphNode {
                    id: output,
                    kind: GraphNodeKind::Crossfade {
                        a: PortRef::rgba(a),
                        b: PortRef::rgba(b),
                        weight: PortRef::weight(clock),
                    },
                },
            ],
            output: PortRef::rgba(output),
        }
    }

    /// Version 3 describes the whole document, including unused nodes.
    pub fn has_weight_combine(&self) -> bool {
        self.nodes
            .iter()
            .any(|node| matches!(node.kind, GraphNodeKind::WeightCombine { .. }))
    }

    pub fn from_json(bytes: impl AsRef<[u8]>) -> Result<Self> {
        let bytes = bytes.as_ref();
        ensure!(
            bytes.len() <= MAX_GRAPH_JSON_BYTES,
            "transition graph exceeds {MAX_GRAPH_JSON_BYTES} JSON bytes"
        );
        serde_json::from_slice(bytes).context("invalid transition graph JSON")
    }

    pub fn to_json(&self) -> Result<String> {
        self.validate()?;
        let json = serde_json::to_string_pretty(self).context("cannot encode transition graph")?;
        ensure!(
            json.len() <= MAX_GRAPH_JSON_BYTES,
            "transition graph exceeds {MAX_GRAPH_JSON_BYTES} JSON bytes"
        );
        Ok(json)
    }

    pub fn validate(&self) -> Result<()> {
        self.check().map(|_| ())
    }

    pub fn compile(&self) -> Result<CompiledGraph> {
        let checked = self.check()?;
        let used = checked.reachable();
        let spatial = checked
            .ops
            .iter()
            .zip(used)
            .any(|(op, active)| active && matches!(op, Op::Reveal { .. }));
        let steps = checked
            .order
            .into_iter()
            .filter(|&i| used[i])
            .map(|i| (i, checked.ops[i]))
            .collect();
        Ok(CompiledGraph {
            steps,
            output: checked.output,
            spatial,
        })
    }

    fn check(&self) -> Result<Checked> {
        ensure!(
            matches!(self.version, 1 | GRAPH_VERSION | WEIGHT_COMBINE_GRAPH_VERSION),
            "unsupported transition graph version {}; supported versions are 1, {GRAPH_VERSION} and {WEIGHT_COMBINE_GRAPH_VERSION}",
            self.version
        );
        ensure!(
            !self.nodes.is_empty() && self.nodes.len() <= MAX_GRAPH_NODES,
            "transition graph needs 1–{MAX_GRAPH_NODES} nodes"
        );
        ensure!(
            (self.version == WEIGHT_COMBINE_GRAPH_VERSION) == self.has_weight_combine(),
            "transition graph version {WEIGHT_COMBINE_GRAPH_VERSION} requires a Weight Combine node and vice versa"
        );
        let mut ids = BTreeMap::new();
        for (index, node) in self.nodes.iter().enumerate() {
            ensure!(node.id.0 != 0, "transition node ID 0 is reserved");
            ensure!(
                ids.insert(node.id, index).is_none(),
                "duplicate transition node ID {}",
                node.id.0
            );
        }
        let resolve = |ref_: PortRef, required: OutputPort| -> Result<usize> {
            ensure!(
                ref_.port == required,
                "expected {required:?} output port, found {:?} on node {}",
                ref_.port,
                ref_.node.0
            );
            let &index = ids
                .get(&ref_.node)
                .ok_or_else(|| anyhow!("missing transition node {}", ref_.node.0))?;
            let produced = self.nodes[index].kind.output_port();
            ensure!(
                ref_.port == produced,
                "node {} emits {produced:?}, not {:?}",
                ref_.node.0,
                ref_.port
            );
            Ok(index)
        };
        let output = resolve(self.output, OutputPort::Rgba).context("transition graph output")?;
        let mut ops = Vec::with_capacity(self.nodes.len());
        for node in &self.nodes {
            let op = match node.kind {
                GraphNodeKind::SourceA => Op::SourceA,
                GraphNodeKind::SourceB => Op::SourceB,
                GraphNodeKind::Progress { ease } => Op::Progress(ease),
                GraphNodeKind::Constant { value } => {
                    normalized(f64::from(value))
                        .with_context(|| format!("transition node {} constant", node.id.0))?;
                    Op::Constant(f64::from(value))
                }
                GraphNodeKind::Reveal {
                    progress,
                    shape,
                    feather,
                } => {
                    ensure!(
                        matches!(self.version, GRAPH_VERSION | WEIGHT_COMBINE_GRAPH_VERSION),
                        "transition node {} Reveal requires graph version {GRAPH_VERSION} or {WEIGHT_COMBINE_GRAPH_VERSION}",
                        node.id.0
                    );
                    ensure!(
                        feather.is_finite() && (0.0..=0.25).contains(&feather),
                        "transition node {} feather must be finite in 0..=0.25",
                        node.id.0
                    );
                    Op::Reveal {
                        progress: resolve(progress, OutputPort::Weight).with_context(|| {
                            format!("transition node {} input progress", node.id.0)
                        })?,
                        shape,
                        feather: f64::from(feather),
                    }
                }
                GraphNodeKind::WeightCombine { a, b, op } => Op::WeightCombine {
                    a: resolve(a, OutputPort::Weight)
                        .with_context(|| format!("transition node {} input a", node.id.0))?,
                    b: resolve(b, OutputPort::Weight)
                        .with_context(|| format!("transition node {} input b", node.id.0))?,
                    op,
                },
                GraphNodeKind::Crossfade { a, b, weight } => {
                    let input = |port, expected, label: &str| {
                        resolve(port, expected)
                            .with_context(|| format!("transition node {} input {label}", node.id.0))
                    };
                    Op::Crossfade {
                        a: input(a, OutputPort::Rgba, "a")?,
                        b: input(b, OutputPort::Rgba, "b")?,
                        weight: input(weight, OutputPort::Weight, "weight")?,
                    }
                }
            };
            ops.push(op);
        }
        let mut order = Vec::with_capacity(ops.len());
        let mut visit = [0; MAX_GRAPH_NODES];
        // Validate even disconnected components, not only the active root.
        for idx in 0..ops.len() {
            self.visit(idx, &ops, &mut visit, &mut order)?;
        }
        Ok(Checked { ops, order, output })
    }

    fn visit(
        &self,
        idx: usize,
        ops: &[Op],
        visit: &mut [u8; MAX_GRAPH_NODES],
        order: &mut Vec<usize>,
    ) -> Result<()> {
        if visit[idx] == 2 {
            return Ok(());
        }
        ensure!(
            visit[idx] != 1,
            "transition graph cycle through node {}",
            self.nodes[idx].id.0
        );
        visit[idx] = 1;
        for dep in ops[idx].dependencies() {
            self.visit(dep, ops, visit, order)?;
        }
        visit[idx] = 2;
        order.push(idx);
        Ok(())
    }
}

fn normalized(value: f64) -> Result<()> {
    ensure!(
        value.is_finite() && (0.0..=1.0).contains(&value),
        "expected a finite value in 0..=1"
    );
    Ok(())
}

/// Only existing numeric fields have a published representation. The
/// alias carries no alternate value, expression, animation, or executable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublishedField {
    ConstantValue,
    RevealFeather,
}

impl PublishedField {
    fn value(self, kind: GraphNodeKind) -> Option<f32> {
        match (self, kind) {
            (Self::ConstantValue, GraphNodeKind::Constant { value }) => Some(value),
            (Self::RevealFeather, GraphNodeKind::Reveal { feather, .. }) => Some(feather),
            _ => None,
        }
    }

    fn value_mut(self, kind: &mut GraphNodeKind) -> Option<&mut f32> {
        match (self, kind) {
            (Self::ConstantValue, GraphNodeKind::Constant { value }) => Some(value),
            (Self::RevealFeather, GraphNodeKind::Reveal { feather, .. }) => Some(feather),
            _ => None,
        }
    }
}

/// Stable (node ID, field) alias; labels are plain display text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishedParameter {
    pub node: NodeId,
    pub field: PublishedField,
    #[serde(deserialize_with = "read_published_label")]
    pub label: String,
}

impl PublishedParameter {
    fn key(&self) -> (NodeId, PublishedField) {
        (self.node, self.field)
    }
}

/// One linear knot on the normalized seam clock (1000 = virtual endpoint).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishedCurveKey {
    pub at_permille: u16,
    pub value: f32,
}

/// One existing published numeric field, with no separate base value.
/// The real authored static scalar lives in the referenced graph node.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "AnimationWire")]
pub struct PublishedAnimation {
    pub node: NodeId,
    pub field: PublishedField,
    pub keys: Vec<PublishedCurveKey>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnimationWire {
    node: NodeId,
    field: PublishedField,
    #[serde(deserialize_with = "bounded_curve_keys")]
    keys: Vec<PublishedCurveKey>,
}

fn bounded_curve_keys<'de, D: Deserializer<'de>>(
    de: D,
) -> std::result::Result<Vec<PublishedCurveKey>, D::Error> {
    struct CurveKeys;
    impl<'de> Visitor<'de> for CurveKeys {
        type Value = Vec<PublishedCurveKey>;

        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                out,
                "2–{MAX_PUBLISHED_CURVE_KEYS} ordered transition curve keys"
            )
        }

        fn visit_seq<S: SeqAccess<'de>>(
            self,
            mut seq: S,
        ) -> std::result::Result<Self::Value, S::Error> {
            let mut keys =
                Vec::with_capacity(seq.size_hint().unwrap_or(0).min(MAX_PUBLISHED_CURVE_KEYS));
            loop {
                if keys.len() == MAX_PUBLISHED_CURVE_KEYS {
                    if seq.next_element::<IgnoredAny>()?.is_some() {
                        return Err(S::Error::custom(format!(
                            "transition curve exceeds {MAX_PUBLISHED_CURVE_KEYS} keys"
                        )));
                    }
                    break;
                }
                let Some(key) = seq.next_element()? else {
                    break;
                };
                keys.push(key);
            }
            Ok(keys)
        }
    }
    de.deserialize_seq(CurveKeys)
}

impl TryFrom<AnimationWire> for PublishedAnimation {
    type Error = anyhow::Error;

    fn try_from(wire: AnimationWire) -> Result<Self> {
        let animation = Self {
            node: wire.node,
            field: wire.field,
            keys: wire.keys,
        };
        animation.validate()?;
        Ok(animation)
    }
}

impl PublishedAnimation {
    fn target(&self) -> (NodeId, PublishedField) {
        (self.node, self.field)
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.node.0 != 0,
            "transition animation requires an existing published node field"
        );
        ensure!(
            (2..=MAX_PUBLISHED_CURVE_KEYS).contains(&self.keys.len()),
            "transition curve needs 2–{MAX_PUBLISHED_CURVE_KEYS} keys"
        );
        ensure!(
            self.keys.first().is_some_and(|key| key.at_permille == 0)
                && self.keys.last().is_some_and(|key| key.at_permille == 1000)
                && self
                    .keys
                    .windows(2)
                    .all(|pair| pair[0].at_permille < pair[1].at_permille),
            "transition curve key times must increase strictly from 0 to 1000"
        );
        let (max, label) = match self.field {
            PublishedField::RevealFeather => (0.25, "feather"),
            PublishedField::ConstantValue => (1.0, "mix"),
        };
        ensure!(
            self.keys
                .iter()
                .all(|key| key.value.is_finite() && (0.0..=max).contains(&key.value)),
            "transition curve {label} values must be finite in 0..={max}"
        );
        if self.field == PublishedField::ConstantValue {
            ensure!(
                self.keys[0].value == 0.0 && self.keys[self.keys.len() - 1].value == 1.0,
                "transition mix curve must start at value 0 and end at value 1"
            );
        }
        Ok(())
    }

    /// Sample an exact seam ordinal. `frames` is a positive overlap length;
    /// `frame == frames` is the authored endpoint, not a visible seam frame.
    pub fn sample_frame(&self, frame: u64, frames: u64) -> Option<f64> {
        if frames == 0 || frame > frames || self.validate().is_err() {
            return None;
        }
        let at = u128::from(frame) * 1000;
        let frames = u128::from(frames);
        for pair in self.keys.windows(2) {
            let [a, b] = [pair[0], pair[1]];
            let left = u128::from(a.at_permille) * frames;
            let right = u128::from(b.at_permille) * frames;
            if at == left {
                return Some(f64::from(a.value));
            }
            if at == right {
                return Some(f64::from(b.value));
            }
            if at < right {
                // Integer products determine the interval; the only
                // floating division is the within-segment interpolation.
                let t = (at - left) as f64 / (right - left) as f64;
                let start = f64::from(a.value);
                return Some(start + (f64::from(b.value) - start) * t);
            }
        }
        None
    }

    pub fn sample_permille(&self, at: u16) -> Option<f64> {
        self.sample_frame(u64::from(at), 1000)
    }
}

const HOLD_RECT_UNITS: u16 = 10_000;

/// Half-open rectangle in 1/10000 canvas units. These are stored editor
/// coordinates, not source UVs or preview widget pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct HoldRect {
    pub x0: u16,
    pub y0: u16,
    pub x1: u16,
    pub y1: u16,
}

impl HoldRect {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.x0 < self.x1
                && self.y0 < self.y1
                && self.x1 <= HOLD_RECT_UNITS
                && self.y1 <= HOLD_RECT_UNITS,
            "Transition hold needs a nonempty half-open rectangle within 0..={HOLD_RECT_UNITS}"
        );
        Ok(())
    }

    /// The exact [x0, y0, x1, y1] edges on the normalized YUV420 raster.
    /// Each edge floors on the corresponding chroma grid before doubling.
    pub fn pixel_bounds(&self, width: u32, height: u32) -> Result<[u32; 4]> {
        self.validate()?;
        ensure!(
            width > 0 && height > 0 && width % 2 == 0 && height % 2 == 0,
            "Transition hold needs a positive even YUV420 canvas"
        );
        let edge = |unit: u16, dimension: u32| {
            let chroma = u64::from(unit) * u64::from(dimension / 2) / u64::from(HOLD_RECT_UNITS);
            // The validated unit is <= the denominator, so this is <= dimension.
            (2 * chroma) as u32
        };
        let rect = [
            edge(self.x0, width),
            edge(self.y0, height),
            edge(self.x1, width),
            edge(self.y1, height),
        ];
        ensure!(
            rect[0] < rect[2] && rect[1] < rect[3],
            "Transition hold rectangle collapses on this YUV420 canvas"
        );
        Ok(rect)
    }
}

/// A closed, path-free selector. The program renderer obtains the actual
/// first physical outgoing A sample in the overlap; the weight graph remains
/// a same-time A/B baseline and never pretends to evaluate the temporal hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutgoingHold {
    FirstOverlapA { rect: HoldRect },
}

impl OutgoingHold {
    pub const fn rect(self) -> HoldRect {
        match self {
            Self::FirstOverlapA { rect } => rect,
        }
    }

    pub fn validate(&self) -> Result<()> {
        self.rect().validate()
    }
}

// Serde's derived struct decoder accepts positional JSON arrays, including
// for nested structs. The new selector and rectangle are named-only in
// every entry point (preset files, Timeline, BranchStore and Recovery).
fn named_hold_object<'de, D, T>(de: D) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Named<T>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for Named<T> {
        type Value = T;

        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            out.write_str("a named transition hold object")
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> std::result::Result<T, A::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }
    de.deserialize_map(Named(std::marker::PhantomData))
}

impl<'de> Deserialize<'de> for HoldRect {
    fn deserialize<D: Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            x0: u16,
            y0: u16,
            x1: u16,
            y1: u16,
        }

        let Wire { x0, y0, x1, y1 } = named_hold_object(de)?;
        let rect = Self { x0, y0, x1, y1 };
        rect.validate().map_err(D::Error::custom)?;
        Ok(rect)
    }
}

impl<'de> Deserialize<'de> for OutgoingHold {
    fn deserialize<D: Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Kind {
            FirstOverlapA,
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            kind: Kind,
            rect: HoldRect,
        }

        let Wire { kind, rect } = named_hold_object(de)?;
        Ok(match kind {
            Kind::FirstOverlapA => Self::FirstOverlapA { rect },
        })
    }
}

/// Strict .ktransition envelope: v1 plain, v2 static aliases, v3 animated
/// Reveal Feather, v4 Weight Combine, v5 one animated direct A/B Mix, and
/// v6 one outgoing hold wrapped around a static graph v1 A/B baseline.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TransitionPreset {
    pub version: u32,
    pub name: String,
    pub graph: TransitionGraph,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub published: Vec<PublishedParameter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub animation: Option<PublishedAnimation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outgoing_hold: Option<OutgoingHold>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PresetWire {
    version: u32,
    name: String,
    graph: TransitionGraph,
    #[serde(default, deserialize_with = "bounded_published")]
    published: Vec<PublishedParameter>,
    #[serde(default, deserialize_with = "present_animation")]
    animation: Option<PublishedAnimation>,
    #[serde(default, deserialize_with = "present_outgoing_hold")]
    outgoing_hold: Option<OutgoingHold>,
}

fn present_outgoing_hold<'de, D: Deserializer<'de>>(
    de: D,
) -> std::result::Result<Option<OutgoingHold>, D::Error> {
    OutgoingHold::deserialize(de).map(Some)
}

impl<'de> Deserialize<'de> for TransitionPreset {
    fn deserialize<D: Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
        struct Preset;

        impl<'de> Visitor<'de> for Preset {
            type Value = TransitionPreset;

            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("a typed .ktransition preset")
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let wire = PresetWire::deserialize(MapAccessDeserializer::new(map))?;
                TransitionPreset::try_from(wire).map_err(A::Error::custom)
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                // Preserve the five historical fields for legacy positional
                // inputs formerly accepted by serde's derived struct.
                // Neither a v6 version nor a sixth field is positional.
                #[derive(Deserialize)]
                struct Aliases(
                    #[serde(deserialize_with = "bounded_published")] Vec<PublishedParameter>,
                );

                let version = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(0, &self))?;
                if version == OUTGOING_HOLD_PRESET_VERSION {
                    return Err(A::Error::custom(
                        "transition hold v6 requires a named preset object",
                    ));
                }
                let name = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(1, &self))?;
                let graph = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(2, &self))?;
                let published = seq
                    .next_element::<Aliases>()?
                    .map(|Aliases(p)| p)
                    .unwrap_or_default();
                let animation = seq.next_element()?;
                if seq.next_element::<IgnoredAny>()?.is_some() {
                    return Err(A::Error::invalid_length(6, &self));
                }
                TransitionPreset::try_from(PresetWire {
                    version,
                    name,
                    graph,
                    published,
                    animation,
                    outgoing_hold: None,
                })
                .map_err(A::Error::custom)
            }
        }

        de.deserialize_struct(
            "TransitionPreset",
            &[
                "version",
                "name",
                "graph",
                "published",
                "animation",
                "outgoing_hold",
            ],
            Preset,
        )
    }
}

/// Omission means static; null is not a second spelling of omission.
fn present_animation<'de, D: Deserializer<'de>>(
    de: D,
) -> std::result::Result<Option<PublishedAnimation>, D::Error> {
    PublishedAnimation::deserialize(de).map(Some)
}

fn bounded_published<'de, D: Deserializer<'de>>(
    de: D,
) -> std::result::Result<Vec<PublishedParameter>, D::Error> {
    struct Aliases;
    impl<'de> Visitor<'de> for Aliases {
        type Value = Vec<PublishedParameter>;

        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                out,
                "1–{MAX_PUBLISHED_PARAMETERS} published transition parameter aliases"
            )
        }

        fn visit_seq<S: SeqAccess<'de>>(
            self,
            mut seq: S,
        ) -> std::result::Result<Self::Value, S::Error> {
            let mut out =
                Vec::with_capacity(seq.size_hint().unwrap_or(0).min(MAX_PUBLISHED_PARAMETERS));
            loop {
                if out.len() == MAX_PUBLISHED_PARAMETERS {
                    if seq.next_element::<IgnoredAny>()?.is_some() {
                        return Err(S::Error::custom(format!(
                            "transition preset exceeds {MAX_PUBLISHED_PARAMETERS} published aliases"
                        )));
                    }
                    break;
                }
                let Some(alias) = seq.next_element()? else {
                    break;
                };
                out.push(alias);
            }
            if out.is_empty() {
                return Err(S::Error::custom(
                    "omit the published field when no aliases are present",
                ));
            }
            Ok(out)
        }
    }
    de.deserialize_seq(Aliases)
}

impl TryFrom<PresetWire> for TransitionPreset {
    type Error = anyhow::Error;

    fn try_from(wire: PresetWire) -> Result<Self> {
        let preset = Self {
            version: wire.version,
            name: wire.name,
            graph: wire.graph,
            published: wire.published,
            animation: wire.animation,
            outgoing_hold: wire.outgoing_hold,
        };
        preset.validate()?;
        Ok(preset)
    }
}

fn prohibited_label_char(c: char) -> bool {
    // Avoid line-breaking, directional and zero-width formatting in display
    // labels, including controls that might otherwise be removed by trim.
    c.is_control()
        || matches!(
            c,
            '\u{00ad}' | '\u{034f}' | '\u{061c}' | '\u{115f}'..='\u{1160}'
                | '\u{17b4}'..='\u{17b5}' | '\u{180b}'..='\u{180f}'
                | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}' | '\u{ffa0}' | '\u{fff9}'..='\u{fffb}'
                | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e0fff}'
        )
}

fn check_published_label(label: &str) -> Result<()> {
    ensure!(
        !label.is_empty()
            && label.trim() == label
            && label.chars().take(MAX_PUBLISHED_LABEL_CHARS + 1).count() <= MAX_PUBLISHED_LABEL_CHARS
            && !label.chars().any(prohibited_label_char),
        "published parameter label needs 1–{MAX_PUBLISHED_LABEL_CHARS} trimmed characters without controls or hidden formatting"
    );
    Ok(())
}

fn read_published_label<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<String, D::Error> {
    struct Label;
    impl<'de> Visitor<'de> for Label {
        type Value = String;

        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                out,
                "1–{MAX_PUBLISHED_LABEL_CHARS} trimmed display characters"
            )
        }

        fn visit_str<E: serde::de::Error>(self, value: &str) -> std::result::Result<String, E> {
            check_published_label(value).map_err(E::custom)?;
            Ok(value.to_owned())
        }

        fn visit_string<E: serde::de::Error>(
            self,
            value: String,
        ) -> std::result::Result<String, E> {
            check_published_label(&value).map_err(E::custom)?;
            Ok(value)
        }
    }

    de.deserialize_str(Label)
}

fn canonical_published_label(label: String) -> Result<String> {
    let trimmed = label.trim();
    check_published_label(trimmed)?;
    if trimmed.len() == label.len() {
        return Ok(label);
    }
    ensure!(
        !label.chars().any(prohibited_label_char),
        "published parameter label cannot contain controls or hidden formatting"
    );
    Ok(trimmed.to_owned())
}

fn label_key(label: &str) -> String {
    // Locale-independent Unicode caseless label comparison, including common
    // multi-character uppercase mappings (e.g. ß/SS) and final sigma.
    label
        .chars()
        .flat_map(char::to_lowercase)
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .collect()
}

impl TransitionPreset {
    /// Linear left-to-right sweep with a small soft edge.
    pub fn sweep() -> Self {
        Self::reveal("Sweep", GraphEase::Linear, RevealShape::LeftToRight, 0.08)
    }

    /// Smooth iris opening out from the center with a small feather.
    pub fn iris() -> Self {
        Self::reveal("Iris", GraphEase::Smooth, RevealShape::Radial, 0.10)
    }

    /// Ordinary two-source smooth crossfade, ready to opt into measured
    /// Twin Drift on a specific installed seam. The preset contains only
    /// typed graph nodes, never source paths, timestamps or measurements.
    pub fn twin_drift() -> Self {
        Self {
            version: PRESET_VERSION,
            name: "Twin Drift".into(),
            graph: TransitionGraph::crossfade(GraphEase::Smooth),
            published: Vec::new(),
            animation: None,
            outgoing_hold: None,
        }
    }

    /// Editable static midpoint, ready for one exact temporal A/B Mix curve.
    /// No curve is authored and the existing graph v1 / preset v2 suffice.
    pub fn keyframed_mix() -> Self {
        let mut graph = TransitionGraph::crossfade(GraphEase::Linear);
        graph.version = 1;
        graph.nodes[2].kind = GraphNodeKind::Constant { value: 0.5 };
        Self {
            version: PARAMETRIC_PRESET_VERSION,
            name: "Keyframed Mix".into(),
            graph,
            published: vec![PublishedParameter {
                node: NodeId(3),
                field: PublishedField::ConstantValue,
                label: "Mix".into(),
            }],
            animation: None,
            outgoing_hold: None,
        }
    }

    /// Combine two orthogonal soft reveals. Every node and connection is
    /// ordinary editable graph data; the renderer has no preset shortcut.
    pub fn weight_combine(op: WeightCombineOp) -> Self {
        let mut graph = TransitionGraph::crossfade(GraphEase::Linear);
        let a = NodeId(5);
        let b = NodeId(6);
        let combine = NodeId(7);
        let GraphNodeKind::Crossfade {
            a: source_a,
            b: source_b,
            weight: clock,
        } = graph.nodes[3].kind
        else {
            unreachable!("the built-in crossfade has a typed root")
        };
        graph.nodes[3].kind = GraphNodeKind::Crossfade {
            a: source_a,
            b: source_b,
            weight: PortRef::weight(combine),
        };
        graph.nodes.extend([
            GraphNode {
                id: a,
                kind: GraphNodeKind::Reveal {
                    progress: clock,
                    shape: RevealShape::LeftToRight,
                    feather: 0.08,
                },
            },
            GraphNode {
                id: b,
                kind: GraphNodeKind::Reveal {
                    progress: clock,
                    shape: RevealShape::TopToBottom,
                    feather: 0.12,
                },
            },
            GraphNode {
                id: combine,
                kind: GraphNodeKind::WeightCombine {
                    a: PortRef::weight(a),
                    b: PortRef::weight(b),
                    op,
                },
            },
        ]);
        let mut preset = Self {
            version: WEIGHT_COMBINE_PRESET_VERSION,
            name: match op {
                WeightCombineOp::Min => "Weight Min",
                WeightCombineOp::Max => "Weight Max",
            }
            .into(),
            graph,
            published: Vec::new(),
            animation: None,
            outgoing_hold: None,
        };
        preset.sync_graph_envelope();
        preset
    }

    /// Set or explicitly clear a hold without changing the underlying A/B
    /// graph, any aliases or the prior canonical envelope on clear.
    pub fn set_outgoing_hold(&mut self, hold: Option<OutgoingHold>) -> Result<()> {
        self.validate()?;
        if self.outgoing_hold == hold {
            return Ok(());
        }
        self.edit_published(|next| {
            next.outgoing_hold = hold;
            next.version = next.envelope_version();
            Ok(())
        })
    }

    /// Recompute the two wire versions after an explicit graph edit.
    /// Never changes authored nodes or discards aliases, animation or a hold.
    /// The caller must validate the edited candidate before committing it.
    pub fn sync_graph_envelope(&mut self) {
        self.graph.version = if self.graph.has_weight_combine() {
            WEIGHT_COMBINE_GRAPH_VERSION
        } else if self.graph.version == 1
            && !self
                .graph
                .nodes
                .iter()
                .any(|node| matches!(node.kind, GraphNodeKind::Reveal { .. }))
        {
            1
        } else {
            GRAPH_VERSION
        };
        self.version = self.envelope_version();
    }

    fn reveal(name: &str, ease: GraphEase, shape: RevealShape, feather: f32) -> Self {
        let mut graph = TransitionGraph::crossfade(ease);
        let id = NodeId(5);
        let GraphNodeKind::Crossfade { a, b, weight } = graph.nodes[3].kind else {
            unreachable!("the built-in crossfade has a typed root")
        };
        graph.nodes[3].kind = GraphNodeKind::Crossfade {
            a,
            b,
            weight: PortRef::weight(id),
        };
        graph.nodes.push(GraphNode {
            id,
            kind: GraphNodeKind::Reveal {
                progress: weight,
                shape,
                feather,
            },
        });
        Self {
            version: PRESET_VERSION,
            name: name.into(),
            graph,
            published: Vec::new(),
            animation: None,
            outgoing_hold: None,
        }
    }

    /// Publish the existing scalar without modifying it. Only explicit
    /// authoring commands normalize display whitespace; imported labels
    /// and direct in-memory values must already be canonical.
    pub fn publish_parameter(&mut self, mut alias: PublishedParameter) -> Result<()> {
        ensure!(
            self.published.len() < MAX_PUBLISHED_PARAMETERS,
            "transition preset supports at most {MAX_PUBLISHED_PARAMETERS} published aliases"
        );
        alias.label = canonical_published_label(alias.label)?;
        self.edit_published(move |next| {
            next.published.push(alias);
            next.version = next.envelope_version();
            Ok(())
        })
    }

    pub fn unpublish_parameter(&mut self, node: NodeId, field: PublishedField) -> Result<()> {
        self.edit_published(|next| {
            let index = next.published_index(node, field)?;
            next.published.remove(index);
            if next
                .animation
                .as_ref()
                .is_some_and(|curve| curve.target() == (node, field))
            {
                next.animation = None;
            }
            next.version = next.envelope_version();
            Ok(())
        })
    }

    pub fn set_published_value(
        &mut self,
        node: NodeId,
        field: PublishedField,
        value: f32,
    ) -> Result<()> {
        self.edit_published(|next| {
            next.published_index(node, field)?;
            let value_ref = next
                .graph
                .nodes
                .iter_mut()
                .find(|item| item.id == node)
                .and_then(|item| field.value_mut(&mut item.kind))
                .context("published parameter no longer matches its transition node field")?;
            // Entire validated clone, including the expanded cost. In
            // particular, Feather=0 → nonzero can bump the render cost.
            *value_ref = value;
            Ok(())
        })
    }

    pub fn set_published_label(
        &mut self,
        node: NodeId,
        field: PublishedField,
        label: String,
    ) -> Result<()> {
        let label = canonical_published_label(label)?;
        self.edit_published(move |next| {
            let index = next.published_index(node, field)?;
            next.published[index].label = label;
            Ok(())
        })
    }

    /// Cheap editor eligibility for an already checked draft. This tests the
    /// alias, topology and single-curve scope, not the prospective keys or
    /// the fully expanded expression budget; the setter validates those.
    pub fn can_animate_published(&self, node: NodeId, field: PublishedField) -> bool {
        self.outgoing_hold.is_none()
            && self.graph.nodes.len() <= MAX_GRAPH_NODES
            && self.published.len() <= MAX_PUBLISHED_PARAMETERS
            && matches!(self.graph.version, 1 | GRAPH_VERSION)
            && !self.graph.has_weight_combine()
            && self
                .animation
                .as_ref()
                .is_none_or(|curve| curve.target() == (node, field))
            && self.published_value(node, field).is_some()
            && (field == PublishedField::RevealFeather || self.is_direct_ab_mix(node))
    }

    fn is_direct_ab_mix(&self, node: NodeId) -> bool {
        if node.0 == 0 || self.graph.nodes.len() > MAX_GRAPH_NODES {
            return false;
        }
        let kind = |id| {
            self.graph
                .nodes
                .iter()
                .find(|item| item.id == id)
                .map(|item| item.kind)
        };
        let Some(GraphNodeKind::Crossfade { a, b, weight }) = kind(self.graph.output.node) else {
            return false;
        };
        self.graph.output.port == OutputPort::Rgba
            && weight == PortRef::weight(node)
            && matches!(kind(node), Some(GraphNodeKind::Constant { .. }))
            && a.port == OutputPort::Rgba
            && b.port == OutputPort::Rgba
            && matches!(kind(a.node), Some(GraphNodeKind::SourceA))
            && matches!(kind(b.node), Some(GraphNodeKind::SourceB))
    }

    /// Install or clear one curve. Neither operation overwrites the static
    /// node value or moves the alias to another field.
    pub fn set_published_animation(
        &mut self,
        node: NodeId,
        field: PublishedField,
        keys: Option<Vec<PublishedCurveKey>>,
    ) -> Result<()> {
        self.published_index(node, field)?;
        ensure!(
            self.animation
                .as_ref()
                .is_none_or(|curve| curve.target() == (node, field)),
            "another transition field is animated; clear it before changing this field"
        );
        ensure!(
            keys.is_none() || !self.graph.has_weight_combine(),
            "transition presets with Weight Combine do not support animation"
        );
        ensure!(
            keys.is_none() || self.outgoing_hold.is_none(),
            "Сначала снимите удержание A: оно не совмещается с кривой Transition Lab"
        );
        ensure!(
            field != PublishedField::ConstantValue || self.is_direct_ab_mix(node),
            "animated Mix must be the published Constant directly weighting root Crossfade(Source A, Source B)"
        );
        let animation = keys.map(|keys| PublishedAnimation { node, field, keys });
        if let Some(curve) = &animation {
            curve.validate()?;
        }
        self.edit_published(move |next| {
            next.animation = animation;
            next.version = next.envelope_version();
            Ok(())
        })
    }

    fn envelope_version(&self) -> u32 {
        if self.outgoing_hold.is_some() {
            OUTGOING_HOLD_PRESET_VERSION
        } else if self.graph.version == WEIGHT_COMBINE_GRAPH_VERSION {
            WEIGHT_COMBINE_PRESET_VERSION
        } else if let Some(curve) = &self.animation {
            match curve.field {
                PublishedField::RevealFeather => ANIMATED_PRESET_VERSION,
                PublishedField::ConstantValue => ANIMATED_CONSTANT_PRESET_VERSION,
            }
        } else if self.published.is_empty() {
            PRESET_VERSION
        } else {
            PARAMETRIC_PRESET_VERSION
        }
    }

    /// Read the static scalar from the node, even while a curve is active.
    pub fn published_value(&self, node: NodeId, field: PublishedField) -> Option<f32> {
        self.published_index(node, field).ok()?;
        self.graph
            .nodes
            .iter()
            .find(|item| item.id == node)
            .and_then(|item| field.value(item.kind))
    }

    fn published_index(&self, node: NodeId, field: PublishedField) -> Result<usize> {
        self.published
            .iter()
            .position(|entry| entry.key() == (node, field))
            .context("transition node field is not published")
    }

    fn edit_published(&mut self, apply: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        // Public editing types make it possible to construct an oversized
        // invalid value directly. Do not clone it before checking the bounds.
        ensure!(
            self.graph.nodes.len() <= MAX_GRAPH_NODES
                && self.name.len() <= MAX_PRESET_NAME_CHARS * 4
                && self.published.len() <= MAX_PUBLISHED_PARAMETERS
                && self
                    .animation
                    .as_ref()
                    .is_none_or(|curve| curve.keys.len() <= MAX_PUBLISHED_CURVE_KEYS)
                && self
                    .published
                    .iter()
                    .all(|p| p.label.len() <= MAX_PUBLISHED_LABEL_CHARS * 4),
            "transition preset exceeds its bound before editing published parameters"
        );
        let mut next = self.clone();
        apply(&mut next)?;
        next.validate()?;
        *self = next;
        Ok(())
    }

    fn check_published(&self, reachable: &[bool; MAX_GRAPH_NODES]) -> Result<()> {
        let mut identities = BTreeSet::new();
        let mut names = BTreeSet::new();
        for alias in &self.published {
            ensure!(
                alias.node.0 != 0,
                "published transition node ID 0 is reserved"
            );
            ensure!(
                identities.insert(alias.key()),
                "transition node {} field is published more than once",
                alias.node.0
            );
            check_published_label(&alias.label)?;
            ensure!(
                names.insert(label_key(&alias.label)),
                "published transition parameter labels must be distinct (ignoring case)"
            );
            let index = self
                .graph
                .nodes
                .iter()
                .position(|node| node.id == alias.node)
                .with_context(|| {
                    format!("published transition node {} does not exist", alias.node.0)
                })?;
            ensure!(
                reachable[index] && alias.field.value(self.graph.nodes[index].kind).is_some(),
                "published transition node {} must be reachable and expose the matching scalar field",
                alias.node.0
            );
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        self.render_complexity().map(|_| ())
    }

    /// Validate both reachable video inputs and the graph's stateless
    /// expression budget before import, save, apply or render. The renderer
    /// may also use this cost to bound total pixel work for a whole export.
    pub fn render_complexity(&self) -> Result<u32> {
        ensure!(
            matches!(self.version, PRESET_VERSION | PARAMETRIC_PRESET_VERSION | ANIMATED_PRESET_VERSION | WEIGHT_COMBINE_PRESET_VERSION | ANIMATED_CONSTANT_PRESET_VERSION | OUTGOING_HOLD_PRESET_VERSION),
            "unsupported .ktransition version {}; supported versions are 1–{OUTGOING_HOLD_PRESET_VERSION}",
            self.version
        );
        ensure!(
            (self.version == OUTGOING_HOLD_PRESET_VERSION) == self.outgoing_hold.is_some(),
            ".ktransition v{OUTGOING_HOLD_PRESET_VERSION} requires an outgoing hold and vice versa"
        );
        ensure!(
            self.version == self.envelope_version(),
            ".ktransition requires v{PRESET_VERSION} without aliases, v{PARAMETRIC_PRESET_VERSION} with static aliases, v{ANIMATED_PRESET_VERSION} with one Feather curve, v{WEIGHT_COMBINE_PRESET_VERSION} with Weight Combine, or v{ANIMATED_CONSTANT_PRESET_VERSION} with one Mix curve"
        );
        if let Some(hold) = &self.outgoing_hold {
            hold.validate()?;
            ensure!(
                self.graph.version == 1 && self.animation.is_none(),
                "Для удержания A нужен обычный статический граф v1 без анимации и Weight Combine"
            );
        }
        ensure!(
            self.version != WEIGHT_COMBINE_PRESET_VERSION || self.animation.is_none(),
            "transition presets with Weight Combine do not support animation"
        );
        ensure!(
            self.published.len() <= MAX_PUBLISHED_PARAMETERS,
            "transition preset exceeds {MAX_PUBLISHED_PARAMETERS} published aliases"
        );
        ensure!(
            !self.name.trim().is_empty()
                && self.name.chars().take(MAX_PRESET_NAME_CHARS + 1).count()
                    <= MAX_PRESET_NAME_CHARS
                && !self.name.chars().any(char::is_control),
            "transition preset needs 1–{MAX_PRESET_NAME_CHARS} name characters without controls"
        );
        let graph = self.graph.check()?;
        let used = graph.reachable();
        self.check_published(&used)?;
        let animated = self
            .animation
            .as_ref()
            .map(|curve| -> Result<_> {
                curve.validate()?;
                // A validated published alias already points at a reachable
                // node of the matching kind. Do not infer or repair a target.
                self.published_index(curve.node, curve.field)
                    .context("transition curve must target a published node field")?;
                ensure!(
                    curve.field != PublishedField::ConstantValue || self.is_direct_ab_mix(curve.node),
                    "animated Mix must be the published Constant directly weighting root Crossfade(Source A, Source B)"
                );
                let index = self
                    .graph
                    .nodes
                    .iter()
                    .position(|node| node.id == curve.node)
                    .context("transition curve node is missing")?;
                Ok((index, curve.field, curve.keys.len() as u32))
            })
            .transpose()?;
        let mut a = false;
        let mut b = false;
        for (&op, active) in graph.ops.iter().zip(used) {
            a |= active && matches!(op, Op::SourceA);
            b |= active && matches!(op, Op::SourceB);
        }
        ensure!(
            a && b,
            "transition preset output must reach both Source A and Source B"
        );
        let cost = graph.expanded_render_cost(animated);
        ensure!(
            cost <= MAX_PRESET_RENDER_COST,
            "transition preset stateless render cost {cost} exceeds {MAX_PRESET_RENDER_COST}; simplify the reachable graph"
        );
        Ok(cost)
    }

    pub fn load(path: &Path) -> Result<Self> {
        check_preset_extension(path)?;
        let metadata = fs::symlink_metadata(path).context("cannot inspect .ktransition file")?;
        ensure!(
            metadata.is_file() && metadata.len() <= MAX_PRESET_JSON_BYTES as u64,
            "expected a regular .ktransition file of at most 64 KiB"
        );
        let file = File::open(path).context("cannot open .ktransition file")?;
        ensure!(
            file.metadata()?.is_file(),
            "expected a regular .ktransition file"
        );
        let mut bytes = Vec::new();
        BufReader::new(file)
            .take(MAX_PRESET_JSON_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .context("cannot read .ktransition file")?;
        ensure!(
            bytes.len() <= MAX_PRESET_JSON_BYTES,
            "transition preset exceeds 64 KiB"
        );
        serde_json::from_slice(&bytes).context("invalid .ktransition JSON")
    }

    /// Stage the entire file beside the requested destination and publish
    /// without overwriting an existing file or following a destination link.
    pub fn save_new(&self, path: &Path) -> Result<()> {
        check_preset_extension(path)?;
        self.validate()?;
        let path = std::path::absolute(path).context("invalid .ktransition path")?;
        let parent = path
            .parent()
            .context(".ktransition requires a parent directory")?;
        let mut bytes =
            serde_json::to_vec_pretty(self).context("cannot encode .ktransition JSON")?;
        bytes.push(b'\n');
        ensure!(
            bytes.len() <= MAX_PRESET_JSON_BYTES,
            "transition preset exceeds 64 KiB"
        );
        let mut staged =
            tempfile::NamedTempFile::new_in(parent).context("cannot stage .ktransition file")?;
        staged
            .write_all(&bytes)
            .context("cannot write .ktransition file")?;
        staged
            .as_file()
            .sync_all()
            .context("cannot sync .ktransition file")?;
        staged.persist_noclobber(&path).with_context(|| {
            format!(
                "cannot publish {} without replacing an existing entry",
                path.display()
            )
        })?;
        Ok(())
    }
}

fn check_preset_extension(path: &Path) -> Result<()> {
    ensure!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("ktransition")),
        "transition preset needs a .ktransition extension"
    );
    Ok(())
}

impl Checked {
    fn expanded_render_cost(&self, animated: Option<(usize, PublishedField, u32)>) -> u32 {
        let mut costs = [0_u32; MAX_GRAPH_NODES];
        for &idx in &self.order {
            let keys = |field| {
                animated
                    .filter(|&(target, animated_field, _)| target == idx && animated_field == field)
                    .map(|(_, _, count)| count)
            };
            costs[idx] = match self.ops[idx] {
                Op::Constant(_) if keys(PublishedField::ConstantValue).is_some() => {
                    // A/B root expands the exact rational curve once.
                    let count = keys(PublishedField::ConstantValue).expect("animated Constant");
                    8 + 2 * (count - 2)
                }
                Op::SourceA | Op::SourceB | Op::Constant(_) | Op::Progress(GraphEase::Linear) => 1,
                Op::Progress(GraphEase::Smooth) => 4,
                Op::Reveal {
                    progress,
                    shape,
                    feather,
                } => {
                    let distance = if shape == RevealShape::Radial { 8 } else { 0 };
                    if let Some(keys) = keys(PublishedField::RevealFeather) {
                        // Charge both hard/soft expression branches, including
                        // seven textual progress copies and three evaluations
                        // of the bounded piecewise curve. Even all-zero keys
                        // have the dynamic worst-case budget. Each parent that
                        // expands this Reveal inherits the full charge.
                        let radial = if shape == RevealShape::Radial { 12 } else { 0 };
                        (56_u32 + 12 * (keys - 2) + radial)
                            .saturating_add(costs[progress].saturating_mul(7))
                    } else {
                        let band = if feather == 0.0 { 8_u32 } else { 16 };
                        (band + distance).saturating_add(costs[progress].saturating_mul(2))
                    }
                }
                Op::WeightCombine { a, b, .. } => {
                    1_u32.saturating_add(costs[a]).saturating_add(costs[b])
                }
                Op::Crossfade { a, b, weight } => match (self.ops[a], self.ops[b]) {
                    (Op::SourceA, Op::SourceB) | (Op::SourceB, Op::SourceA) => {
                        costs[weight].saturating_add(2)
                    }
                    (Op::SourceA, Op::SourceA) | (Op::SourceB, Op::SourceB) => costs[a],
                    _ => 4_u32
                        .saturating_add(costs[a])
                        .saturating_add(costs[b])
                        .saturating_add(costs[weight].saturating_mul(2)),
                },
            };
        }
        costs[self.output]
    }

    fn reachable(&self) -> [bool; MAX_GRAPH_NODES] {
        let mut active = [false; MAX_GRAPH_NODES];
        active[self.output] = true;
        for &idx in self.order.iter().rev() {
            if active[idx] {
                for dep in self.ops[idx].dependencies() {
                    active[dep] = true;
                }
            }
        }
        active
    }
}

impl CompiledGraph {
    fn b_weight(&self, progress: f64, u: f64, v: f64) -> f64 {
        let mut values = [0.0; MAX_GRAPH_NODES];
        for &(idx, op) in &self.steps {
            values[idx] = match op {
                Op::SourceA => 0.0,
                Op::SourceB => 1.0,
                Op::Progress(ease) => ease.evaluate(progress),
                Op::Constant(value) => value,
                Op::Reveal {
                    progress,
                    shape,
                    feather,
                } => shape.weight(values[progress], feather, u, v),
                Op::WeightCombine { a, b, op } => match op {
                    WeightCombineOp::Min => values[a].min(values[b]),
                    WeightCombineOp::Max => values[a].max(values[b]),
                },
                Op::Crossfade { a, b, weight } => {
                    let w = values[weight];
                    values[a] * (1.0 - w) + values[b] * w
                }
            };
        }
        values[self.output].clamp(0.0, 1.0)
    }

    /// The equivalent B weight at a zero-based output pixel. Useful as a
    /// production-renderer oracle without reproducing frame allocation.
    pub fn weight_at(&self, width: u32, height: u32, x: u32, y: u32, progress: f64) -> Result<f64> {
        frame_bytes(width, height)?;
        ensure!(
            x < width && y < height,
            "transition pixel lies outside the frame"
        );
        normalized(progress).context("transition progress")?;
        Ok(self.b_weight(
            progress,
            unit_coordinate(x, width),
            unit_coordinate(y, height),
        ))
    }

    /// Evaluate a single-pixel canvas. For spatial reveals its sample is at
    /// (0.5, 0.5). Use weight_at or render_frame for a larger canvas.
    pub fn render_pixel(&self, a: [u8; 4], b: [u8; 4], progress: f64) -> Result<[u8; 4]> {
        normalized(progress).context("transition progress")?;
        let w = self.b_weight(progress, 0.5, 0.5);
        let keep = 1.0 - w;
        Ok(std::array::from_fn(|i| mix_byte(a[i], b[i], keep, w)))
    }

    /// Each frame must have the one supplied extent, densely packed as
    /// RGBA8. Allocates one output buffer only after validating all arguments.
    pub fn render_frame(
        &self,
        width: u32,
        height: u32,
        progress: f64,
        a: &[u8],
        b: &[u8],
    ) -> Result<Vec<u8>> {
        let bytes = validate_inputs(width, height, a, b)?;
        normalized(progress).context("transition progress")?;
        let mut out = Vec::new();
        out.try_reserve_exact(bytes)
            .context("cannot allocate transition frame")?;
        out.resize(bytes, 0);
        self.blend(width, height, progress, a, b, &mut out);
        Ok(out)
    }

    /// With invalid time, extent, or buffer length, `out` remains untouched.
    pub fn render_into(
        &self,
        width: u32,
        height: u32,
        progress: f64,
        a: &[u8],
        b: &[u8],
        out: &mut [u8],
    ) -> Result<()> {
        let bytes = validate_inputs(width, height, a, b)?;
        ensure!(
            out.len() == bytes,
            "transition output must have exactly {bytes} RGBA8 bytes"
        );
        normalized(progress).context("transition progress")?;
        self.blend(width, height, progress, a, b, out);
        Ok(())
    }

    fn blend(&self, width: u32, height: u32, progress: f64, a: &[u8], b: &[u8], out: &mut [u8]) {
        if !self.spatial {
            blend_frame(a, b, self.b_weight(progress, 0.5, 0.5), out);
            return;
        }
        let stride = width as usize * 4;
        for (y, ((dst, a), b)) in out
            .chunks_exact_mut(stride)
            .zip(a.chunks_exact(stride))
            .zip(b.chunks_exact(stride))
            .enumerate()
        {
            let v = unit_coordinate(y as u32, height);
            for (x, ((dst, a), b)) in dst
                .chunks_exact_mut(4)
                .zip(a.chunks_exact(4))
                .zip(b.chunks_exact(4))
                .enumerate()
            {
                let w = self.b_weight(progress, unit_coordinate(x as u32, width), v);
                blend_frame(a, b, w, dst);
            }
        }
    }
}

fn unit_coordinate(pixel: u32, extent: u32) -> f64 {
    (f64::from(pixel) + 0.5) / f64::from(extent)
}

fn frame_bytes(width: u32, height: u32) -> Result<usize> {
    ensure!(
        (1..=MAX_FRAME_DIMENSION).contains(&width) && (1..=MAX_FRAME_DIMENSION).contains(&height),
        "transition frame dimensions must be in 1..={MAX_FRAME_DIMENSION}"
    );
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .context("transition frame extent overflows")?;
    ensure!(
        pixels <= MAX_FRAME_PIXELS,
        "transition frame exceeds {MAX_FRAME_PIXELS} pixels"
    );
    pixels
        .checked_mul(4)
        .context("transition frame byte extent overflows")
}

fn validate_inputs(width: u32, height: u32, a: &[u8], b: &[u8]) -> Result<usize> {
    let bytes = frame_bytes(width, height)?;
    ensure!(
        a.len() == bytes && b.len() == bytes,
        "transition sources must both have exactly {bytes} RGBA8 bytes at {width}×{height}"
    );
    Ok(bytes)
}

fn mix_byte(a: u8, b: u8, keep: f64, w: f64) -> u8 {
    (f64::from(a) * keep + f64::from(b) * w).round() as u8
}

fn blend_frame(a: &[u8], b: &[u8], w: f64, out: &mut [u8]) {
    if w == 0.0 {
        out.copy_from_slice(a);
    } else if w == 1.0 {
        out.copy_from_slice(b);
    } else {
        let keep = 1.0 - w;
        for ((dst, &a), &b) in out.iter_mut().zip(a).zip(b) {
            *dst = mix_byte(a, b, keep, w);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_rgba_frames_use_straight_encoded_color_and_exact_endpoints() {
        let linear = TransitionGraph::crossfade(GraphEase::Linear)
            .compile()
            .unwrap();
        let smooth = TransitionGraph::crossfade(GraphEase::Smooth)
            .compile()
            .unwrap();
        let a = [10, 100, 200, 40, 255, 0, 0, 0];
        let b = [50, 180, 0, 240, 0, 255, 0, 255];
        assert_eq!(linear.render_frame(2, 1, 0.0, &a, &b).unwrap(), a);
        assert_eq!(smooth.render_frame(2, 1, 1.0, &a, &b).unwrap(), b);
        assert_eq!(
            linear.render_frame(2, 1, 0.25, &a, &b).unwrap(),
            [20, 120, 150, 90, 191, 64, 0, 64]
        );
        assert_eq!(
            smooth.render_frame(2, 1, 0.25, &a, &b).unwrap(),
            [16, 113, 169, 71, 215, 40, 0, 40]
        );
        // A transparent red still contributes RGB. This is intentionally not
        // premultiplied or linear-light blending, and alpha is interpolated.
        assert_eq!(
            linear
                .render_pixel([255, 0, 0, 0], [0, 255, 0, 255], 0.5)
                .unwrap(),
            [128, 128, 0, 128]
        );
    }

    #[test]
    fn versioned_json_and_out_of_order_nested_dag_are_deterministic() {
        let mut graph = TransitionGraph::crossfade(GraphEase::Linear);
        graph.nodes.push(GraphNode {
            id: NodeId(60),
            kind: GraphNodeKind::Constant { value: 0.25 },
        });
        graph.nodes.push(GraphNode {
            id: NodeId(51),
            kind: GraphNodeKind::Crossfade {
                a: PortRef::rgba(NodeId(4)),
                b: PortRef::rgba(NodeId(2)),
                weight: PortRef::weight(NodeId(60)),
            },
        });
        graph.output = PortRef::rgba(NodeId(51));
        let document = graph.to_json().unwrap();
        assert_eq!(TransitionGraph::from_json(document).unwrap(), graph);
        let mut reordered = graph.clone();
        reordered.nodes.reverse();
        let a = [0, 160, 200, 255];
        let b = [160, 0, 40, 255];
        let expected = [100, 60, 100, 255]; // B weight is 0.5 * 0.75 + 0.25.
        assert_eq!(
            graph.compile().unwrap().render_pixel(a, b, 0.5).unwrap(),
            expected
        );
        assert_eq!(
            reordered
                .compile()
                .unwrap()
                .render_pixel(a, b, 0.5)
                .unwrap(),
            expected
        );
    }

    #[test]
    fn rejects_invalid_ids_references_ports_controls_and_disconnected_cycles() {
        let good = TransitionGraph::crossfade(GraphEase::Linear);
        let make = |id, a, b, weight| GraphNode {
            id: NodeId(id),
            kind: GraphNodeKind::Crossfade {
                a: PortRef::rgba(NodeId(a)),
                b: PortRef::rgba(NodeId(b)),
                weight: PortRef::weight(NodeId(weight)),
            },
        };
        let mut broken = good.clone();
        broken
            .nodes
            .extend([make(800, 801, 1, 3), make(801, 800, 2, 3)]);
        assert!(format!("{:#}", broken.compile().unwrap_err()).contains("cycle"));
        let mut broken = good.clone();
        broken.nodes[3] = make(4, 99, 2, 3);
        assert!(
            format!("{:#}", broken.validate().unwrap_err()).contains("missing transition node 99")
        );
        let mut broken = good.clone();
        broken.nodes[3] = make(4, 1, 2, 1);
        assert!(format!("{:#}", broken.validate().unwrap_err()).contains("emits Rgba"));
        let mut broken = good.clone();
        broken.output = PortRef::weight(NodeId(3));
        assert!(broken.to_json().is_err());
        let mut broken = good.clone();
        broken.nodes[1].id = good.nodes[0].id;
        assert!(broken.validate().is_err());
        let mut broken = good.clone();
        broken.nodes[1].id = NodeId(0);
        assert!(broken.validate().is_err());
        for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.01, 1.01] {
            let mut broken = good.clone();
            broken.nodes[2].kind = GraphNodeKind::Constant { value };
            assert!(broken.validate().is_err());
        }
    }

    #[test]
    fn strict_deserialization_rejects_unknown_content_cycles_and_oversize() {
        let mut v = serde_json::to_value(TransitionGraph::crossfade(GraphEase::Smooth)).unwrap();
        v["version"] = serde_json::json!(GRAPH_VERSION + 1);
        assert!(serde_json::from_value::<TransitionGraph>(v.clone()).is_err());
        v["version"] = serde_json::json!(GRAPH_VERSION);
        v["nodes"][0]["kind"]["type"] = serde_json::json!("custom_shader");
        assert!(serde_json::from_value::<TransitionGraph>(v.clone()).is_err());
        v["nodes"][0]["kind"]["type"] = serde_json::json!("source_a");
        v["nodes"][0]["kind"]["filename"] = serde_json::json!("unused");
        assert!(serde_json::from_value::<TransitionGraph>(v.clone()).is_err());
        v["nodes"][0]["kind"]
            .as_object_mut()
            .unwrap()
            .remove("filename");
        v["nodes"][3]["kind"]["a"]["node"] = serde_json::json!(4);
        assert!(serde_json::from_value::<TransitionGraph>(v.clone()).is_err());
        v["nodes"][3]["kind"]["a"]["node"] = serde_json::json!(1);
        let nodes = v["nodes"].as_array_mut().unwrap();
        for id in 5..=MAX_GRAPH_NODES {
            nodes.push(serde_json::json!({"id": id, "kind": {"type":"constant", "value":0.0}}));
        }
        assert!(serde_json::from_value::<TransitionGraph>(v.clone()).is_ok());
        v["nodes"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"id":999, "kind":{"type":"source_a"}}));
        assert!(serde_json::from_value::<TransitionGraph>(v).is_err());
        assert!(TransitionGraph::from_json(vec![b' '; MAX_GRAPH_JSON_BYTES + 1]).is_err());
    }

    #[test]
    fn v1_loads_unchanged_and_reveal_requires_v2() {
        let v1 = br#"{
            "version":1,"nodes":[
                {"id":1,"kind":{"type":"source_a"}},
                {"id":2,"kind":{"type":"source_b"}},
                {"id":3,"kind":{"type":"progress","ease":"linear"}},
                {"id":4,"kind":{"type":"crossfade",
                    "a":{"node":1,"port":"rgba"},"b":{"node":2,"port":"rgba"},
                    "weight":{"node":3,"port":"weight"}}}
            ],"output":{"node":4,"port":"rgba"}
        }"#;
        let old = TransitionGraph::from_json(v1).unwrap();
        assert_eq!(old.version, 1);
        assert_eq!(
            old.compile().unwrap().weight_at(4, 3, 1, 2, 0.25).unwrap(),
            0.25
        );
        assert_eq!(
            TransitionGraph::from_json(old.to_json().unwrap()).unwrap(),
            old
        );
        let mut preset = TransitionPreset::sweep();
        preset.graph.version = 1;
        assert!(TransitionGraph::from_json(serde_json::to_vec(&preset.graph).unwrap()).is_err());
        preset.graph = old;
        assert_eq!(preset.render_complexity().unwrap(), 3);
    }

    fn reveal_graph(shape: RevealShape, feather: f32, ease: GraphEase) -> TransitionGraph {
        let mut preset = TransitionPreset::reveal("Fixture", ease, shape, feather);
        preset.graph.nodes.reverse();
        preset.graph
    }

    #[test]
    fn each_reveal_checks_pixel_centers_hard_threshold_and_true_endpoints() {
        for (shape, first, last) in [
            (RevealShape::LeftToRight, (0, 0), (3, 0)),
            (RevealShape::RightToLeft, (3, 0), (0, 0)),
            (RevealShape::TopToBottom, (0, 0), (0, 3)),
            (RevealShape::BottomToTop, (0, 3), (0, 0)),
            (RevealShape::Diagonal, (0, 0), (3, 3)),
            (RevealShape::Radial, (1, 1), (3, 3)),
        ] {
            let g = reveal_graph(shape, 0.0, GraphEase::Linear)
                .compile()
                .unwrap();
            assert_eq!(
                g.weight_at(4, 4, first.0, first.1, 0.40).unwrap(),
                1.0,
                "{shape:?}"
            );
            assert_eq!(
                g.weight_at(4, 4, last.0, last.1, 0.40).unwrap(),
                0.0,
                "{shape:?}"
            );
            for y in 0..5 {
                for x in 0..3 {
                    assert_eq!(g.weight_at(3, 5, x, y, 0.0).unwrap(), 0.0);
                    assert_eq!(g.weight_at(3, 5, x, y, 1.0).unwrap(), 1.0);
                }
            }
        }
        let g = reveal_graph(RevealShape::LeftToRight, 0.0, GraphEase::Linear)
            .compile()
            .unwrap();
        assert_eq!(g.weight_at(4, 2, 1, 0, 0.374).unwrap(), 0.0);
        assert_eq!(g.weight_at(4, 2, 1, 0, 0.375).unwrap(), 1.0);
    }

    #[test]
    fn feather_and_shared_spatial_weights_produce_true_intermediate_pixels() {
        let mut graph = reveal_graph(RevealShape::LeftToRight, 0.125, GraphEase::Linear);
        let g = graph.compile().unwrap();
        // p=.416: p*1.25=.52. The pixel centers are .125/.375/.625/.875.
        // At x=1, t=(.52-.375)/.25=.58, then smoothstep=.618976.
        let w = g.weight_at(4, 1, 1, 0, 0.416).unwrap();
        assert!((w - 0.618_976).abs() < 1e-12);
        let a = [0, 20, 200, 80].repeat(4);
        let b = [200, 120, 0, 180].repeat(4);
        let output = g.render_frame(4, 1, 0.416, &a, &b).unwrap();
        assert_eq!(
            output,
            [200, 120, 0, 180, 124, 82, 76, 142, 0, 20, 200, 80, 0, 20, 200, 80]
        );
        let mut dest = [77; 16];
        assert!(g.render_into(4, 1, f64::NAN, &a, &b, &mut dest).is_err());
        assert_eq!(dest, [77; 16]);
        assert!(g.weight_at(4, 1, 4, 0, 0.4).is_err());
        assert!(g.weight_at(4, 1, 0, 1, 0.4).is_err());

        graph.nodes.push(GraphNode {
            id: NodeId(9),
            kind: GraphNodeKind::Crossfade {
                a: graph.output,
                b: PortRef::rgba(NodeId(2)),
                weight: PortRef::weight(NodeId(5)),
            },
        });
        graph.output = PortRef::rgba(NodeId(9));
        let nested = graph
            .compile()
            .unwrap()
            .weight_at(4, 1, 1, 0, 0.416)
            .unwrap();
        assert!((nested - (w * (1.0 - w) + w)).abs() < 1e-12);
    }

    #[test]
    fn reveal_rejects_bad_ports_ranges_cycles_and_unknown_shape() {
        for invalid in [f32::NAN, f32::INFINITY, -0.01, 0.2501] {
            assert!(
                reveal_graph(RevealShape::Radial, invalid, GraphEase::Linear)
                    .validate()
                    .is_err()
            );
        }
        for progress in [
            PortRef::weight(NodeId(5)),
            PortRef::weight(NodeId(1)),
            PortRef::rgba(NodeId(3)),
            PortRef::weight(NodeId(999)),
        ] {
            let mut graph = TransitionPreset::sweep().graph;
            graph.nodes[4].kind = GraphNodeKind::Reveal {
                progress,
                shape: RevealShape::Diagonal,
                feather: 0.0,
            };
            assert!(graph.validate().is_err());
        }
        let mut v = serde_json::to_value(TransitionPreset::iris()).unwrap();
        v["graph"]["nodes"][4]["kind"]["shape"] = serde_json::json!("load_texture");
        assert!(serde_json::from_value::<TransitionPreset>(v).is_err());
    }

    #[test]
    fn presets_validate_the_active_output_and_bound_shared_expansion() {
        let mut disconnected = TransitionPreset::sweep();
        disconnected.graph.output = PortRef::rgba(NodeId(1));
        assert!(disconnected.graph.validate().is_ok());
        assert!(disconnected
            .validate()
            .unwrap_err()
            .to_string()
            .contains("both Source"));

        let mut shared = TransitionPreset::sweep();
        assert_eq!(shared.render_complexity().unwrap(), 20);
        assert_eq!(TransitionPreset::iris().render_complexity().unwrap(), 34);
        let weight = PortRef::weight(NodeId(5));
        for id in 6..=8 {
            let output = shared.graph.output;
            shared.graph.nodes.push(GraphNode {
                id: NodeId(id),
                kind: GraphNodeKind::Crossfade {
                    a: output,
                    b: output,
                    weight,
                },
            });
            shared.graph.output = PortRef::rgba(NodeId(id));
        }
        assert!(shared.graph.validate().is_ok());
        assert!(shared
            .validate()
            .unwrap_err()
            .to_string()
            .contains("stateless render cost"));
        let doc = serde_json::to_vec(&shared).unwrap();
        assert!(serde_json::from_slice::<TransitionPreset>(&doc).is_err());
        // Unreachable oversized expansions do not consume the render budget.
        // They still undergo strict type/cycle checking.
        shared.graph.output = PortRef::rgba(NodeId(4));
        assert_eq!(shared.render_complexity().unwrap(), 20);
        shared.graph.nodes.last_mut().unwrap().kind = GraphNodeKind::Crossfade {
            a: PortRef::rgba(NodeId(8)),
            b: PortRef::rgba(NodeId(2)),
            weight,
        };
        assert!(shared.validate().is_err());
    }

    #[test]
    fn preset_files_are_closed_bounded_and_published_without_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Demo.KTRANSITION");
        let mut preset = TransitionPreset::iris();
        preset.name = "Радиальная диафрагма".into();
        preset.save_new(&path).unwrap();
        let before = fs::read(&path).unwrap();
        assert_eq!(TransitionPreset::load(&path).unwrap(), preset);
        assert!(TransitionPreset::sweep().save_new(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        let bad = dir.path().join("bad.ktransition");
        let mut document = serde_json::to_value(&preset).unwrap();
        document["script"] = serde_json::json!("not permitted");
        fs::write(&bad, serde_json::to_vec(&document).unwrap()).unwrap();
        assert!(TransitionPreset::load(&bad).is_err());
        document.as_object_mut().unwrap().remove("script");
        document["version"] = serde_json::json!(PRESET_VERSION + 1);
        fs::write(&bad, serde_json::to_vec(&document).unwrap()).unwrap();
        assert!(TransitionPreset::load(&bad).is_err());
        document["version"] = serde_json::json!(PRESET_VERSION);
        document["name"] = serde_json::json!("a\nb");
        fs::write(&bad, serde_json::to_vec(&document).unwrap()).unwrap();
        assert!(TransitionPreset::load(&bad).is_err());
        fs::write(&bad, vec![b' '; MAX_PRESET_JSON_BYTES + 1]).unwrap();
        assert!(TransitionPreset::load(&bad).is_err());
        assert!(preset.save_new(&dir.path().join("preset.json")).is_err());
        assert!(TransitionPreset::load(dir.path()).is_err());
        for name in ["".into(), " ".into(), "я".repeat(MAX_PRESET_NAME_CHARS + 1)] {
            preset.name = name;
            assert!(preset.validate().is_err());
        }
        #[cfg(unix)]
        {
            let symlink = dir.path().join("link.ktransition");
            std::os::unix::fs::symlink(&path, &symlink).unwrap();
            assert!(TransitionPreset::load(&symlink).is_err());
            assert!(TransitionPreset::sweep().save_new(&symlink).is_err());
            assert_eq!(fs::read(&path).unwrap(), before);
        }
    }

    fn published_alias(node: u16, field: PublishedField, label: &str) -> PublishedParameter {
        PublishedParameter {
            node: NodeId(node),
            field,
            label: label.into(),
        }
    }

    fn constant_preset() -> TransitionPreset {
        let mut preset = TransitionPreset::twin_drift();
        preset.graph.version = 1;
        preset.graph.nodes[2].kind = GraphNodeKind::Constant { value: 0.25 };
        preset
    }

    #[test]
    fn published_constant_writes_canonical_node_across_reordering_and_unpublish() {
        use PublishedField::ConstantValue;
        let mut preset = constant_preset();
        let plain = preset.graph.clone();
        assert!(preset
            .set_published_value(NodeId(3), ConstantValue, 0.5)
            .is_err());
        assert_eq!(preset.published_value(NodeId(3), ConstantValue), None);
        preset
            .publish_parameter(published_alias(3, ConstantValue, "  Доля кадра B  "))
            .unwrap();
        assert_eq!(preset.version, PARAMETRIC_PRESET_VERSION);
        assert_eq!(preset.graph, plain);
        assert_eq!(preset.published[0].label, "Доля кадра B");
        assert_eq!(preset.published_value(NodeId(3), ConstantValue), Some(0.25));

        preset.graph.nodes.reverse();
        preset
            .set_published_value(NodeId(3), ConstantValue, 0.75)
            .unwrap();
        assert_eq!(preset.graph.version, 1);
        let pixel = |p: &TransitionPreset| {
            p.graph
                .compile()
                .unwrap()
                .render_pixel([0, 30, 90, 40], [200, 50, 10, 200], 0.37)
                .unwrap()
        };
        assert_eq!(pixel(&preset), [150, 45, 30, 160]);
        preset
            .graph
            .nodes
            .iter_mut()
            .find(|node| node.id == NodeId(3))
            .unwrap()
            .kind = GraphNodeKind::Constant { value: 0.5 };
        assert_eq!(preset.published_value(NodeId(3), ConstantValue), Some(0.5));
        assert_eq!(pixel(&preset), [100, 40, 50, 120]);

        let saved = preset.clone();
        for invalid in [f32::NAN, f32::INFINITY, -0.01, 1.0001] {
            assert!(preset
                .set_published_value(NodeId(3), ConstantValue, invalid)
                .is_err());
            assert_eq!(preset, saved);
        }
        preset
            .set_published_label(NodeId(3), ConstantValue, "New label ".into())
            .unwrap();
        assert_eq!(preset.published[0].label, "New label");
        assert_eq!(preset.graph, saved.graph);
        preset
            .unpublish_parameter(NodeId(3), ConstantValue)
            .unwrap();
        assert_eq!(preset.version, PRESET_VERSION);
        assert_eq!(preset.graph, saved.graph);
        assert_eq!(pixel(&preset), [100, 40, 50, 120]);
        assert_eq!(preset.published_value(NodeId(3), ConstantValue), None);
        assert!(preset
            .unpublish_parameter(NodeId(3), ConstantValue)
            .is_err());
    }

    #[test]
    fn published_feather_affects_only_existing_reveal_and_stages_cost_increases() {
        use PublishedField::RevealFeather;
        let mut preset = TransitionPreset::sweep();
        preset
            .publish_parameter(published_alias(5, RevealFeather, "Feather"))
            .unwrap();
        let before = preset
            .graph
            .compile()
            .unwrap()
            .weight_at(4, 1, 1, 0, 0.416)
            .unwrap();
        preset
            .set_published_value(NodeId(5), RevealFeather, 0.25)
            .unwrap();
        let after = preset
            .graph
            .compile()
            .unwrap()
            .weight_at(4, 1, 1, 0, 0.416)
            .unwrap();
        assert!((after - 0.497_000_016).abs() < 1e-9);
        assert!((after - before).abs() > 0.1);
        let saved = preset.clone();
        assert!(preset
            .set_published_value(NodeId(5), RevealFeather, 0.2501)
            .is_err());
        assert!(preset
            .set_published_value(NodeId(5), RevealFeather, f32::NEG_INFINITY)
            .is_err());
        assert_eq!(preset, saved);

        // The untouched stateless cost model already excludes programmes
        // over 128. Changing the inner Reveal from hard to soft moves the
        // exact reachable cost from 91 to 139 with no topology edit.
        let mut near_limit = TransitionPreset::sweep();
        for n in 5..=7 {
            let kind = GraphNodeKind::Reveal {
                progress: PortRef::weight(NodeId(if n == 5 { 3 } else { n - 1 })),
                shape: RevealShape::LeftToRight,
                feather: 0.0,
            };
            if n == 5 {
                near_limit.graph.nodes[4].kind = kind;
            } else {
                near_limit.graph.nodes.push(GraphNode {
                    id: NodeId(n),
                    kind,
                });
            }
        }
        let GraphNodeKind::Crossfade { a, b, .. } = near_limit.graph.nodes[3].kind else {
            unreachable!();
        };
        near_limit.graph.nodes[3].kind = GraphNodeKind::Crossfade {
            a,
            b,
            weight: PortRef::weight(NodeId(7)),
        };
        near_limit.graph.nodes.push(GraphNode {
            id: NodeId(8),
            kind: GraphNodeKind::Crossfade {
                a: near_limit.graph.output,
                b,
                weight: PortRef::weight(NodeId(5)),
            },
        });
        near_limit.graph.output = PortRef::rgba(NodeId(8));
        near_limit
            .publish_parameter(published_alias(5, RevealFeather, "Budget edge"))
            .unwrap();
        assert_eq!(near_limit.render_complexity().unwrap(), 91);
        let unchanged = near_limit.clone();
        assert!(near_limit
            .set_published_value(NodeId(5), RevealFeather, 0.25)
            .unwrap_err()
            .to_string()
            .contains("stateless render cost 139"));
        assert_eq!(near_limit, unchanged);
    }

    #[test]
    fn published_targets_are_reachable_typed_unique_and_labels_canonical() {
        use PublishedField::{ConstantValue, RevealFeather};
        let mut preset = TransitionPreset::iris();
        preset.graph.nodes[2].kind = GraphNodeKind::Constant { value: 0.42 };
        preset.graph.nodes.push(GraphNode {
            id: NodeId(77),
            kind: GraphNodeKind::Constant { value: 0.21 },
        });
        let baseline = preset.clone();
        for alias in [
            published_alias(0, ConstantValue, "Zero"),
            published_alias(99, ConstantValue, "Absent"),
            published_alias(77, ConstantValue, "Disconnected"),
            published_alias(5, ConstantValue, "Wrong kind"),
            published_alias(3, RevealFeather, "Wrong field"),
            published_alias(5, RevealFeather, "  "),
            published_alias(5, RevealFeather, "edge\n"),
            published_alias(5, RevealFeather, "re\u{202e}verse"),
            published_alias(5, RevealFeather, "\u{200b}"),
            published_alias(5, RevealFeather, &"я".repeat(MAX_PUBLISHED_LABEL_CHARS + 1)),
        ] {
            assert!(preset.publish_parameter(alias).is_err());
            assert_eq!(preset, baseline);
        }
        preset
            .publish_parameter(published_alias(5, RevealFeather, "  Граница  "))
            .unwrap();
        let before_second = preset.clone();
        for alias in [
            published_alias(5, RevealFeather, "Same field twice"),
            published_alias(3, ConstantValue, "граНИЦА"),
        ] {
            assert!(preset.publish_parameter(alias).is_err());
            assert_eq!(preset, before_second);
        }
        preset
            .publish_parameter(published_alias(3, ConstantValue, "Straße"))
            .unwrap();
        let both = preset.clone();
        for duplicate in [" STRASSE ", "STRAẞE"] {
            assert!(preset
                .set_published_label(NodeId(5), RevealFeather, duplicate.into())
                .is_err());
            assert_eq!(preset, both);
        }
        preset
            .set_published_label(
                NodeId(5),
                RevealFeather,
                "ю".repeat(MAX_PUBLISHED_LABEL_CHARS),
            )
            .unwrap();
        // Valid topology, but the existing Reveal alias becomes orphaned
        // when the output is rewired. Never silently remove it at validation.
        let GraphNodeKind::Crossfade { a, b, .. } = preset.graph.nodes[3].kind else {
            unreachable!();
        };
        preset.graph.nodes[3].kind = GraphNodeKind::Crossfade {
            a,
            b,
            weight: PortRef::weight(NodeId(3)),
        };
        assert!(preset.graph.validate().is_ok());
        assert!(preset
            .validate()
            .unwrap_err()
            .to_string()
            .contains("reachable"));
        preset
            .unpublish_parameter(NodeId(5), RevealFeather)
            .unwrap();
        assert_eq!(preset.version, PARAMETRIC_PRESET_VERSION);
        assert_eq!(preset.published_value(NodeId(3), ConstantValue), Some(0.42));
    }

    #[test]
    fn published_wire_is_strict_bounded_and_v1_save_bytes_are_unchanged() {
        use PublishedField::{ConstantValue, RevealFeather};
        #[derive(Serialize)]
        struct Legacy<'a> {
            version: u32,
            name: &'a str,
            graph: &'a TransitionGraph,
        }

        for mut plain in [
            TransitionPreset::sweep(),
            TransitionPreset::iris(),
            constant_preset(),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("Old.ktransition");
            let old_bytes = format!(
                "{}\n",
                serde_json::to_string_pretty(&Legacy {
                    version: PRESET_VERSION,
                    name: &plain.name,
                    graph: &plain.graph,
                })
                .unwrap()
            );
            plain.save_new(&path).unwrap();
            assert_eq!(fs::read(&path).unwrap(), old_bytes.as_bytes());
            assert_eq!(TransitionPreset::load(&path).unwrap(), plain);
            let (id, field) = if plain.graph.version == 1 {
                (3, ConstantValue)
            } else {
                (5, RevealFeather)
            };
            plain
                .publish_parameter(published_alias(id, field, "Clear detail"))
                .unwrap();
            let active = dir.path().join("Exposed.ktransition");
            plain.save_new(&active).unwrap();
            assert_eq!(TransitionPreset::load(&active).unwrap(), plain);
            assert!(plain.save_new(&path).is_err());
            assert_eq!(fs::read(&path).unwrap(), old_bytes.as_bytes());
            plain.unpublish_parameter(NodeId(id), field).unwrap();
            let downgraded = dir.path().join("Downgraded.ktransition");
            plain.save_new(&downgraded).unwrap();
            assert_eq!(fs::read(&downgraded).unwrap(), old_bytes.as_bytes());
        }

        let mut preset = TransitionPreset::sweep();
        preset
            .publish_parameter(published_alias(5, RevealFeather, "Edge"))
            .unwrap();
        let valid = serde_json::to_value(&preset).unwrap();
        assert_eq!(valid["published"][0]["field"], "reveal_feather");
        assert_eq!(
            serde_json::from_value::<TransitionPreset>(valid.clone()).unwrap(),
            preset
        );
        let value = |edit: fn(&mut serde_json::Value)| {
            let mut bad = valid.clone();
            edit(&mut bad);
            assert!(serde_json::from_value::<TransitionPreset>(bad).is_err());
        };
        value(|v| v["version"] = PRESET_VERSION.into());
        value(|v| v["version"] = (PARAMETRIC_PRESET_VERSION + 1).into());
        value(|v| {
            v.as_object_mut().unwrap().remove("published");
        });
        value(|v| v["published"] = serde_json::json!([]));
        value(|v| v["published"] = serde_json::Value::Null);
        value(|v| v["published"][0]["label"] = " Edge ".into());
        value(|v| v["published"][0]["label"] = "я".repeat(MAX_PUBLISHED_LABEL_CHARS + 1).into());
        value(|v| v["published"][0]["label"] = "Edge\u{2029}new paragraph".into());
        value(|v| v["published"][0]["value"] = 0.2.into());
        value(|v| v["published"][0]["script"] = "external-code".into());
        value(|v| v["published"][0]["field"] = "fancy_shader".into());
        value(|v| v["published"][0]["node"] = 99.into());
        value(|v| v["graph"]["published"] = serde_json::json!([]));
        let mut bad = valid.clone();
        bad["version"] = PRESET_VERSION.into();
        bad["published"] = serde_json::json!([]);
        assert!(serde_json::from_value::<TransitionPreset>(bad).is_err());
        let compact = serde_json::to_string(&preset).unwrap();
        let duplicate = compact.replace(r#""label":"Edge""#, r#""label":"Edge","label":"Twice""#);
        assert_ne!(compact, duplicate);
        assert!(serde_json::from_str::<TransitionPreset>(&duplicate).is_err());
    }

    #[test]
    fn published_alias_count_is_enforced_in_authoring_and_decode() {
        use PublishedField::ConstantValue;
        let mut preset = constant_preset();
        let mut constants = vec![3_u16];
        for i in 1..=8_u16 {
            let target = NodeId(10 + i);
            let arm = NodeId(30 + i);
            let output = NodeId(50 + i);
            preset.graph.nodes.extend([
                GraphNode {
                    id: target,
                    kind: GraphNodeKind::Constant { value: 0.25 },
                },
                GraphNode {
                    id: arm,
                    kind: GraphNodeKind::Crossfade {
                        a: PortRef::rgba(NodeId(1)),
                        b: PortRef::rgba(NodeId(2)),
                        weight: PortRef::weight(target),
                    },
                },
                GraphNode {
                    id: output,
                    kind: GraphNodeKind::Crossfade {
                        a: preset.graph.output,
                        b: PortRef::rgba(arm),
                        weight: PortRef::weight(NodeId(3)),
                    },
                },
            ]);
            preset.graph.output = PortRef::rgba(output);
            constants.push(target.0);
        }
        assert_eq!(constants.len(), MAX_PUBLISHED_PARAMETERS + 1);
        assert_eq!(preset.render_complexity().unwrap(), 75);
        for &id in &constants[..MAX_PUBLISHED_PARAMETERS] {
            preset
                .publish_parameter(published_alias(id, ConstantValue, &format!("Knob {id}")))
                .unwrap();
        }
        let before = preset.clone();
        let last = published_alias(*constants.last().unwrap(), ConstantValue, "Ninth");
        assert!(preset.publish_parameter(last.clone()).is_err());
        assert_eq!(preset, before);
        assert_eq!(
            serde_json::from_slice::<TransitionPreset>(&serde_json::to_vec(&preset).unwrap())
                .unwrap(),
            preset
        );
        preset.published.push(last);
        let err = serde_json::from_slice::<TransitionPreset>(&serde_json::to_vec(&preset).unwrap())
            .unwrap_err();
        assert!(err.to_string().contains("exceeds 8"));
    }

    fn key(at_permille: u16, value: f32) -> PublishedCurveKey {
        PublishedCurveKey { at_permille, value }
    }

    fn authored_curve() -> Vec<PublishedCurveKey> {
        vec![key(0, 0.0), key(137, 0.25), key(750, 0.10), key(1000, 0.19)]
    }

    fn authored_iris() -> TransitionPreset {
        let mut preset = TransitionPreset::iris();
        preset
            .publish_parameter(published_alias(5, PublishedField::RevealFeather, "Feather"))
            .unwrap();
        preset
    }

    #[test]
    fn curve_samples_exact_rational_ordinals_and_virtual_endpoint() {
        let animation = PublishedAnimation {
            node: NodeId(5),
            field: PublishedField::RevealFeather,
            keys: authored_curve(),
        };
        for &[num, den] in &[
            [0, 1],
            [1, 1],
            [137, 1000],
            [750, 1000],
            [1, 3],
            [7, 13],
            [11, 29],
        ] {
            let p = num as f64 / den as f64;
            let expect = if p <= 0.137 {
                0.25 * p / 0.137
            } else if p <= 0.750 {
                0.25 + (f64::from(0.10_f32) - 0.25) * (p - 0.137) / (0.750 - 0.137)
            } else {
                f64::from(0.10_f32)
                    + (f64::from(0.19_f32) - f64::from(0.10_f32)) * (p - 0.750) / 0.250
            };
            assert!((animation.sample_frame(num, den).unwrap() - expect).abs() < 1e-14);
        }
        for key in &animation.keys {
            // Largest practical test multiplier without accidental u64
            // overflow; 1000*frame itself substantially exceeds u64.
            let step = u64::MAX / 1000;
            let n = u64::from(key.at_permille) * step;
            let frames = 1000 * step;
            assert_eq!(
                animation.sample_frame(n, frames),
                Some(f64::from(key.value))
            );
        }
        assert_eq!(animation.sample_permille(137), Some(0.25));
        assert_eq!(animation.sample_permille(1000), Some(f64::from(0.19_f32)));
        assert_eq!(animation.sample_frame(0, 1), Some(0.0));
        assert_eq!(animation.sample_frame(1, 1), Some(f64::from(0.19_f32)));
        assert_eq!(
            animation.sample_frame(u64::MAX, u64::MAX),
            Some(f64::from(0.19_f32))
        );
        assert_eq!(animation.sample_frame(0, 0), None);
        assert_eq!(animation.sample_frame(2, 1), None);
        assert_eq!(animation.sample_permille(1001), None);
        let mut malformed = animation.clone();
        malformed.keys[1].at_permille = 0;
        assert_eq!(malformed.sample_frame(0, 1), None);
    }

    #[test]
    fn curve_transactions_preserve_graph_static_scalar_and_other_aliases() {
        use PublishedField::{ConstantValue, RevealFeather};
        let mut preset = authored_iris();
        let before = preset.clone();
        assert!(preset
            .set_published_animation(NodeId(3), RevealFeather, Some(authored_curve()))
            .is_err());
        for keys in [
            vec![],
            vec![key(0, 0.0)],
            vec![key(1, 0.0), key(1000, 0.25)],
            vec![key(0, 0.0), key(999, 0.25)],
            vec![key(0, 0.0), key(1100, 0.25), key(1000, 0.20)],
            vec![key(0, 0.0), key(800, 0.25), key(700, 0.15), key(1000, 0.20)],
            vec![
                key(0, 0.0),
                key(1, 0.1),
                key(2, 0.2),
                key(2, 0.1),
                key(1000, 0.25),
            ],
            vec![key(0, 0.0), key(10, 0.1), key(10, 0.2), key(1000, 0.25)],
            vec![key(0, f32::NAN), key(1000, 0.25)],
            vec![key(0, f32::INFINITY), key(1000, 0.25)],
            vec![key(0, -0.01), key(1000, 0.25)],
            vec![key(0, 0.0), key(1000, 0.2501)],
        ] {
            assert!(preset
                .set_published_animation(NodeId(5), RevealFeather, Some(keys))
                .is_err());
            assert_eq!(preset, before);
        }
        preset
            .set_published_animation(NodeId(5), RevealFeather, Some(authored_curve()))
            .unwrap();
        assert_eq!(preset.version, ANIMATED_PRESET_VERSION);
        assert_eq!(preset.graph, before.graph);
        assert_eq!(preset.published_value(NodeId(5), RevealFeather), Some(0.10));
        assert_eq!(preset.render_complexity().unwrap(), 122);
        let mut compact = preset.clone();
        compact
            .set_published_animation(NodeId(5), RevealFeather, None)
            .unwrap();
        assert_eq!(compact, before);

        // The unmodified standalone Graph still has static semantics.
        let static_weight = before
            .graph
            .compile()
            .unwrap()
            .weight_at(8, 4, 2, 1, 0.512)
            .unwrap();
        assert_eq!(
            preset
                .graph
                .compile()
                .unwrap()
                .weight_at(8, 4, 2, 1, 0.512)
                .unwrap(),
            static_weight
        );

        // Make another valid published field, leaving the first curve intact.
        preset.graph.nodes[2].kind = GraphNodeKind::Constant { value: 0.42 };
        preset
            .publish_parameter(published_alias(3, ConstantValue, "Progress constant"))
            .unwrap();
        assert_eq!(preset.version, ANIMATED_PRESET_VERSION);
        let curve = preset.animation.clone();
        let snapshot = preset.clone();
        assert!(preset
            .set_published_animation(NodeId(3), ConstantValue, Some(authored_curve()))
            .is_err());
        assert!(preset
            .set_published_animation(NodeId(3), ConstantValue, None)
            .is_err());
        assert_eq!(preset, snapshot);
        preset.graph.nodes.reverse();
        preset
            .set_published_value(NodeId(5), RevealFeather, 0.07)
            .unwrap();
        preset
            .set_published_label(NodeId(5), RevealFeather, "Renamed".into())
            .unwrap();
        assert_eq!(preset.animation, curve);
        assert_eq!(preset.published_value(NodeId(5), RevealFeather), Some(0.07));
        // Removing an unrelated alias never clears the curve.
        preset
            .unpublish_parameter(NodeId(3), ConstantValue)
            .unwrap();
        assert_eq!(preset.animation, curve);
        assert_eq!(preset.version, ANIMATED_PRESET_VERSION);
        let edited_graph = preset.graph.clone();
        preset
            .unpublish_parameter(NodeId(5), RevealFeather)
            .unwrap();
        assert_eq!(preset.version, PRESET_VERSION);
        assert_eq!(preset.animation, None);
        assert_eq!(preset.graph, edited_graph);
    }

    #[test]
    fn wrong_reveal_target_never_replaces_or_clears_one_existing_curve() {
        use PublishedField::RevealFeather;
        let mut preset = TransitionPreset::sweep();
        // Two reachable Reveals: the outer one may animate independently
        // of the published inner one, whose static value keeps its identity.
        preset.graph.nodes[4].kind = GraphNodeKind::Reveal {
            progress: PortRef::weight(NodeId(6)),
            shape: RevealShape::LeftToRight,
            feather: 0.1,
        };
        preset.graph.nodes.push(GraphNode {
            id: NodeId(6),
            kind: GraphNodeKind::Reveal {
                progress: PortRef::weight(NodeId(3)),
                shape: RevealShape::TopToBottom,
                feather: 0.0,
            },
        });
        preset
            .publish_parameter(published_alias(5, RevealFeather, "Outer"))
            .unwrap();
        preset
            .publish_parameter(published_alias(6, RevealFeather, "Inner"))
            .unwrap();
        preset
            .set_published_animation(
                NodeId(5),
                RevealFeather,
                Some(vec![key(0, 0.0), key(1000, 0.25)]),
            )
            .unwrap();
        let before = preset.clone();
        assert!(preset
            .set_published_animation(NodeId(6), RevealFeather, Some(authored_curve()))
            .is_err());
        assert!(preset
            .set_published_animation(NodeId(6), RevealFeather, None)
            .is_err());
        assert_eq!(preset, before);
        preset
            .unpublish_parameter(NodeId(6), RevealFeather)
            .unwrap();
        assert_eq!(preset.animation, before.animation);
        let GraphNodeKind::Crossfade { a, b, .. } = preset.graph.nodes[3].kind else {
            unreachable!()
        };
        preset.graph.nodes[3].kind = GraphNodeKind::Crossfade {
            a,
            b,
            weight: PortRef::weight(NodeId(3)),
        };
        assert!(preset.graph.validate().is_ok());
        assert!(preset
            .validate()
            .unwrap_err()
            .to_string()
            .contains("reachable"));
        assert!(preset
            .set_published_animation(NodeId(5), RevealFeather, None)
            .is_err()); // still has an orphan alias
        preset
            .unpublish_parameter(NodeId(5), RevealFeather)
            .unwrap();
        assert_eq!(preset.version, PRESET_VERSION);
        assert!(preset.animation.is_none());
    }

    #[test]
    fn curve_budget_charges_every_repeated_reachable_use_and_all_zero_keys() {
        use PublishedField::RevealFeather;
        let mut iris = authored_iris();
        iris.set_published_animation(NodeId(5), RevealFeather, Some(authored_curve()))
            .unwrap();
        let worst = iris.render_complexity().unwrap();
        iris.set_published_animation(
            NodeId(5),
            RevealFeather,
            Some(vec![key(0, 0.0), key(1, 0.0), key(2, 0.0), key(1000, 0.0)]),
        )
        .unwrap();
        assert_eq!(iris.render_complexity().unwrap(), worst);
        assert_eq!(worst, 122);
        let mut shared = TransitionPreset::sweep();
        shared
            .publish_parameter(published_alias(5, RevealFeather, "Shared"))
            .unwrap();
        shared.graph.nodes.push(GraphNode {
            id: NodeId(40),
            kind: GraphNodeKind::Crossfade {
                a: shared.graph.output,
                b: PortRef::rgba(NodeId(2)),
                weight: PortRef::weight(NodeId(5)),
            },
        });
        shared.graph.output = PortRef::rgba(NodeId(40));
        assert_eq!(shared.render_complexity().unwrap(), 61);
        let before = shared.clone();
        let err = shared
            .set_published_animation(
                NodeId(5),
                RevealFeather,
                Some(vec![key(0, 0.0), key(1000, 0.0)]),
            )
            .unwrap_err();
        assert!(err.to_string().contains("stateless render cost 196"));
        assert_eq!(shared, before);
        // Imported wire cannot bypass the same per-occurrence work cap.
        shared.version = ANIMATED_PRESET_VERSION;
        shared.animation = iris.animation;
        assert!(
            serde_json::from_value::<TransitionPreset>(serde_json::to_value(&shared).unwrap())
                .is_err()
        );
    }

    #[test]
    fn curve_v3_save_is_strict_no_clobber_and_static_v2_bytes_survive_clearing() {
        use PublishedField::RevealFeather;
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("Static.ktransition");
        let active = dir.path().join("Keyframed.ktransition");
        let cleared = dir.path().join("Cleared.ktransition");
        let mut preset = authored_iris();
        let old = preset.clone();
        #[derive(Serialize)]
        struct LegacyV2<'a> {
            version: u32,
            name: &'a str,
            graph: &'a TransitionGraph,
            published: &'a [PublishedParameter],
        }
        let expected_legacy = format!(
            "{}\n",
            serde_json::to_string_pretty(&LegacyV2 {
                version: PARAMETRIC_PRESET_VERSION,
                name: &preset.name,
                graph: &preset.graph,
                published: &preset.published,
            })
            .unwrap()
        );
        preset.save_new(&legacy).unwrap();
        assert_eq!(fs::read(&legacy).unwrap(), expected_legacy.as_bytes());
        preset
            .set_published_animation(NodeId(5), RevealFeather, Some(authored_curve()))
            .unwrap();
        assert!(preset.save_new(&legacy).is_err());
        assert_eq!(TransitionPreset::load(&legacy).unwrap(), old);
        preset.save_new(&active).unwrap();
        assert_eq!(TransitionPreset::load(&active).unwrap(), preset);
        let valid = serde_json::to_value(&preset).unwrap();
        assert_eq!(valid["version"], ANIMATED_PRESET_VERSION);
        assert_eq!(valid["graph"]["version"], GRAPH_VERSION);
        assert_eq!(valid["animation"]["node"], 5);
        assert_eq!(valid["animation"]["field"], "reveal_feather");
        assert_eq!(valid["animation"]["keys"][1]["at_permille"], 137);
        let reject = |edit: fn(&mut serde_json::Value)| {
            let mut bad = valid.clone();
            edit(&mut bad);
            assert!(serde_json::from_value::<TransitionPreset>(bad).is_err());
        };
        reject(|v| v["version"] = PRESET_VERSION.into());
        reject(|v| v["version"] = PARAMETRIC_PRESET_VERSION.into());
        reject(|v| v["version"] = (ANIMATED_PRESET_VERSION + 1).into());
        reject(|v| {
            v.as_object_mut().unwrap().remove("animation");
        });
        reject(|v| v["animation"] = serde_json::Value::Null);
        reject(|v| v["animation"] = serde_json::json!([{}]));
        reject(|v| v["published"] = serde_json::json!([]));
        reject(|v| v["animation"]["node"] = 3.into());
        reject(|v| v["animation"]["node"] = 0.into());
        reject(|v| v["animation"]["field"] = "constant_value".into());
        reject(|v| v["animation"]["keys"] = serde_json::Value::Null);
        reject(|v| v["animation"]["keys"] = serde_json::json!([null, null]));
        reject(|v| v["animation"]["keys"][1]["at_permille"] = 0.into());
        reject(|v| v["animation"]["keys"][1]["at_permille"] = 137.5.into());
        reject(|v| v["animation"]["keys"][1]["value"] = serde_json::Value::Null);
        reject(|v| v["animation"]["keys"][1]["ease"] = "smooth".into());
        reject(|v| v["animation"]["script"] = "not a curve".into());
        reject(|v| v["graph"]["animation"] = v["animation"].clone());
        let mut oversize = valid.clone();
        oversize["animation"]["keys"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"at_permille": 2, "value": 0.1}));
        assert!(serde_json::from_value::<TransitionPreset>(oversize)
            .unwrap_err()
            .to_string()
            .contains("exceeds 4"));
        let compact = serde_json::to_string(&preset).unwrap();
        let duplicate = compact.replace(
            r#""at_permille":137"#,
            r#""at_permille":137,"at_permille":138"#,
        );
        assert_ne!(compact, duplicate);
        assert!(serde_json::from_str::<TransitionPreset>(&duplicate).is_err());
        let mut static_null = serde_json::to_value(&old).unwrap();
        static_null["animation"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<TransitionPreset>(static_null).is_err());

        preset
            .set_published_animation(NodeId(5), RevealFeather, None)
            .unwrap();
        assert_eq!(preset, old);
        preset.save_new(&cleared).unwrap();
        assert_eq!(fs::read(&cleared).unwrap(), expected_legacy.as_bytes());
    }

    #[test]
    fn invalid_frame_requests_never_touch_the_destination() {
        let graph = TransitionGraph::crossfade(GraphEase::Linear)
            .compile()
            .unwrap();
        let a = [4, 40, 140, 240];
        let b = [204, 80, 60, 200];
        let mut out = [77; 4];
        for invalid in [f64::NAN, f64::NEG_INFINITY, -0.01, 1.01, f64::INFINITY] {
            assert!(graph.render_into(1, 1, invalid, &a, &b, &mut out).is_err());
            assert_eq!(out, [77; 4]);
        }
        for (width, height) in [(0, 1), (u32::MAX, 1), (4_096, 4_096), (2, 2)] {
            assert!(graph
                .render_into(width, height, 0.5, &a, &b, &mut out)
                .is_err());
            assert_eq!(out, [77; 4]);
        }
        assert!(graph.render_into(1, 1, 0.5, &a, &b[..3], &mut out).is_err());
        assert!(graph.render_into(1, 1, 0.5, &a, &b, &mut out[..3]).is_err());
        assert_eq!(out, [77; 4]);
        graph.render_into(1, 1, 0.5, &a, &b, &mut out).unwrap();
        assert_eq!(out, [104, 60, 100, 220]);
    }
}

#[cfg(test)]
mod combine_tests {
    use super::*;
    use serde_json::{json, Value};

    fn authored(op: WeightCombineOp) -> TransitionPreset {
        TransitionPreset::weight_combine(op)
    }

    fn root_weight(graph: &mut TransitionGraph, id: u16) {
        let root = graph.nodes.iter_mut().find(|n| n.id == NodeId(4)).unwrap();
        let GraphNodeKind::Crossfade { weight, .. } = &mut root.kind else {
            panic!("not the built-in root");
        };
        *weight = PortRef::weight(NodeId(id));
    }

    fn independent_feather(p: f64, d: f64, size: f32) -> f64 {
        // Independent integral of the symmetric edge ramp, expressed as
        // piecewise boundaries around the underlying spatial cut.
        if p == 0.0 || p == 1.0 {
            return p;
        }
        let wide = 2.0 * f64::from(size);
        let outer = p + p * wide;
        let inner = outer - wide;
        if d >= outer {
            0.0
        } else if d <= inner {
            1.0
        } else {
            let t = 1.0 - (d - inner) / wide;
            3.0 * t.powi(2) - 2.0 * t.powi(3)
        }
    }

    #[test]
    fn orthogonal_min_max_meet_independent_coverage_for_both_soft_fields() -> Result<()> {
        let min = authored(WeightCombineOp::Min);
        let max = authored(WeightCombineOp::Max);
        assert_eq!(min.render_complexity()?, 39);
        assert_eq!(max.render_complexity()?, 39);
        let lo = min.graph.compile()?;
        // Topology order must come from references, not array sequence.
        let mut g = max.graph;
        g.nodes.reverse();
        let hi = g.compile()?;
        assert_eq!(lo.steps.len(), 7);
        assert_eq!(hi.steps.len(), 7);
        let mut subpixel = 0;
        for (w, h) in [(19, 12), (32, 17)] {
            for p in [0.0, 0.11, 0.33, 0.5, 0.73, 0.95, 1.0] {
                for y in 0..h {
                    for x in 0..w {
                        let x_coverage =
                            independent_feather(p, (x as f64 + 0.5) / f64::from(w), 0.08);
                        let y_coverage =
                            independent_feather(p, (y as f64 + 0.5) / f64::from(h), 0.12);
                        let actual_min = lo.weight_at(w, h, x, y, p)?;
                        let actual_max = hi.weight_at(w, h, x, y, p)?;
                        let (low, high) = if x_coverage < y_coverage {
                            (x_coverage, y_coverage)
                        } else {
                            (y_coverage, x_coverage)
                        };
                        assert!((actual_min - low).abs() <= 2e-15);
                        assert!((actual_max - high).abs() <= 2e-15);
                        if high > 0.0 && low < high && low < 1.0 {
                            subpixel += 1;
                        }
                    }
                }
            }
            // At half progress both covered, neither, and each solo
            // respectively. Min and Max are not Multiply or Add.
            for (x, y, expected) in [
                (2, 2, (1.0, 1.0)),
                (w - 3, h - 3, (0.0, 0.0)),
                (2, h - 3, (0.0, 1.0)),
                (w - 3, 2, (0.0, 1.0)),
            ] {
                assert_eq!(
                    (
                        lo.weight_at(w, h, x, y, 0.5)?,
                        hi.weight_at(w, h, x, y, 0.5)?
                    ),
                    expected
                );
            }
        }
        assert!(subpixel > 600);
        assert_eq!(
            lo.render_pixel([6, 12, 24, 42], [100, 144, 201, 249], 0.0)?,
            [6, 12, 24, 42]
        );
        assert_eq!(
            hi.render_pixel([6, 12, 24, 42], [100, 144, 201, 249], 1.0)?,
            [100, 144, 201, 249]
        );
        println!(
            "{subpixel} nonidentical orthogonal blend weights across independent pixel witnesses"
        );
        Ok(())
    }

    #[test]
    fn strict_v3_v4_wire_check_ports_versions_and_all_disconnected_components() -> Result<()> {
        let preset = authored(WeightCombineOp::Min);
        let wire = serde_json::to_value(&preset)?;
        assert_eq!(wire["version"], WEIGHT_COMBINE_PRESET_VERSION);
        assert_eq!(wire["graph"]["version"], WEIGHT_COMBINE_GRAPH_VERSION);
        assert_eq!(
            wire["graph"]["nodes"][6],
            json!({
                "id":7,"kind":{"type":"weight_combine","a":{"node":5,"port":"weight"},
                             "b":{"node":6,"port":"weight"},"op":"min"}
            })
        );
        assert_eq!(
            serde_json::from_value::<TransitionPreset>(wire.clone())?,
            preset
        );
        let fail = |mutate: fn(&mut Value)| {
            let mut changed = wire.clone();
            mutate(&mut changed);
            assert!(
                serde_json::from_value::<TransitionPreset>(changed.clone()).is_err(),
                "{changed}"
            );
        };
        fail(|v| v["graph"]["version"] = 1.into());
        fail(|v| v["graph"]["version"] = 2.into());
        fail(|v| v["version"] = 1.into());
        fail(|v| v["version"] = 2.into());
        fail(|v| v["version"] = 3.into());
        fail(|v| v["version"] = 5.into());
        fail(|v| v["graph"]["nodes"][6]["kind"]["op"] = "Min".into());
        fail(|v| v["graph"]["nodes"][6]["kind"]["op"] = "sin(PI)".into());
        fail(|v| v["graph"]["nodes"][6]["kind"]["extra"] = 17.into());
        fail(|v| v["graph"]["nodes"][6]["kind"]["a"]["extra"] = false.into());
        fail(|v| v["graph"]["nodes"][6]["kind"]["a"]["port"] = "rgba".into());
        fail(|v| v["graph"]["nodes"][6]["kind"]["b"]["node"] = 1.into());
        fail(|v| v["graph"]["nodes"][6]["kind"]["b"]["node"] = 99.into());
        fail(|v| v["graph"]["nodes"][6]["kind"]["b"]["node"] = 7.into());
        fail(|v| {
            v["graph"]["nodes"][6]["kind"]
                .as_object_mut()
                .unwrap()
                .remove("b");
        });
        let valid = serde_json::to_string(&wire)?;
        let dup = valid.replace("\"op\":\"min\"", "\"op\":\"min\",\"op\":\"max\"");
        assert_ne!(valid, dup);
        assert!(serde_json::from_str::<TransitionPreset>(&dup).is_err());

        let mut dead = preset.clone();
        root_weight(&mut dead.graph, 5);
        assert!(dead.validate().is_ok()); // v3 includes inactive valid combine.
        dead.graph.nodes[6].kind = GraphNodeKind::WeightCombine {
            a: PortRef::weight(NodeId(7)),
            b: PortRef::weight(NodeId(6)),
            op: WeightCombineOp::Max,
        };
        assert!(dead
            .graph
            .validate()
            .unwrap_err()
            .to_string()
            .contains("cycle"));
        dead.graph.nodes.pop();
        assert!(dead.graph.validate().is_err()); // v3 without any combine.
        let mut old = TransitionPreset::sweep();
        old.version = WEIGHT_COMBINE_PRESET_VERSION;
        assert!(old.validate().is_err());
        Ok(())
    }

    #[test]
    fn shared_dag_has_one_topological_step_but_expands_both_input_costs() -> Result<()> {
        let mut preset = authored(WeightCombineOp::Max);
        for (id, dependency) in [(8, 7), (9, 8)] {
            preset.graph.nodes.push(GraphNode {
                id: NodeId(id),
                kind: GraphNodeKind::WeightCombine {
                    a: PortRef::weight(NodeId(dependency)),
                    b: PortRef::weight(NodeId(dependency)),
                    op: WeightCombineOp::Max,
                },
            });
        }
        root_weight(&mut preset.graph, 8);
        assert_eq!(preset.render_complexity()?, 77);
        assert_eq!(preset.graph.compile()?.steps.len(), 8);
        root_weight(&mut preset.graph, 9);
        assert_eq!(preset.graph.compile()?.steps.len(), 9);
        let problem = preset.render_complexity().unwrap_err().to_string();
        assert!(problem.contains("153 exceeds 128"), "{problem}");
        assert!(
            serde_json::from_value::<TransitionPreset>(serde_json::to_value(&preset)?).is_err()
        );

        for n in 10..=60 {
            preset.graph.nodes.push(GraphNode {
                id: NodeId(n),
                kind: GraphNodeKind::WeightCombine {
                    a: PortRef::weight(NodeId(n - 1)),
                    b: PortRef::weight(NodeId(n - 1)),
                    op: WeightCombineOp::Min,
                },
            });
        }
        root_weight(&mut preset.graph, 60);
        let problem = preset.render_complexity().unwrap_err().to_string();
        assert!(problem.contains("4294967295 exceeds 128"), "{problem}");
        Ok(())
    }

    #[test]
    fn static_published_fields_persist_in_v4_and_animation_refuses_atomically() -> Result<()> {
        let mut p = authored(WeightCombineOp::Min);
        let field = PublishedField::RevealFeather;
        let first = NodeId(5);
        let second = NodeId(6);
        p.publish_parameter(PublishedParameter {
            node: first,
            field,
            label: "X soft edge".into(),
        })?;
        p.publish_parameter(PublishedParameter {
            node: second,
            field,
            label: "Y soft edge".into(),
        })?;
        p.set_published_value(first, field, 0.215)?;
        assert_eq!(p.version, WEIGHT_COMBINE_PRESET_VERSION);
        assert_eq!(p.graph.version, WEIGHT_COMBINE_GRAPH_VERSION);
        assert_eq!(p.published_value(first, field), Some(0.215));
        assert_eq!(p.published_value(second, field), Some(0.12));
        let saved = p.clone();
        let keys = vec![
            PublishedCurveKey {
                at_permille: 0,
                value: 0.0,
            },
            PublishedCurveKey {
                at_permille: 1000,
                value: 0.25,
            },
        ];
        assert!(p
            .set_published_animation(first, field, Some(keys.clone()))
            .is_err());
        assert_eq!(p, saved);
        let mut tampered = p.clone();
        tampered.animation = Some(PublishedAnimation {
            node: first,
            field,
            keys,
        });
        assert!(
            serde_json::from_value::<TransitionPreset>(serde_json::to_value(tampered)?).is_err()
        );

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("weight.ktransition");
        p.save_new(&path)?;
        assert_eq!(TransitionPreset::load(&path)?, saved);
        assert!(p.save_new(&path).is_err());

        p.unpublish_parameter(second, field)?;
        p.graph.nodes.pop();
        root_weight(&mut p.graph, 5);
        p.sync_graph_envelope();
        assert_eq!(p.graph.version, GRAPH_VERSION);
        assert_eq!(p.version, PARAMETRIC_PRESET_VERSION);
        p.validate()?;
        p.unpublish_parameter(first, field)?;
        assert_eq!(p.version, PRESET_VERSION);

        let mut legacy = TransitionPreset::twin_drift();
        legacy.graph.version = 1;
        let before = serde_json::to_vec(&legacy)?;
        legacy.sync_graph_envelope();
        assert_eq!(serde_json::to_vec(&legacy)?, before);
        legacy.validate()?;
        Ok(())
    }
}

#[cfg(test)]
mod mix_curve_tests {
    use super::*;
    use serde_json::{json, Value};

    const MIX: PublishedField = PublishedField::ConstantValue;

    fn keys(knots: &[(u16, f32)]) -> Vec<PublishedCurveKey> {
        knots
            .iter()
            .map(|&(at_permille, value)| PublishedCurveKey { at_permille, value })
            .collect()
    }

    fn nonlinear() -> Vec<PublishedCurveKey> {
        keys(&[(0, 0.0), (333, 0.72), (667, 0.30), (1000, 1.0)])
    }

    fn activate(preset: &mut TransitionPreset) {
        preset
            .set_published_animation(NodeId(3), MIX, Some(nonlinear()))
            .unwrap();
    }

    #[test]
    fn factory_is_typed_static_v2_and_v5_round_trips_then_clears_to_exact_static_bytes(
    ) -> Result<()> {
        let mut preset = TransitionPreset::keyframed_mix();
        let static_wire = json!({
            "version":2,
            "name":"Keyframed Mix",
            "graph":{"version":1,"nodes":[
                {"id":1,"kind":{"type":"source_a"}},
                {"id":2,"kind":{"type":"source_b"}},
                {"id":3,"kind":{"type":"constant","value":0.5}},
                {"id":4,"kind":{"type":"crossfade","a":{"node":1,"port":"rgba"},
                    "b":{"node":2,"port":"rgba"},"weight":{"node":3,"port":"weight"}}}
            ],"output":{"node":4,"port":"rgba"}},
            "published":[{"node":3,"field":"constant_value","label":"Mix"}]
        });
        assert_eq!(serde_json::to_value(&preset)?, static_wire);
        assert!(preset.can_animate_published(NodeId(3), MIX));
        assert_eq!(preset.render_complexity()?, 3);
        preset.set_published_value(NodeId(3), MIX, 0.625)?;
        let unanimated = preset.clone();
        let dir = tempfile::tempdir()?;
        let original = dir.path().join("Static.ktransition");
        let active = dir.path().join("Mix.ktransition");
        let cleared = dir.path().join("Cleared.ktransition");
        preset.save_new(&original)?;
        let static_bytes = fs::read(&original)?;
        activate(&mut preset);
        assert_eq!(preset.version, ANIMATED_CONSTANT_PRESET_VERSION);
        assert_eq!(preset.graph, unanimated.graph);
        assert_eq!(preset.published, unanimated.published);
        assert_eq!(preset.published_value(NodeId(3), MIX), Some(0.625));
        assert!(preset.can_animate_published(NodeId(3), MIX));
        assert_eq!(preset.render_complexity()?, 14);
        preset.save_new(&active)?;
        let bytes = fs::read(&active)?;
        assert!(preset.save_new(&active).is_err());
        assert_eq!(fs::read(&active)?, bytes);
        let wire: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(wire["version"], 5);
        assert_eq!(wire["graph"]["version"], 1);
        assert_eq!(wire["animation"]["node"], 3);
        assert_eq!(wire["animation"]["field"], "constant_value");
        assert_eq!(
            wire["animation"]["keys"],
            json!([
                {"at_permille":0,"value":0.0},
                {"at_permille":333,"value":0.72},
                {"at_permille":667,"value":0.30},
                {"at_permille":1000,"value":1.0}
            ])
        );
        preset = TransitionPreset::load(&active)?;
        assert_eq!(preset.animation.as_ref().unwrap().keys, nonlinear());
        // Graph-only callers still compile the base value, not authoring metadata.
        assert_eq!(preset.graph.compile()?.weight_at(4, 4, 2, 1, 0.25)?, 0.625);
        preset.set_published_animation(NodeId(3), MIX, None)?;
        assert_eq!(preset, unanimated);
        preset.save_new(&cleared)?;
        assert_eq!(fs::read(&cleared)?, static_bytes);
        Ok(())
    }

    #[test]
    fn nonlinear_mix_uses_exact_ordinals_endpoints_and_piecewise_fraction() {
        let mut preset = TransitionPreset::keyframed_mix();
        activate(&mut preset);
        let curve = preset.animation.as_ref().unwrap();
        let hi = f64::from(0.72_f32);
        let lo = f64::from(0.30_f32);
        let mut compared = 0;
        for n in [1, 2, 7, 15, 24, 37, 60, 75, 120, 997, 1000, 1800] {
            for i in 0..=n {
                // Independent direct three-segment reference in normalized
                // position, not the implementation's integer key locator.
                let t = i as f64 / n as f64;
                let expected = if t < 0.333 {
                    hi * t / 0.333
                } else if t < 0.667 {
                    hi + (lo - hi) * (t - 0.333) / 0.334
                } else {
                    lo + (1.0 - lo) * (t - 0.667) / 0.333
                };
                let actual = curve.sample_frame(i, n).unwrap();
                assert!(
                    (actual - expected).abs() <= 2e-15,
                    "{i}/{n}: {actual} vs {expected}"
                );
                assert!((0.0..=1.0).contains(&actual));
                compared += 1;
            }
            assert_eq!(curve.sample_frame(0, n), Some(0.0));
            assert_eq!(curve.sample_frame(n, n), Some(1.0));
            assert_eq!(curve.sample_frame(n + 1, n), None);
        }
        assert_eq!(curve.sample_frame(333, 1000), Some(hi));
        assert_eq!(curve.sample_frame(667, 1000), Some(lo));
        assert_eq!(curve.sample_frame(u64::MAX, u64::MAX), Some(1.0));
        assert_eq!(curve.sample_frame(0, 0), None);
        let half = curve.sample_frame(500, 1000).unwrap();
        assert_ne!(half, 0.5);
        assert!(hi > half && half > lo);
        eprintln!("checked {compared} exact ordinal mix samples against independent reference");
    }

    #[test]
    fn guard_is_topological_not_factory_identity_and_never_partially_writes() -> Result<()> {
        let original = TransitionPreset::keyframed_mix();
        let routed = |new_kind: GraphNodeKind, on_video: bool| {
            let mut p = original.clone();
            p.graph.version = GRAPH_VERSION;
            p.graph.nodes.push(GraphNode {
                id: NodeId(87),
                kind: new_kind,
            });
            let GraphNodeKind::Crossfade { a, b, weight } = p.graph.nodes[3].kind else {
                panic!("expected factory crossfade");
            };
            p.graph.nodes[3].kind = if on_video {
                GraphNodeKind::Crossfade {
                    a: PortRef::rgba(NodeId(87)),
                    b,
                    weight,
                }
            } else {
                GraphNodeKind::Crossfade {
                    a,
                    b,
                    weight: PortRef::weight(NodeId(87)),
                }
            };
            p
        };
        let mut reversed = original.clone();
        reversed.graph.nodes[3].kind = GraphNodeKind::Crossfade {
            a: PortRef::rgba(NodeId(2)),
            b: PortRef::rgba(NodeId(1)),
            weight: PortRef::weight(NodeId(3)),
        };
        let mut combine = original.clone();
        combine.graph.nodes.push(GraphNode {
            id: NodeId(91),
            kind: GraphNodeKind::WeightCombine {
                a: PortRef::weight(NodeId(3)),
                b: PortRef::weight(NodeId(3)),
                op: WeightCombineOp::Max,
            },
        });
        combine.sync_graph_envelope();
        for mut p in [
            reversed,
            routed(
                GraphNodeKind::Reveal {
                    progress: PortRef::weight(NodeId(3)),
                    shape: RevealShape::Diagonal,
                    feather: 0.17,
                },
                false,
            ),
            routed(
                GraphNodeKind::Crossfade {
                    a: PortRef::rgba(NodeId(1)),
                    b: PortRef::rgba(NodeId(2)),
                    weight: PortRef::weight(NodeId(3)),
                },
                true,
            ),
            combine,
        ] {
            p.validate()?;
            assert!(!p.can_animate_published(NodeId(3), MIX));
            let exact = serde_json::to_vec(&p)?;
            assert!(p
                .set_published_animation(NodeId(3), MIX, Some(nonlinear()))
                .is_err());
            assert_eq!(serde_json::to_vec(&p)?, exact);
            let mut malformed: Value = serde_json::from_slice(&exact)?;
            malformed["version"] = ANIMATED_CONSTANT_PRESET_VERSION.into();
            malformed["animation"] = json!({"node":3,"field":"constant_value","keys":nonlinear()});
            assert!(serde_json::from_value::<TransitionPreset>(malformed).is_err());
        }
        let mut ok = original;
        // Move root to a non-factory ID, reverse the array, and add valid
        // disconnected spatial plumbing. Only the reachable direct mix matters.
        ok.graph.nodes[3].id = NodeId(91);
        ok.graph.output = PortRef::rgba(NodeId(91));
        ok.graph.nodes.push(GraphNode {
            id: NodeId(44),
            kind: GraphNodeKind::Reveal {
                progress: PortRef::weight(NodeId(3)),
                shape: RevealShape::Radial,
                feather: 0.2,
            },
        });
        ok.graph.nodes.reverse();
        ok.sync_graph_envelope();
        ok.name = "Renamed custom graph".into();
        ok.set_published_label(NodeId(3), MIX, "My Mix".into())?;
        assert!(ok.can_animate_published(NodeId(3), MIX));
        activate(&mut ok);
        assert_eq!(ok.graph.version, GRAPH_VERSION);
        assert_eq!(ok.render_complexity()?, 14);
        assert_eq!(
            serde_json::from_value::<TransitionPreset>(serde_json::to_value(&ok)?)?,
            ok
        );
        Ok(())
    }

    #[test]
    fn validates_mix_key_limits_single_animation_wrong_target_and_canonical_wire() -> Result<()> {
        let mut p = TransitionPreset::keyframed_mix();
        let initial = serde_json::to_vec(&p)?;
        assert!(!p.can_animate_published(NodeId(3), PublishedField::RevealFeather));
        assert!(!p.can_animate_published(NodeId(4), MIX));
        for knots in [
            vec![],
            keys(&[(0, 0.0)]),
            keys(&[(1, 0.0), (1000, 1.0)]),
            keys(&[(0, 0.0), (999, 1.0)]),
            keys(&[(0, 0.01), (1000, 1.0)]),
            keys(&[(0, 0.0), (1000, 0.99)]),
            keys(&[(0, 0.0), (500, f32::NAN), (1000, 1.0)]),
            keys(&[(0, 0.0), (500, f32::INFINITY), (1000, 1.0)]),
            keys(&[(0, 0.0), (500, -0.01), (1000, 1.0)]),
            keys(&[(0, 0.0), (500, 1.01), (1000, 1.0)]),
            keys(&[(0, 0.0), (600, 0.6), (500, 0.5), (1000, 1.0)]),
            keys(&[(0, 0.0), (500, 0.6), (500, 0.5), (1000, 1.0)]),
            keys(&[(0, 0.0), (1, 0.5), (2, 0.5), (3, 0.5), (1000, 1.0)]),
        ] {
            assert!(p
                .set_published_animation(NodeId(3), MIX, Some(knots))
                .is_err());
            assert_eq!(serde_json::to_vec(&p)?, initial);
        }
        for (knots, cost) in [
            (keys(&[(0, 0.0), (1000, 1.0)]), 10),
            (keys(&[(0, 0.0), (222, 0.2), (1000, 1.0)]), 12),
            (nonlinear(), 14),
        ] {
            p.set_published_animation(NodeId(3), MIX, Some(knots))?;
            assert_eq!(p.render_complexity()?, cost);
        }

        let wire = serde_json::to_value(&p)?;
        let reject = |edit: fn(&mut Value)| {
            let mut bad = wire.clone();
            edit(&mut bad);
            assert!(
                serde_json::from_value::<TransitionPreset>(bad.clone()).is_err(),
                "{bad}"
            );
        };
        for version in [1, 2, 3, 4, 6] {
            let mut bad = wire.clone();
            bad["version"] = version.into();
            assert!(serde_json::from_value::<TransitionPreset>(bad).is_err());
        }
        reject(|v| {
            v.as_object_mut().unwrap().remove("animation");
        });
        reject(|v| v["animation"] = Value::Null);
        reject(|v| v["animation"]["field"] = "reveal_feather".into());
        reject(|v| v["animation"]["node"] = 4.into());
        reject(|v| v["animation"]["keys"][0]["value"] = 0.01.into());
        reject(|v| v["animation"]["keys"][3]["value"] = 0.99.into());
        reject(|v| v["animation"]["keys"][1]["at_permille"] = 667.into());
        reject(|v| v["animation"]["keys"][1]["value"] = 1.01.into());
        reject(|v| v["animation"]["unknown"] = true.into());
        reject(|v| v["animation"]["keys"][1]["ease"] = "smooth".into());
        let serialized = serde_json::to_string(&p)?;
        let second = serialized.replace(r#""animation":{"#, r#""animation":null,"animation":{"#);
        assert_ne!(second, serialized);
        assert!(serde_json::from_str::<TransitionPreset>(&second).is_err());

        let mut feather = TransitionPreset::iris();
        feather.graph.nodes[2].kind = GraphNodeKind::Constant { value: 0.42 };
        for (node, field, label) in [
            (NodeId(5), PublishedField::RevealFeather, "Feather"),
            (NodeId(3), MIX, "Constant"),
        ] {
            feather.publish_parameter(PublishedParameter {
                node,
                field,
                label: label.into(),
            })?;
        }
        feather.set_published_animation(
            NodeId(5),
            PublishedField::RevealFeather,
            Some(keys(&[(0, 0.25), (1000, 0.1)])),
        )?;
        let exact = serde_json::to_vec(&feather)?;
        assert_eq!(feather.version, ANIMATED_PRESET_VERSION);
        assert!(!feather.can_animate_published(NodeId(3), MIX));
        assert!(feather
            .set_published_animation(NodeId(3), MIX, Some(nonlinear()))
            .is_err());
        assert!(feather
            .set_published_animation(NodeId(3), MIX, None)
            .is_err());
        assert_eq!(serde_json::to_vec(&feather)?, exact);
        Ok(())
    }
}

#[cfg(test)]
mod outgoing_hold_tests {
    use super::*;
    use serde_json::{json, Value};

    const RECT: HoldRect = HoldRect {
        x0: 1251,
        y0: 3737,
        x1: 7781,
        y1: 9001,
    };
    const HOLD: OutgoingHold = OutgoingHold::FirstOverlapA { rect: RECT };
    const MIX: PublishedField = PublishedField::ConstantValue;

    fn keys(last: f32) -> Vec<PublishedCurveKey> {
        vec![
            PublishedCurveKey {
                at_permille: 0,
                value: 0.0,
            },
            PublishedCurveKey {
                at_permille: 1000,
                value: last,
            },
        ]
    }

    fn legacy_presets() -> Result<[TransitionPreset; 5]> {
        let v1 = TransitionPreset::sweep();
        let v2 = TransitionPreset::keyframed_mix();
        let mut v3 = TransitionPreset::iris();
        v3.publish_parameter(PublishedParameter {
            node: NodeId(5),
            field: PublishedField::RevealFeather,
            label: "Feather".into(),
        })?;
        v3.set_published_animation(NodeId(5), PublishedField::RevealFeather, Some(keys(0.25)))?;
        let v4 = TransitionPreset::weight_combine(WeightCombineOp::Min);
        let mut v5 = v2.clone();
        v5.set_published_animation(NodeId(3), MIX, Some(keys(1.0)))?;
        Ok([v1, v2, v3, v4, v5])
    }

    #[test]
    fn exact_even_half_open_canvas_edges_and_collapse() -> Result<()> {
        assert_eq!(HOLD.rect(), RECT);
        assert_eq!(RECT.pixel_bounds(1280, 720)?, [160, 268, 994, 648]);
        assert_eq!(RECT.pixel_bounds(640, 360)?, [80, 134, 496, 324]);
        let all = HoldRect {
            x0: 0,
            y0: 0,
            x1: 10_000,
            y1: 10_000,
        };
        assert_eq!(all.pixel_bounds(2, 2)?, [0, 0, 2, 2]);
        assert_eq!(all.pixel_bounds(u32::MAX - 1, 2)?, [0, 0, u32::MAX - 1, 2]);
        for (w, h) in [(0, 720), (1280, 0), (1, 720), (1280, 361), (641, 360)] {
            assert!(RECT.pixel_bounds(w, h).is_err());
        }
        let one_unit = HoldRect {
            x1: RECT.x0 + 1,
            ..RECT
        };
        one_unit.validate()?;
        assert!(one_unit.pixel_bounds(1280, 720).is_err());
        let exactly_one_cell = HoldRect {
            x0: 2500,
            x1: 5000,
            y0: 5000,
            y1: 10_000,
        };
        assert_eq!(exactly_one_cell.pixel_bounds(8, 4)?, [2, 2, 4, 4]);
        for bad in [
            HoldRect {
                x1: RECT.x0,
                ..RECT
            },
            HoldRect {
                y0: RECT.y1 + 1,
                ..RECT
            },
            HoldRect { x1: 10_001, ..RECT },
            HoldRect {
                y1: u16::MAX,
                ..RECT
            },
        ] {
            assert!(bad.validate().is_err());
            assert!(bad.pixel_bounds(1280, 720).is_err());
        }
        Ok(())
    }

    #[test]
    fn hold_is_an_atomic_wrapper_around_only_static_graph_v1() -> Result<()> {
        let mut aliases = TransitionPreset::keyframed_mix();
        let before = aliases.clone();
        let prior_bytes = serde_json::to_vec(&before)?;
        let prior_cost = before.render_complexity()?;
        let a = [12, 42, 100, 230];
        let b = [200, 33, 6, 10];
        let baseline = before.graph.compile()?.render_pixel(a, b, 0.25)?;

        aliases.set_outgoing_hold(Some(HOLD))?;
        assert_eq!(aliases.version, OUTGOING_HOLD_PRESET_VERSION);
        assert_eq!(aliases.graph, before.graph);
        assert_eq!(aliases.published, before.published);
        assert_eq!(aliases.render_complexity()?, prior_cost);
        assert_eq!(aliases.graph.compile()?.render_pixel(a, b, 0.25)?, baseline);
        assert!(!aliases.can_animate_published(NodeId(3), MIX));
        let active = aliases.clone();
        let invalid = OutgoingHold::FirstOverlapA {
            rect: HoldRect {
                x1: RECT.x0,
                ..RECT
            },
        };
        assert!(aliases.set_outgoing_hold(Some(invalid)).is_err());
        assert!(aliases
            .set_published_animation(NodeId(3), MIX, Some(keys(1.0)))
            .is_err());
        assert_eq!(aliases, active);

        // A legitimate static edit keeps the new envelope; Clear restores
        // the prior version, not a hard-coded v1, and carries no rectangle.
        aliases.set_published_value(NodeId(3), MIX, 0.75)?;
        assert_eq!(aliases.version, OUTGOING_HOLD_PRESET_VERSION);
        assert_eq!(aliases.outgoing_hold, Some(HOLD));
        aliases.set_published_value(NodeId(3), MIX, 0.5)?;
        aliases.set_outgoing_hold(None)?;
        assert_eq!(serde_json::to_vec(&aliases)?, prior_bytes);
        aliases.unpublish_parameter(NodeId(3), MIX)?;
        assert_eq!(aliases.version, PRESET_VERSION);
        let prior_v1 = serde_json::to_vec(&aliases)?;
        aliases.set_outgoing_hold(Some(HOLD))?;
        aliases.sync_graph_envelope();
        assert_eq!(aliases.version, OUTGOING_HOLD_PRESET_VERSION);
        assert_eq!(aliases.graph.version, 1);
        aliases.set_outgoing_hold(None)?;
        assert_eq!(serde_json::to_vec(&aliases)?, prior_v1);

        for mut unsupported in legacy_presets()?.into_iter().filter(|p| p.version != 2) {
            let bytes = serde_json::to_vec(&unsupported)?;
            assert!(unsupported.set_outgoing_hold(Some(HOLD)).is_err());
            assert_eq!(serde_json::to_vec(&unsupported)?, bytes);
        }
        Ok(())
    }

    #[test]
    fn hold_v6_named_wire_rejects_malformed_and_retagged_inputs() -> Result<()> {
        let mut p = TransitionPreset::keyframed_mix();
        p.set_outgoing_hold(Some(HOLD))?;
        let wire = serde_json::to_value(&p)?;
        let expected = json!({
            "kind": "first_overlap_a",
            "rect": {"x0":1251,"y0":3737,"x1":7781,"y1":9001}
        });
        assert_eq!(wire["outgoing_hold"], expected);
        let raw = serde_json::to_string(&p)?;
        assert_eq!(serde_json::from_str::<TransitionPreset>(&raw)?, p);
        assert_eq!(serde_json::from_value::<TransitionPreset>(wire.clone())?, p);
        let reject = |value: Value| {
            assert!(
                serde_json::from_slice::<TransitionPreset>(&serde_json::to_vec(&value).unwrap())
                    .is_err(),
                "unexpectedly accepted {value}"
            );
        };

        // Refuse the new field for every old envelope even on a valid
        // legacy graph, and refuse v6 with an omitted or misspecified field.
        for ver in 1..=5 {
            let mut bad = wire.clone();
            bad["version"] = ver.into();
            reject(bad);
        }
        let mut missing = wire.clone();
        missing.as_object_mut().unwrap().remove("outgoing_hold");
        reject(missing);
        for bad in [
            Value::Null,
            json!([]),
            json!(["first_overlap_a", expected["rect"]]),
            json!({"kind":"first_overlap_b","rect":expected["rect"]}),
            json!({"kind":"first_overlap_a","rect":[1251,3737,7781,9001]}),
            json!({"kind":"first_overlap_a","rect":expected["rect"],"path":"source.mov"}),
            json!({"kind":"first_overlap_a","rect":expected["rect"],"ordinal":0}),
            json!({"kind":"first_overlap_a","rect":{"x0":1251,"y0":3737,"x1":7781}}),
            json!({"kind":"first_overlap_a","rect":{"x0":1251,"y0":3737,"x1":7781,"y1":9001,"invert":false}}),
            json!({"kind":"first_overlap_a","rect":{"x0":1251.0,"y0":3737,"x1":7781,"y1":9001}}),
            json!({"kind":"first_overlap_a","rect":{"x0":-1,"y0":3737,"x1":7781,"y1":9001}}),
            json!({"kind":"first_overlap_a","rect":{"x0":1251,"y0":3737,"x1":10001,"y1":9001}}),
            json!({"kind":"first_overlap_a","rect":{"x0":1251,"y0":9001,"x1":7781,"y1":9001}}),
        ] {
            let mut candidate = wire.clone();
            candidate["outgoing_hold"] = bad;
            reject(candidate);
        }
        for (needle, replacement) in [
            (
                r#""outgoing_hold":{"#,
                r#""outgoing_hold":null,"outgoing_hold":{"#,
            ),
            (
                r#""kind":"first_overlap_a""#,
                r#""kind":"first_overlap_a","kind":"first_overlap_a""#,
            ),
            (r#""x0":1251"#, r#""x0":1251,"x0":1200"#),
        ] {
            let duplicate = raw.replacen(needle, replacement, 1);
            assert_ne!(duplicate, raw);
            assert!(serde_json::from_str::<TransitionPreset>(&duplicate).is_err());
        }

        for unsupported in legacy_presets()?.into_iter().filter(|p| p.version != 2) {
            let mut candidate = serde_json::to_value(unsupported)?;
            candidate["version"] = json!(6);
            candidate["outgoing_hold"] = expected.clone();
            reject(candidate);
        }
        reject(json!([6, p.name, p.graph, p.published, null, expected]));
        Ok(())
    }

    #[test]
    fn old_v1_through_v5_files_match_the_existing_writer_shape_and_open() -> Result<()> {
        #[derive(Serialize)]
        struct Existing<'a> {
            version: u32,
            name: &'a str,
            graph: &'a TransitionGraph,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            published: &'a Vec<PublishedParameter>,
            #[serde(skip_serializing_if = "Option::is_none")]
            animation: &'a Option<PublishedAnimation>,
        }

        let temp = tempfile::tempdir()?;
        for (index, preset) in legacy_presets()?.into_iter().enumerate() {
            assert_eq!(preset.version, index as u32 + 1);
            let expected = format!(
                "{}\n",
                serde_json::to_string_pretty(&Existing {
                    version: preset.version,
                    name: &preset.name,
                    graph: &preset.graph,
                    published: &preset.published,
                    animation: &preset.animation,
                })?
            );
            let path = temp
                .path()
                .join(format!("legacy-{}.ktransition", preset.version));
            preset.save_new(&path)?;
            assert_eq!(fs::read(&path)?, expected.as_bytes());
            assert_eq!(TransitionPreset::load(&path)?, preset);

            // The old derived reader's positional wire predates the new
            // named-only hold; its old shape remains accepted as before.
            let mut old_sequence = vec![
                json!(preset.version),
                json!(preset.name),
                json!(preset.graph),
            ];
            if !preset.published.is_empty() {
                old_sequence.push(json!(preset.published));
            }
            if let Some(curve) = &preset.animation {
                old_sequence.push(json!(curve));
            }
            assert_eq!(
                serde_json::from_value::<TransitionPreset>(json!(old_sequence))?,
                preset
            );
        }

        let mut preset = TransitionPreset::keyframed_mix();
        let existing_path = temp.path().join("legacy-2.ktransition");
        let before = fs::read(&existing_path)?;
        preset.set_outgoing_hold(Some(HOLD))?;
        let held = temp.path().join("new-6.ktransition");
        preset.save_new(&held)?;
        assert_eq!(TransitionPreset::load(&held)?, preset);
        assert!(preset.save_new(&existing_path).is_err());
        assert_eq!(fs::read(&existing_path)?, before);
        Ok(())
    }
}
