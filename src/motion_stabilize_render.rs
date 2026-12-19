//! Compile the verified whole-clip stabilization plan for the stock FFmpeg
//! compositor. This layer consumes integer offsets, never analyzed pixels,
//! user expressions, milliseconds, or a separately sampled render clock.

use crate::motion_stabilize::StabilizePlan;
use anyhow::{ensure, Result};
use std::fmt::Write as _;

const MAX_FRAMES: usize = 360;
const LABEL: &str = "stabilized_v1";

pub(super) struct RenderPlan {
    width: u32,
    height: u32,
    crop_width: u32,
    crop_height: u32,
    x: String,
    y: String,
}

impl RenderPlan {
    pub(super) fn new(width: u32, height: u32, frames: u64, plan: &StabilizePlan) -> Result<Self> {
        ensure!(
            usize::try_from(frames).ok() == Some(plan.offsets.len())
                && (1..=MAX_FRAMES).contains(&plan.offsets.len())
                && plan.offsets[0] == [0, 0],
            "Кадровый план стабилизации не совпал с интервалом Program"
        );
        ensure!(
            (80..=1280).contains(&width)
                && (80..=1280).contains(&height)
                && u64::from(width) * u64::from(height) <= 921_600
                && width % 2 == 0
                && height % 2 == 0
                && aperture_axis(width, plan.crop_width, plan.margin_x)
                && aperture_axis(height, plan.crop_height, plan.margin_y)
                && (plan.margin_x != 0 || plan.margin_y != 0),
            "Область стабилизации не совпала с чётным растром Program"
        );
        let x = axis_expression(&plan.offsets, 0, plan.margin_x)?;
        let y = axis_expression(&plan.offsets, 1, plan.margin_y)?;
        Ok(Self {
            width,
            height,
            crop_width: plan.crop_width,
            crop_height: plan.crop_height,
            x,
            y,
        })
    }

    /// Input already has its proved native YUV420 raster, PTS and cadence.
    /// Chroma stays on the even lattice. The single restore scale converts
    /// neither matrix nor range, and must not pad or synthesize any picture.
    pub(super) fn append(&self, graph: &mut Vec<String>, input: &str) -> &'static str {
        let (w, h) = (self.crop_width, self.crop_height);
        let (x, y) = (&self.x, &self.y);
        let (width, height) = (self.width, self.height);
        graph.push(format!(
            "[{input}]crop=w={w}:h={h}:x='{x}':y='{y}':exact=1,\
             scale=w={width}:h={height}:flags=bilinear+accurate_rnd:\
             in_color_matrix=bt709:out_color_matrix=bt709:in_range=tv:out_range=tv,\
             format=yuv420p,setsar=1,\
             setparams=range=limited:colorspace=bt709:color_primaries=bt709:color_trc=bt709[{LABEL}]"
        ));
        LABEL
    }
}

fn aperture_axis(extent: u32, retained: u32, margin: u32) -> bool {
    retained >= 64
        && retained % 2 == 0
        && margin % 2 == 0
        && margin
            .checked_mul(2)
            .and_then(|removed| extent.checked_sub(removed))
            == Some(retained)
}

fn axis_expression(offsets: &[[i16; 2]], axis: usize, margin: u32) -> Result<String> {
    let mut runs = Vec::new();
    let mut max_displacement = 0;
    for (n, offset) in offsets.iter().enumerate() {
        let displacement = offset[axis];
        let magnitude = u32::from(displacement.unsigned_abs());
        ensure!(
            displacement % 2 == 0 && magnitude <= margin,
            "Окно стабилизации вышло за границы оригинала"
        );
        max_displacement = max_displacement.max(magnitude);
        // The inverse of a positive observed source shift is sampling
        // farther into that source, not a negative crop origin.
        let origin = margin as i32 + i32::from(displacement);
        if runs.last().is_none_or(|&(_, old)| old != origin) {
            runs.push((n, origin));
        }
    }
    ensure!(
        max_displacement == margin,
        "Область стабилизации не соответствует её наибольшему смещению"
    );
    let mut expr = String::new();
    emit_axis(&mut expr, &runs);
    Ok(expr)
}

fn emit_axis(expr: &mut String, runs: &[(usize, i32)]) {
    if let [(_, value)] = runs {
        write!(expr, "{value}").expect("writing to String");
        return;
    }
    let mid = runs.len() / 2;
    // At most 360 leaves, depth 9, with constant-only numeric terminals.
    write!(expr, "if(lt(n,{}),", runs[mid].0).expect("writing to String");
    emit_axis(expr, &runs[..mid]);
    expr.push(',');
    emit_axis(expr, &runs[mid..]);
    expr.push(')');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> StabilizePlan {
        StabilizePlan {
            offsets: vec![[0, 0], [4, -2], [4, -2], [-2, 6]],
            margin_x: 4,
            margin_y: 6,
            crop_width: 88,
            crop_height: 68,
            strongest_frame: 3,
        }
    }

    #[test]
    fn exact_even_windows_and_explicit_limited_restore() {
        let plan = RenderPlan::new(96, 80, 4, &fixture()).unwrap();
        assert_eq!(plan.x, "if(lt(n,1),4,if(lt(n,3),8,2))");
        assert_eq!(plan.y, "if(lt(n,1),6,if(lt(n,3),4,12))");
        let mut graph = Vec::new();
        assert_eq!(plan.append(&mut graph, "base"), LABEL);
        assert_eq!(
            graph,
            [concat!(
                "[base]crop=w=88:h=68:x='if(lt(n,1),4,if(lt(n,3),8,2))':",
                "y='if(lt(n,1),6,if(lt(n,3),4,12))':exact=1,",
                "scale=w=96:h=80:flags=bilinear+accurate_rnd:",
                "in_color_matrix=bt709:out_color_matrix=bt709:in_range=tv:out_range=tv,",
                "format=yuv420p,setsar=1,",
                "setparams=range=limited:colorspace=bt709:color_primaries=bt709:color_trc=bt709",
                "[stabilized_v1]"
            )]
        );
    }

    #[test]
    fn one_stationary_axis_has_constant_origin_and_maximum_payload_stays_bounded() {
        let mut offsets = vec![[0, 0]];
        offsets.extend((1..MAX_FRAMES).map(|n| [if n % 2 == 0 { 4 } else { -4 }, 0]));
        let x = axis_expression(&offsets, 0, 4).unwrap();
        assert_eq!(axis_expression(&offsets, 1, 0).unwrap(), "0");
        assert_eq!(x.matches("if(lt(n,").count(), MAX_FRAMES - 1);
        assert!(x.len() < 6000);
    }

    #[test]
    fn reject_count_odd_origin_noncanonical_margin_and_small_aperture() {
        let mut plan = fixture();
        assert!(RenderPlan::new(96, 80, 5, &plan).is_err());
        assert!(RenderPlan::new(96, 81, 4, &plan).is_err());
        plan.offsets[1] = [3, -2];
        assert!(RenderPlan::new(96, 80, 4, &plan).is_err());
        plan.offsets[1] = [6, -2];
        assert!(RenderPlan::new(96, 80, 4, &plan).is_err());
        plan.offsets[1] = [4, -2];
        plan.margin_x = 6;
        plan.crop_width = 84;
        assert!(RenderPlan::new(96, 80, 4, &plan).is_err());
        assert!(!aperture_axis(80, 60, 10));
    }
}
