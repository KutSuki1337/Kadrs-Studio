//! Compile a validated, closed Transition Lab preset to FFmpeg's xfade math.
//! Both sources already run on the identical normalized V1 picture clock.
//! Every image node is an affine combination of that same A/B sample, so
//! a graph needs just one scalar B weight, not intermediate pictures.

use crate::foundation::graph::{
    GraphEase, GraphNodeKind, NodeId, PublishedAnimation, PublishedField, RevealShape,
    TransitionPreset, WeightCombineOp, WEIGHT_COMBINE_PRESET_VERSION,
};
use crate::motion_transition::{is_twin_mix_curve, MotionTransition, MotionTransitionSide};
use anyhow::{ensure, Context, Result};
use std::{
    collections::BTreeMap,
    fmt::{self, Write as _},
};

pub(crate) const MAX_FRAME_PIXELS: u128 = 8_294_400;
pub(crate) const MAX_PIXEL_FRAMES: u128 = 240_000_000;
pub(crate) const MAX_WEIGHTED_PIXEL_FRAMES: u128 = 8_160_000_000;
const MAX_EXPRESSION_BYTES: usize = 16 * 1024;
const EXPRESSION_TOO_LONG: &str =
    "Graph transition expression exceeds 16 KiB; simplify the reachable graph";

/// The checked DAG cost is the first bound; before appending any text,
/// also bound its formatting buffer. Repeated shared children cannot
/// temporarily build a string larger than the final per-node/graph cap.
fn bounded_text(parts: fmt::Arguments<'_>) -> Result<String> {
    bounded_text_with_limit(parts, MAX_EXPRESSION_BYTES, EXPRESSION_TOO_LONG)
}

fn bounded_text_with_limit(
    parts: fmt::Arguments<'_>,
    limit: usize,
    too_long: &'static str,
) -> Result<String> {
    struct Text(String, usize);
    impl fmt::Write for Text {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            if text.len() > self.1 - self.0.len() {
                return Err(fmt::Error);
            }
            self.0.reserve_exact(text.len());
            self.0.push_str(text);
            Ok(())
        }
    }
    let mut output = Text(String::new(), limit);
    output.write_fmt(parts).context(too_long)?;
    Ok(output.0)
}
// The existing programme limits are a 60 s seam and 240 output FPS.
// Within this bound xfade's float P can reliably recover the integer
// ordinal and the integer key products are exactly representable in AVExpr.
const MAX_ANIMATED_OVERLAP_FRAMES: u64 = 14_400;
pub(crate) const MAX_DRIFT_FRAME_PIXELS: u128 = 3_686_400;
pub(crate) const MAX_DRIFT_PIXEL_FRAMES: u128 = 64_000_000;
const DRIFT_COMPLEXITY: u32 = 64;
const MAX_DRIFT_EXPRESSION_BYTES: usize = 24 * 1024;
const DRIFT_EXPRESSION_TOO_LONG: &str =
    "Motion transition expression exceeds 24 KiB; simplify the reachable graph";

pub(crate) struct CompiledTransition {
    /// This string is assembled exclusively from fixed tokens and validated
    /// numbers. No names, external filenames, or serialized strings enter it.
    pub(crate) expression: String,
    pub(crate) complexity: u32,
}

pub(crate) fn compile(preset: &TransitionPreset, frames: u64) -> Result<CompiledTransition> {
    compile_with_drift(preset, frames, None)
}

pub(crate) fn compile_with_drift(
    preset: &TransitionPreset,
    frames: u64,
    drift: Option<Drift>,
) -> Result<CompiledTransition> {
    ensure!(
        frames != 0,
        "Graph transition requires at least one overlap frame"
    );
    ensure!(
        preset.version != WEIGHT_COMBINE_PRESET_VERSION || drift.is_none(),
        "Transition Lab Weight Combine cannot be combined with Twin Drift"
    );
    ensure!(
        preset.outgoing_hold.is_none() || drift.is_none(),
        "Transition Lab Hold cannot be combined with Twin Drift"
    );
    if preset.animation.is_some() {
        ensure!(
            drift.is_none() || is_twin_mix_curve(preset),
            "Only a direct published Mix A/B curve can be combined with Twin Drift"
        );
        ensure!(
            frames <= MAX_ANIMATED_OVERLAP_FRAMES,
            "Animated Graph transition exceeds {MAX_ANIMATED_OVERLAP_FRAMES} overlap frames"
        );
    }
    let complexity = preset.render_complexity()?;
    let kinds: BTreeMap<_, _> = preset.graph.nodes.iter().map(|n| (n.id, n.kind)).collect();
    // FFmpeg xfade P counts down from 1 through the overlap. Its internal
    // progress is a float; recover the exact integer seam index before
    // dividing so a hard Reveal boundary at an equal pixel center is stable.
    let ordinal = preset
        .animation
        .as_ref()
        .map(|_| format!("clip(round((1-P)*{frames}),0,{frames})"));
    let clock = if let Some(i) = &ordinal {
        format!("({i}/{frames})")
    } else {
        // Keep the legacy expression byte-exact.
        format!("(round((1-P)*{frames})/{frames})")
    };
    let animated = preset
        .animation
        .as_ref()
        .zip(ordinal.as_ref())
        .map(|(curve, i)| -> Result<_> {
            Ok((curve.node, curve.field, scalar_curve(curve, i, frames)?))
        })
        .transpose()?;
    let mut compiler = Compiler {
        clock: &clock,
        kinds,
        emitted: BTreeMap::new(),
        animated,
    };
    let alpha = compiler.weight(preset.graph.output.node)?;
    let ordinary = if let Some(i) = &ordinal {
        // Clean programme endpoints even if a custom graph feeds Reveal
        // with a Constant. In particular a one-frame overlap is exactly A.
        bounded_text(format_args!(
            "if(lte({i},0),A,if(gte({i},{frames}),B,round(lerp(A,B,{alpha}))))"
        ))?
    } else {
        bounded_text(format_args!("round(lerp(A,B,{alpha}))"))?
    };
    let expression = if let Some(drift) = drift {
        drift.expression(&clock, &alpha, ordinal.as_deref().map(|i| (i, frames)))?
    } else {
        ordinary
    };
    ensure!(
        expression.len() <= MAX_DRIFT_EXPRESSION_BYTES,
        "{DRIFT_EXPRESSION_TOO_LONG}"
    );
    debug_assert!(expression
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"(),.+-*/".contains(&b)));
    Ok(CompiledTransition {
        complexity: complexity + u32::from(drift.is_some()) * DRIFT_COMPLEXITY,
        expression,
    })
}

/// A single continuous displacement per side and axis, in pixels of the
/// current square-pixel output. The time-polynomial factors are expanded
/// with no AVExpr scratch state shared across FFmpeg render slices.
#[derive(Clone, Copy)]
pub(crate) struct Drift {
    // For A: shift(p) = 16*p²*(1-p)²*(offset + slope*(p-0.5)).
    // B uses the exact opposite displacement.
    axes: [(f64, f64); 2],
}

impl Drift {
    pub(crate) fn new(motion: &MotionTransition, frames: u64, w: u32, h: u32) -> Option<Self> {
        if motion.strength == 0.0 || frames <= 1 {
            return None;
        }
        let extent = |side: &MotionTransitionSide| {
            // The stamps were measured on the observed squared-pixel
            // fitted image, not the letterbox. Match canvas_filter's even
            // floor on the output using that measured aspect ratio.
            let (sw, sh) = (u64::from(side.fit_width), u64::from(side.fit_height));
            let bw = (u64::from(h) * sw / sh).min(u64::from(w));
            let bh = (u64::from(w) * sh / sw).min(u64::from(h));
            [(bw & !1).max(2) as f64, (bh & !1).max(2) as f64]
        };
        let (a, b) = (extent(&motion.a), extent(&motion.b));
        let dt = frames as f64 / f64::from(motion.fps);
        let half = 0.5 * f64::from(motion.strength);
        let axes = [
            (
                half * f64::from(motion.phase_x) * f64::from(w),
                half * dt * (f64::from(motion.b.vx) * b[0] - f64::from(motion.a.vx) * a[0]),
            ),
            (
                half * f64::from(motion.phase_y) * f64::from(h),
                half * dt * (f64::from(motion.b.vy) * b[1] - f64::from(motion.a.vy) * a[1]),
            ),
        ];
        axes.iter()
            .any(|&(phase, slope)| phase != 0.0 || slope != 0.0)
            .then_some(Self { axes })
    }

    fn expression(
        self,
        p: &str,
        alpha: &str,
        animated_clock: Option<(&str, u64)>,
    ) -> Result<String> {
        let g = format!("pow(({p})*(1-({p})),2)");
        let coordinate = |axis: usize, opposite: bool| {
            let (position, bound) = [("X", "W"), ("Y", "H")][axis];
            let (phase, slope) = self.axes[axis];
            if phase == 0.0 && slope == 0.0 {
                return position.to_owned();
            }
            let side = if opposite { '+' } else { '-' };
            // Inverse fetch, nearest sample. Smear the full composited
            // canvas edge (including opaque black letterbox), not wrap.
            if slope == 0.0 {
                let constant = 16.0 * phase;
                format!("clip(floor({position}+0.5{side}(({constant})*{g})),0,{bound}-1)")
            } else {
                let constant = 16.0 * slope;
                let offset = 16.0 * (phase - 0.5 * slope);
                format!("clip(floor({position}+0.5{side}((({offset})+({constant})*{p})*{g})),0,{bound}-1)")
            }
        };
        let fetch = |source: char, opposite: bool| {
            let xy = format!("{},{}", coordinate(0, opposite), coordinate(1, opposite));
            format!(
                "if(eq(PLANE,0),{source}0({xy}),if(eq(PLANE,1),{source}1({xy}),{source}2({xy})))"
            )
        };
        let a = fetch('a', false);
        let b = fetch('b', true);
        // Static Twin keeps its original expression. An animated Mix shares
        // the plain Mix's integer clock and hard endpoints, but its interior
        // lerps the same nearest-pixel A/B fetches as ordinary Twin Drift.
        if let Some((i, frames)) = animated_clock {
            bounded_text_with_limit(
                format_args!(
                    "if(lte({i},0),A,if(gte({i},{frames}),B,round(lerp({a},{b},{alpha}))))"
                ),
                MAX_DRIFT_EXPRESSION_BYTES,
                DRIFT_EXPRESSION_TOO_LONG,
            )
        } else {
            bounded_text_with_limit(
                format_args!("round(lerp({a},{b},{alpha}))"),
                MAX_DRIFT_EXPRESSION_BYTES,
                DRIFT_EXPRESSION_TOO_LONG,
            )
        }
    }
}

struct Compiler<'a> {
    clock: &'a str,
    kinds: BTreeMap<NodeId, GraphNodeKind>,
    emitted: BTreeMap<NodeId, String>,
    animated: Option<(NodeId, PublishedField, String)>,
}

impl Compiler<'_> {
    fn weight(&mut self, node: NodeId) -> Result<String> {
        if let Some(text) = self.emitted.get(&node) {
            return Ok(text.clone());
        }
        let kind = *self.kinds.get(&node).context("Missing graph render node")?;
        let text = match kind {
            GraphNodeKind::SourceA => "0".into(),
            GraphNodeKind::SourceB => "1".into(),
            GraphNodeKind::Constant { value } => match &self.animated {
                // Validation has already verified the sole direct A/B
                // Crossfade caller; do not substitute other constants.
                Some((id, PublishedField::ConstantValue, curve)) if *id == node => curve.clone(),
                _ => f64::from(value).to_string(),
            },
            GraphNodeKind::Progress { ease } => match ease {
                GraphEase::Linear => self.clock.to_owned(),
                GraphEase::Smooth => smooth(self.clock)?,
            },
            GraphNodeKind::Reveal {
                progress,
                shape,
                feather,
            } => {
                let p = self.weight(progress.node)?;
                match &self.animated {
                    Some((id, PublishedField::RevealFeather, curve)) if *id == node => {
                        animated_reveal(&p, shape, curve)?
                    }
                    _ => reveal(&p, shape, f64::from(feather))?,
                }
            }
            GraphNodeKind::WeightCombine { a, b, op } => {
                // Validation requires both inputs to be scalar Weight and
                // charges both expansions, even when they share one node.
                // Never interpret a string (label, wire value, or otherwise)
                // as an AVExpr function. This uses a closed enum only.
                let function = match op {
                    WeightCombineOp::Min => "min",
                    WeightCombineOp::Max => "max",
                };
                let a = self.weight(a.node)?;
                let b = self.weight(b.node)?;
                bounded_text(format_args!("{function}({a},{b})"))?
            }
            GraphNodeKind::Crossfade { a, b, weight } => {
                match (self.kinds[&a.node], self.kinds[&b.node]) {
                    (GraphNodeKind::SourceA, GraphNodeKind::SourceB) => self.weight(weight.node)?,
                    (GraphNodeKind::SourceB, GraphNodeKind::SourceA) => {
                        bounded_text(format_args!("(1-({}))", self.weight(weight.node)?))?
                    }
                    (GraphNodeKind::SourceA, GraphNodeKind::SourceA) => "0".into(),
                    (GraphNodeKind::SourceB, GraphNodeKind::SourceB) => "1".into(),
                    _ if a.node == b.node => self.weight(a.node)?,
                    _ => bounded_text(format_args!(
                        "lerp({},{},{})",
                        self.weight(a.node)?,
                        self.weight(b.node)?,
                        self.weight(weight.node)?
                    ))?,
                }
            }
        };
        // Also bound the temporary expansions held in the memoization map.
        // Validation's reachable cost cap runs before any text expansion.
        ensure!(text.len() <= MAX_EXPRESSION_BYTES, "{EXPRESSION_TOO_LONG}");
        self.emitted.insert(node, text.clone());
        Ok(text)
    }
}

fn smooth(t: &str) -> Result<String> {
    bounded_text(format_args!("(pow({t},2)*(3-2*({t})))"))
}

fn reveal_distance(shape: RevealShape) -> String {
    const U: &str = "((X+0.5)/W)";
    const V: &str = "((Y+0.5)/H)";
    match shape {
        RevealShape::LeftToRight => U.into(),
        RevealShape::RightToLeft => format!("(1-{U})"),
        RevealShape::TopToBottom => V.into(),
        RevealShape::BottomToTop => format!("(1-{V})"),
        RevealShape::Diagonal => format!("(({U}+{V})*0.5)"),
        RevealShape::Radial => format!(
            "(hypot(2*{U}-1,2*{V}-1)*{})",
            std::f64::consts::FRAC_1_SQRT_2
        ),
    }
}

fn reveal(p: &str, shape: RevealShape, feather: f64) -> Result<String> {
    let distance = reveal_distance(shape);
    if feather == 0.0 {
        // At time zero even an exact radial center must retain A.
        bounded_text(format_args!("if(gt({p},0),gte({p},{distance}),0)"))
    } else {
        let span = 2.0 * feather;
        // Exact p=0/1 are implicit: distances are in [0,1] and the sample
        // is the center of a finite pixel, so the normalized band clamps
        // correctly at both endpoints without another repeated branch.
        let z = bounded_text(format_args!(
            "clip((({p})*{}-{distance})/{span},0,1)",
            1.0 + span
        ))?;
        smooth(&z)
    }
}

/// AVExpr evaluation is pure, with no evaluator scratch cells shared
/// between workers. Integer comparisons are i*1000 versus key*N. A key
/// crossing always picks the next interval at interpolation amount zero,
/// so the authored value (including exact zero) survives the crossing.
fn scalar_curve(animation: &PublishedAnimation, i: &str, frames: u64) -> Result<String> {
    let x = bounded_text(format_args!("({i}*1000)"))?;
    let mut intervals = animation.keys.windows(2).rev();
    let segment = |keys: &[crate::foundation::graph::PublishedCurveKey]| -> Result<(u64, String)> {
        let left = keys[0];
        let right = keys[1];
        let a = f64::from(left.value);
        let b = f64::from(right.value);
        let start = u64::from(left.at_permille) * frames;
        let end = u64::from(right.at_permille) * frames;
        if a == b {
            return Ok((end, a.to_string()));
        }
        let span = end - start;
        Ok((
            end,
            bounded_text(format_args!("lerp({a},{b},({x}-{start})/{span})"))?,
        ))
    };
    // Validated animation always has two or more noncoincident keys.
    // The final target at i=N is virtual; the parent expression has
    // already selected opaque B instead of asking for a curve value.
    let (_, last) = segment(intervals.next().expect("validated animation has keys"))?;
    intervals.try_fold(last, |tail, keys| {
        let (end, piece) = segment(keys)?;
        bounded_text(format_args!("if(lt({x},{end}),{piece},{tail})"))
    })
}

fn animated_reveal(p: &str, shape: RevealShape, feather: &str) -> Result<String> {
    let distance = reveal_distance(shape);
    // Algebraically the legacy soft band. Do not divide by zero even
    // when the curve reaches an authored zero between soft frames.
    let z = bounded_text(format_args!(
        "clip(({p})+(({p})-{distance})/(2*({feather})),0,1)"
    ))?;
    let soft = smooth(&z)?;
    bounded_text(format_args!(
        "if(lte({p},0),0,if(gte({p},1),1,if(eq({feather},0),gte({p},{distance}),{soft})))"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foundation::graph::{GraphNode, PortRef};
    use crate::media::{command, MediaTools};

    const WIDTH: u32 = 9;
    const HEIGHT: u32 = 5;
    const OVERLAP: u64 = 12;
    const OFFSET: u64 = 3;

    fn shaped(shape: RevealShape, feather: f32, ease: GraphEase) -> TransitionPreset {
        let mut preset = TransitionPreset::sweep();
        preset.graph.nodes[2].kind = GraphNodeKind::Progress { ease };
        preset.graph.nodes[4].kind = GraphNodeKind::Reveal {
            progress: PortRef::weight(NodeId(3)),
            shape,
            feather,
        };
        preset
    }

    fn nested() -> TransitionPreset {
        let mut preset = TransitionPreset::iris();
        preset.name = "унутренний [переход];' sidecar ".into();
        preset.graph.nodes.extend([
            GraphNode {
                id: NodeId(6),
                kind: GraphNodeKind::Constant { value: 0.21 },
            },
            GraphNode {
                id: NodeId(7),
                kind: GraphNodeKind::Crossfade {
                    a: PortRef::rgba(NodeId(1)),
                    b: PortRef::rgba(NodeId(2)),
                    weight: PortRef::weight(NodeId(6)),
                },
            },
            GraphNode {
                id: NodeId(8),
                kind: GraphNodeKind::Crossfade {
                    a: PortRef::rgba(NodeId(7)),
                    b: PortRef::rgba(NodeId(2)),
                    weight: PortRef::weight(NodeId(5)),
                },
            },
            GraphNode {
                id: NodeId(9),
                kind: GraphNodeKind::Crossfade {
                    a: PortRef::rgba(NodeId(2)),
                    b: PortRef::rgba(NodeId(1)),
                    weight: PortRef::weight(NodeId(6)),
                },
            },
            GraphNode {
                id: NodeId(10),
                kind: GraphNodeKind::Crossfade {
                    a: PortRef::rgba(NodeId(8)),
                    b: PortRef::rgba(NodeId(9)),
                    weight: PortRef::weight(NodeId(3)),
                },
            },
        ]);
        preset.graph.output = PortRef::rgba(NodeId(10));
        preset
    }

    fn micros(frames: u64, fps: u32) -> String {
        format!("{:.6}", frames as f64 / f64::from(fps))
    }

    fn source(fps: u32, right: bool, clip_frames: u64) -> String {
        let values = if right {
            "lum='132+N*2+2*X+Y':cb='149+N*2+X+Y':cr='174+N+X+2*Y'"
        } else {
            "lum='25+N*3+X+2*Y':cb='42+N+X+Y':cr='61+N*2+2*X+Y'"
        };
        format!(
            "nullsrc=s={WIDTH}x{HEIGHT}:r={fps},format=yuv444p,geq={values},trim=end_frame={clip_frames}"
        )
    }

    fn component(right: bool, n: u64, plane: u32, x: u32, y: u32) -> f64 {
        let (n, x, y) = (n as u32, x, y);
        let sample = match (right, plane) {
            (false, 0) => 25 + n * 3 + x + 2 * y,
            (false, 1) => 42 + n + x + y,
            (false, _) => 61 + n * 2 + 2 * x + y,
            (true, 0) => 132 + n * 2 + 2 * x + y,
            (true, 1) => 149 + n * 2 + x + y,
            (true, _) => 174 + n + x + 2 * y,
        };
        f64::from(sample)
    }

    fn ffmpeg_render_expression(
        tools: &MediaTools,
        fps: u32,
        expression: &str,
        overlap: u64,
    ) -> Vec<u8> {
        let clip_frames = overlap + OFFSET;
        let timebase =
            format!("settb=expr=1/{fps},setpts=N,fps=fps={fps}:start_time=0:eof_action=pass");
        let filter = format!(
            "[0:v]{timebase}[a];[1:v]{timebase}[b];\
             [a][b]xfade=transition=custom:expr='{expression}':duration={}:offset={},settb=expr=1/{fps},setpts=N",
            micros(overlap, fps),
            micros(OFFSET, fps)
        );
        let output = command(tools.ffmpeg())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-filter_threads",
                "1",
                "-filter_complex_threads",
                "2",
                "-f",
                "lavfi",
                "-i",
                &source(fps, false, clip_frames),
                "-f",
                "lavfi",
                "-i",
                &source(fps, true, clip_frames),
                "-filter_complex",
                &filter,
                "-c:v",
                "rawvideo",
                "-threads:v",
                "1",
                "-pix_fmt",
                "yuv444p",
                "-fps_mode",
                "passthrough",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{filter}",
            String::from_utf8_lossy(&output.stderr)
        );

        let stride = (WIDTH * HEIGHT * 3) as usize;
        assert_eq!(
            output.stdout.len(),
            stride * (clip_frames + OFFSET) as usize,
            "no lost, duplicated, or synthetic tail frames ({fps} FPS)"
        );
        output.stdout
    }

    fn ffmpeg_compare_pair(
        tools: &MediaTools,
        fps: u32,
        preset: &TransitionPreset,
        overlap: u64,
        weight: &dyn Fn(u64, u32, u32) -> f64,
    ) {
        let clip_frames = overlap + OFFSET;
        let compiled = compile(preset, overlap).unwrap();
        assert!(!compiled.expression.contains("sidecar"));
        let bytes = ffmpeg_render_expression(tools, fps, &compiled.expression, overlap);
        let stride = (WIDTH * HEIGHT * 3) as usize;
        for (frame, bytes) in bytes.chunks_exact(stride).enumerate() {
            let frame = frame as u64;
            for plane in 0..3 {
                for y in 0..HEIGHT {
                    for x in 0..WIDTH {
                        let a = component(false, frame, plane, x, y);
                        let b = component(true, frame.saturating_sub(OFFSET), plane, x, y);
                        let (expected, tolerance) = if frame < OFFSET {
                            (a as u8, 0)
                        } else if frame >= clip_frames {
                            (b as u8, 0)
                        } else {
                            let w = weight(frame - OFFSET, x, y);
                            // Exactly preserve opaque samples. Only fractional
                            // blend half-ties may differ by one due to fused vs.
                            // separate floating-point steps in the two evaluators.
                            let eps = u8::from(w > 0.0 && w < 1.0);
                            ((a + (b - a) * w).round() as u8, eps)
                        };
                        let got = bytes[((plane * HEIGHT + y) * WIDTH + x) as usize];
                        assert!(
                            got.abs_diff(expected) <= tolerance,
                            "{} {fps} fps, frame {frame}, plane {plane} ({x},{y}): got {got}, expected {expected}",
                            preset.name
                        );
                    }
                }
            }
        }
    }

    fn ffmpeg_compare(tools: &MediaTools, fps: u32, preset: &TransitionPreset) {
        let graph = preset.graph.compile().unwrap();
        ffmpeg_compare_pair(tools, fps, preset, OVERLAP, &|i, x, y| {
            graph
                .weight_at(WIDTH, HEIGHT, x, y, i as f64 / OVERLAP as f64)
                .unwrap()
        });
    }

    #[test]
    fn actual_ffmpeg_uses_each_original_pair_at_24_60_120_and_opaque_endpoints() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for render tests");
        for fps in [24, 60, 120] {
            ffmpeg_compare(&tools, fps, &TransitionPreset::iris());
            ffmpeg_compare(&tools, fps, &nested());
        }
    }

    #[test]
    fn actual_ffmpeg_matches_all_six_spatial_fields() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for render tests");
        for shape in [
            RevealShape::LeftToRight,
            RevealShape::RightToLeft,
            RevealShape::TopToBottom,
            RevealShape::BottomToTop,
            RevealShape::Diagonal,
            RevealShape::Radial,
        ] {
            for feather in [0.0, 0.11] {
                ffmpeg_compare(&tools, 120, &shaped(shape, feather, GraphEase::Linear));
            }
        }
    }

    fn animated(shape: RevealShape, ease: GraphEase, keys: &[(u16, f32)]) -> TransitionPreset {
        use crate::foundation::graph::{PublishedCurveKey, PublishedField, PublishedParameter};

        let mut preset = shaped(shape, 0.037, ease);
        preset
            .publish_parameter(PublishedParameter {
                node: NodeId(5),
                field: PublishedField::RevealFeather,
                label: "Перо".into(),
            })
            .unwrap();
        preset
            .set_published_animation(
                NodeId(5),
                PublishedField::RevealFeather,
                Some(
                    keys.iter()
                        .map(|&(at_permille, value)| PublishedCurveKey { at_permille, value })
                        .collect(),
                ),
            )
            .unwrap();
        preset
    }

    fn reference_reveal(p: f64, d: f64, feather: f64) -> f64 {
        if p <= 0.0 {
            0.0
        } else if p >= 1.0 {
            1.0
        } else if feather == 0.0 {
            if p >= d {
                1.0
            } else {
                0.0
            }
        } else {
            let t = ((p * (1.0 + 2.0 * feather) - d) / (2.0 * feather)).clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        }
    }

    #[test]
    fn animated_real_ffmpeg_matches_odd_length_linear_reference_at_all_cadences() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe for animated graph");
        const ODD: u64 = 15;
        let preset = animated(
            RevealShape::Radial,
            GraphEase::Smooth,
            &[(0, 0.03125), (200, 0.25), (600, 0.0), (1000, 0.125)],
        );
        let feather = |i: u64| match i {
            // Exact known interior keys at frames 3 and 9 on a 15-frame overlap.
            0..=3 => 0.03125 + (0.25 - 0.03125) * (i as f64 / 3.0),
            4..=9 => 0.25 * ((9 - i) as f64 / 6.0),
            _ => 0.125 * ((i - 9) as f64 / 6.0),
        };
        let curve = preset.animation.as_ref().unwrap();
        assert_eq!(curve.sample_frame(3, ODD), Some(0.25));
        assert_eq!(curve.sample_frame(9, ODD), Some(0.0));
        assert_eq!(curve.sample_frame(ODD, ODD), Some(0.125));
        for fps in [24, 60, 120] {
            ffmpeg_compare_pair(&tools, fps, &preset, ODD, &|i, x, y| {
                // Physical pixel center and independent analytically sampled
                // feather, not either Rust or FFmpeg graph as oracle.
                let p = i as f64 / ODD as f64;
                let progress = p * p * (3.0 - 2.0 * p);
                let u = (f64::from(x) + 0.5) / f64::from(WIDTH);
                let v = (f64::from(y) + 0.5) / f64::from(HEIGHT);
                let d = ((2.0 * u - 1.0).powi(2) + (2.0 * v - 1.0).powi(2)).sqrt() / 2.0_f64.sqrt();
                let expected_feather = feather(i);
                assert!((curve.sample_frame(i, ODD).unwrap() - expected_feather).abs() < 1e-15);
                reference_reveal(progress, d, expected_feather)
            });
        }
    }

    #[test]
    fn animated_hard_zero_preserves_the_exact_equal_pixel_and_one_frame_is_a() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe for curve zero check");
        let preset = animated(
            RevealShape::LeftToRight,
            GraphEase::Linear,
            &[(0, 0.25), (500, 0.0), (1000, 0.25)],
        );
        assert_eq!(
            preset.animation.as_ref().unwrap().sample_frame(6, OVERLAP),
            Some(0.0)
        );
        ffmpeg_compare_pair(&tools, 120, &preset, OVERLAP, &|i, x, _| {
            let p = i as f64 / OVERLAP as f64;
            let feather = 0.25 * (2.0 * p - 1.0).abs();
            let d = (f64::from(x) + 0.5) / f64::from(WIDTH);
            reference_reveal(p, d, feather)
        });
        let mut constant_progress = preset;
        constant_progress.graph.nodes[2].kind = GraphNodeKind::Constant { value: 0.65 };
        // This valid graph does not derive all its weights from Progress.
        // The dynamic compiler still preserves the programme's only seam
        // frame as exact A and every following original B frame.
        ffmpeg_compare_pair(&tools, 24, &constant_progress, 1, &|_, _, _| 0.0);
    }

    #[test]
    fn animated_compiler_caps_drift_and_retains_legacy_static_expression_bytes() {
        use crate::foundation::graph::{PublishedField, PublishedParameter};

        let old = shaped(RevealShape::LeftToRight, 0.0, GraphEase::Linear);
        let expr = compile(&old, 7).unwrap();
        assert_eq!(
            expr.expression,
            "round(lerp(A,B,if(gt((round((1-P)*7)/7),0),gte((round((1-P)*7)/7),((X+0.5)/W)),0)))"
        );
        let mut aliases = old;
        aliases
            .publish_parameter(PublishedParameter {
                node: NodeId(5),
                field: PublishedField::RevealFeather,
                label: "Feather".into(),
            })
            .unwrap();
        let still_static = compile(&aliases, 7).unwrap();
        assert_eq!(still_static.expression, expr.expression);
        assert_eq!(still_static.complexity, expr.complexity);
        let dynamic = animated(
            RevealShape::Radial,
            GraphEase::Smooth,
            &[(0, 0.25), (201, 0.0), (683, 0.15), (1000, 0.23)],
        );
        let complex = compile(&dynamic, MAX_ANIMATED_OVERLAP_FRAMES).unwrap();
        assert!(complex.expression.len() < MAX_EXPRESSION_BYTES);
        assert!(complex.complexity > expr.complexity);
        assert!(!complex.expression.contains("st(") && !complex.expression.contains("ld("));
        assert!(compile(&dynamic, MAX_ANIMATED_OVERLAP_FRAMES + 1).is_err());
        let drift = Drift {
            axes: [(0.0, 0.0); 2],
        };
        let reason = compile_with_drift(&dynamic, 7, Some(drift))
            .err()
            .unwrap()
            .to_string();
        assert!(reason.contains("Twin Drift"));
    }

    fn nonlinear_mix() -> TransitionPreset {
        use crate::foundation::graph::PublishedCurveKey;

        let mut preset = TransitionPreset::keyframed_mix();
        preset
            .set_published_animation(
                NodeId(3),
                PublishedField::ConstantValue,
                Some(
                    [(0, 0.0), (200, 0.875), (600, 0.125), (1000, 1.0)]
                        .into_iter()
                        .map(|(at_permille, value)| PublishedCurveKey { at_permille, value })
                        .collect(),
                ),
            )
            .unwrap();
        preset
    }

    #[test]
    fn animated_twin_uses_bounded_integer_mix_without_changing_static_twin() {
        use crate::foundation::graph::{HoldRect, OutgoingHold};

        let static_mix = TransitionPreset::keyframed_mix();
        let x_only = Drift {
            axes: [(1.0, 0.0), (0.0, 0.0)],
        };
        let motion_only = compile_with_drift(&static_mix, 7, Some(x_only)).unwrap();
        let p = "(round((1-P)*7)/7)";
        let g = format!("pow(({p})*(1-({p})),2)");
        let a = format!("clip(floor(X+0.5-((16)*{g})),0,W-1)");
        let b = format!("clip(floor(X+0.5+((16)*{g})),0,W-1)");
        assert_eq!(
            motion_only.expression,
            format!(
                "round(lerp(if(eq(PLANE,0),a0({a},Y),if(eq(PLANE,1),a1({a},Y),a2({a},Y))),if(eq(PLANE,0),b0({b},Y),if(eq(PLANE,1),b1({b},Y),b2({b},Y))),0.5))"
            ),
        );
        assert_eq!(
            compile(&static_mix, 7).unwrap().expression,
            "round(lerp(A,B,0.5))"
        );

        let active = nonlinear_mix();
        let standalone = compile(&active, 15).unwrap();
        let combined = compile_with_drift(&active, 15, Some(x_only)).unwrap();
        let prefix =
            "if(lte(clip(round((1-P)*15),0,15),0),A,if(gte(clip(round((1-P)*15),0,15),15),B,";
        assert!(combined.expression.starts_with(prefix));
        assert!(standalone.expression.starts_with(prefix));
        assert!(combined.expression.contains("a0(") && combined.expression.contains("b2("));
        assert!(!standalone.expression.contains("a0(") && !standalone.expression.contains("b2("));
        assert!(!combined.expression.contains("st(") && !combined.expression.contains("ld("));
        assert_eq!(
            combined.complexity,
            standalone.complexity + DRIFT_COMPLEXITY
        );
        assert!(compile_with_drift(&active, MAX_ANIMATED_OVERLAP_FRAMES, Some(x_only)).is_ok());
        assert!(
            compile_with_drift(&active, MAX_ANIMATED_OVERLAP_FRAMES + 1, Some(x_only)).is_err()
        );
        let too_large = "0".repeat(MAX_DRIFT_EXPRESSION_BYTES);
        assert!(x_only.expression(p, &too_large, Some(("N", 7))).is_err());

        // Public in-memory DTOs may be changed without going through the
        // setters. A forged weight/source direction must still fail closed.
        let mut swapped = active.clone();
        if let GraphNodeKind::Crossfade { a, b, .. } = &mut swapped.graph.nodes[3].kind {
            std::mem::swap(a, b);
        } else {
            panic!("expected direct A/B");
        }
        assert!(compile_with_drift(&swapped, 15, Some(x_only)).is_err());
        let mut hold = static_mix;
        hold.set_outgoing_hold(Some(OutgoingHold::FirstOverlapA {
            rect: HoldRect {
                x0: 2_500,
                y0: 2_500,
                x1: 7_500,
                y1: 7_500,
            },
        }))
        .unwrap();
        assert_eq!(
            compile(&hold, 7).unwrap().expression,
            "round(lerp(A,B,0.5))"
        );
        let reason = compile_with_drift(&hold, 7, Some(x_only))
            .err()
            .unwrap()
            .to_string();
        assert!(reason.contains("Hold") && reason.contains("Twin Drift"));
    }

    #[test]
    fn actual_ffmpeg_blends_both_drifted_samples_with_exact_authored_mix() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe for animated Twin Drift");
        let preset = nonlinear_mix();
        const N: u64 = 15;
        // Independent expected coordinates: polynomial envelope and exact
        // signed flat+velocity displacements, away from nearest half-ties.
        let axes = [(2.73, 2.10), (-1.41, 1.30)];
        let drift = Drift { axes };
        let mix_only = compile(&preset, N).unwrap();
        let both = compile_with_drift(&preset, N, Some(drift)).unwrap();
        let twin_only =
            compile_with_drift(&TransitionPreset::twin_drift(), N, Some(drift)).unwrap();
        let shape = |i| match i {
            // Knots at 3 and 9 are independently known for N=15; the
            // second segment intentionally decreases, unlike static Twin.
            0..=3 => 0.875 * i as f64 / 3.0,
            4..=9 => 0.875 - 0.75 * (i - 3) as f64 / 6.0,
            _ => 0.125 + 0.875 * (i - 9) as f64 / 6.0,
        };
        for fps in [24, 60, 120] {
            let runs = [&both, &mix_only, &twin_only]
                .map(|path| ffmpeg_render_expression(&tools, fps, &path.expression, N));
            let [actual, mix, twin] = &runs;
            let stride = (WIDTH * HEIGHT * 3) as usize;
            for (route, raw) in runs.iter().enumerate() {
                for (frame, bytes) in raw.chunks_exact(stride).enumerate() {
                    let frame = frame as u64;
                    for plane in 0..3 {
                        for y in 0..HEIGHT {
                            for x in 0..WIDTH {
                                let (code, tolerance) = if frame <= OFFSET {
                                    (component(false, frame, plane, x, y), 0)
                                } else if frame >= OFFSET + N {
                                    (component(true, frame - OFFSET, plane, x, y), 0)
                                } else {
                                    let i = frame - OFFSET;
                                    let p = i as f64 / N as f64;
                                    let envelope = 16.0 * p.powi(2) * (1.0 - p).powi(2);
                                    let lookup =
                                        |position: u32, bound: u32, axis: usize, side: f64| {
                                            let (offset, slope) = axes[axis];
                                            let d = if route == 1 {
                                                0.0
                                            } else {
                                                envelope * (offset + slope * (p - 0.5))
                                            };
                                            (f64::from(position) + side * d)
                                                .round()
                                                .clamp(0.0, f64::from(bound - 1))
                                                as u32
                                        };
                                    let a = component(
                                        false,
                                        frame,
                                        plane,
                                        lookup(x, WIDTH, 0, -1.0),
                                        lookup(y, HEIGHT, 1, -1.0),
                                    );
                                    let b = component(
                                        true,
                                        i,
                                        plane,
                                        lookup(x, WIDTH, 0, 1.0),
                                        lookup(y, HEIGHT, 1, 1.0),
                                    );
                                    let w = if route == 2 {
                                        p * p * (3.0 - 2.0 * p)
                                    } else {
                                        shape(i)
                                    };
                                    (a * (1.0 - w) + b * w, 1)
                                };
                                let at = ((plane * HEIGHT + y) * WIDTH + x) as usize;
                                assert!(
                                    bytes[at].abs_diff(code.round() as u8) <= tolerance,
                                    "{fps}fps route{route} ordinal{frame} plane{plane} ({x},{y}): got {} expected {code}",
                                    bytes[at],
                                );
                            }
                        }
                    }
                }
            }
            let different =
                |other: &[u8]| actual.iter().zip(other).filter(|&(a, b)| a != b).count();
            let against_mix = different(mix);
            let against_twin = different(twin);
            assert!(against_mix > 100 && against_twin > 100);
            eprintln!(
                "{fps}fps: {} physical samples per route, combined vs plain Mix {against_mix}, combined vs static Twin {against_twin}; exact opaque/exterior",
                actual.len()
            );
        }
    }

    #[test]
    fn nonfinite_and_overexpanded_graphs_fail_before_emission() {
        let mut bad = TransitionPreset::sweep();
        bad.graph.nodes[4].kind = GraphNodeKind::Reveal {
            progress: PortRef::weight(NodeId(3)),
            shape: RevealShape::Diagonal,
            feather: f32::NAN,
        };
        assert!(compile(&bad, OVERLAP).is_err());
        let mut large = TransitionPreset::iris();
        for n in 6..14 {
            large.graph.nodes.push(GraphNode {
                id: NodeId(n),
                kind: GraphNodeKind::Reveal {
                    progress: PortRef::weight(NodeId(n - 1)),
                    shape: RevealShape::Radial,
                    feather: 0.25,
                },
            });
        }
        let GraphNodeKind::Crossfade { a, b, .. } = large.graph.nodes[3].kind else {
            unreachable!()
        };
        large.graph.nodes[3].kind = GraphNodeKind::Crossfade {
            a,
            b,
            weight: PortRef::weight(NodeId(13)),
        };
        assert!(large.graph.validate().is_ok());
        let err = compile(&large, OVERLAP).err().unwrap().to_string();
        assert!(err.contains("stateless render cost"), "{err}");
    }

    #[test]
    fn combine_real_ffmpeg_orthogonal_pixel_center_oracle_all_rates() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe for Weight Combine");
        let mut checked = 0_u32;
        const ODD: u64 = 15;
        for fps in [24, 60, 120] {
            for op in [WeightCombineOp::Min, WeightCombineOp::Max] {
                // Exercise the true editable recipe and genuinely hard/soft
                // independent axes; no engine evaluator in the expectation.
                for (fx, fy) in [(0.08_f32, 0.12_f32), (0.0_f32, 0.125_f32)] {
                    let mut preset = TransitionPreset::weight_combine(op);
                    preset.name = "typed name ; ' [sidecar] %".into();
                    preset.graph.nodes[4].kind = GraphNodeKind::Reveal {
                        progress: PortRef::weight(NodeId(3)),
                        shape: RevealShape::LeftToRight,
                        feather: fx,
                    };
                    preset.graph.nodes[5].kind = GraphNodeKind::Reveal {
                        progress: PortRef::weight(NodeId(3)),
                        shape: RevealShape::TopToBottom,
                        feather: fy,
                    };
                    ffmpeg_compare_pair(&tools, fps, &preset, ODD, &|i, x, y| {
                        let p = i as f64 / ODD as f64;
                        let x = (f64::from(x) + 0.5) / f64::from(WIDTH);
                        let y = (f64::from(y) + 0.5) / f64::from(HEIGHT);
                        let ax = reference_reveal(p, x, f64::from(fx));
                        let ay = reference_reveal(p, y, f64::from(fy));
                        match op {
                            WeightCombineOp::Min => ax.min(ay),
                            WeightCombineOp::Max => ax.max(ay),
                        }
                    });
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 12);
        eprintln!(
            "{checked} real presentations at 24/60/120, {} physical Y/Cb/Cr samples; exact opaque/exterior, ≤1 for fractional rounding",
            checked * (ODD as u32 + 2 * OFFSET as u32) * WIDTH * HEIGHT * 3
        );
    }

    #[test]
    fn combine_preserves_static_first_sample_and_refuses_any_twin_drift() {
        use crate::foundation::graph::{PublishedField, PublishedParameter};
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe for Weight Combine");
        let mut preset = TransitionPreset::weight_combine(WeightCombineOp::Max);
        // No newly forced A at the only overlapping frame: valid custom
        // static graphs still sample their authored weights, like v1/v2.
        for (idx, value) in [(4, 0.25), (5, 0.625)] {
            preset.graph.nodes[idx].kind = GraphNodeKind::Constant { value };
        }
        preset
            .publish_parameter(PublishedParameter {
                node: NodeId(6),
                field: PublishedField::ConstantValue,
                label: "Ignored; ' label [token] %".into(),
            })
            .unwrap();
        let result = compile(&preset, 1).unwrap();
        assert_eq!(result.expression, "round(lerp(A,B,max(0.25,0.625)))");
        ffmpeg_compare_pair(&tools, 60, &preset, 1, &|_, _, _| 0.625);
        let reason = compile_with_drift(
            &preset,
            1,
            Some(Drift {
                axes: [(0.0, 0.0); 2],
            }),
        )
        .err()
        .unwrap()
        .to_string();
        assert!(reason.contains("Weight Combine") && reason.contains("Twin Drift"));
    }

    #[test]
    fn shared_combine_fanout_charged_before_bounded_formatting() {
        let mut preset = TransitionPreset::weight_combine(WeightCombineOp::Min);
        preset.graph.nodes.truncate(4);
        let mut previous = NodeId(3);
        for n in 7..12 {
            let id = NodeId(n);
            preset.graph.nodes.push(GraphNode {
                id,
                kind: GraphNodeKind::WeightCombine {
                    a: PortRef::weight(previous),
                    b: PortRef::weight(previous),
                    op: WeightCombineOp::Min,
                },
            });
            previous = id;
        }
        let set_weight = |preset: &mut TransitionPreset, prev| {
            preset.graph.nodes[3].kind = GraphNodeKind::Crossfade {
                a: PortRef::rgba(NodeId(1)),
                b: PortRef::rgba(NodeId(2)),
                weight: PortRef::weight(prev),
            };
        };
        set_weight(&mut preset, previous);
        let allowed = compile(&preset, OVERLAP).unwrap();
        assert_eq!(allowed.complexity, 65);
        assert_eq!(allowed.expression.matches("min(").count(), 31);
        assert_eq!(allowed.expression.matches("round((1-P)").count(), 32);
        assert!(allowed.expression.len() < MAX_EXPRESSION_BYTES);

        let id = NodeId(12);
        preset.graph.nodes.push(GraphNode {
            id,
            kind: GraphNodeKind::WeightCombine {
                a: PortRef::weight(previous),
                b: PortRef::weight(previous),
                op: WeightCombineOp::Max,
            },
        });
        set_weight(&mut preset, id);
        assert!(preset.graph.validate().is_ok());
        let rejected = compile(&preset, OVERLAP).err().unwrap().to_string();
        assert!(rejected.contains("stateless render cost 129"), "{rejected}");

        let edge = "0".repeat(MAX_EXPRESSION_BYTES - 7);
        let at_limit = bounded_text(format_args!("min({edge},0)")).unwrap();
        assert_eq!(at_limit.len(), MAX_EXPRESSION_BYTES);
        let byte_over = bounded_text(format_args!("min({edge},10)")).unwrap_err();
        assert!(byte_over.to_string().contains("16 KiB"));
    }
}
