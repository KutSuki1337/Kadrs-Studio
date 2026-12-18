//! Clip-local position/opacity animation and alpha masks. The same keyframe
//! definitions feed the editor sampler and the FFmpeg export/preview graph.

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

pub const MAX_KEYFRAMES: usize = 128;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VisualFx {
    pub keys: Vec<Keyframe>,
    pub mask: Option<Mask>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Keyframe {
    pub at_ms: u64,
    pub x: f32,
    pub y: f32,
    pub opacity: f32,
    /// Interpolation from this key toward the following key.
    #[serde(default)]
    pub ease: Ease,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ease {
    #[default]
    Linear,
    Smooth,
    Hold,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Mask {
    pub shape: MaskShape,
    /// Center as a fraction of overlay width/height.
    pub center_x: f32,
    pub center_y: f32,
    /// Full shape dimensions as fractions of overlay width/height.
    pub width: f32,
    pub height: f32,
    /// Fraction of each normalized half-extent fading inward from the edge.
    /// 0 is a hard edge; 1 fades all the way to the center.
    pub feather: f32,
    /// Complement the mask alpha (not the resulting source alpha).
    pub invert: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MaskShape {
    Rectangle,
    Ellipse,
}

impl Default for Mask {
    fn default() -> Self {
        Self {
            shape: MaskShape::Rectangle,
            center_x: 0.5,
            center_y: 0.5,
            width: 0.72,
            height: 0.72,
            feather: 0.1,
            invert: false,
        }
    }
}

impl Keyframe {
    fn values(&self) -> [f32; 3] {
        [self.x, self.y, self.opacity]
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.values().into_iter().all(unit),
            "Keyframe {} ms position and opacity must be finite values from 0 to 1",
            self.at_ms
        );
        Ok(())
    }
}

impl Mask {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            [self.center_x, self.center_y, self.feather]
                .into_iter()
                .all(unit),
            "Mask center and feather must be finite values from 0 to 1"
        );
        ensure!(
            [self.width, self.height]
                .into_iter()
                .all(|value| unit(value) && value > 0.0),
            "Mask width and height must be finite values greater than 0 and at most 1"
        );
        Ok(())
    }

    /// Mask coverage at a normalized pixel center, before multiplying source
    /// alpha or opacity. This also lets UI previews use the matching mask math.
    pub fn coverage(&self, x: f32, y: f32) -> f32 {
        if self.validate().is_err() || !x.is_finite() || !y.is_finite() {
            return 0.0;
        }
        let dx = (f64::from(x) - f64::from(self.center_x)) / (f64::from(self.width) / 2.0);
        let dy = (f64::from(y) - f64::from(self.center_y)) / (f64::from(self.height) / 2.0);
        let distance = match self.shape {
            MaskShape::Rectangle => dx.abs().max(dy.abs()),
            MaskShape::Ellipse => dx.hypot(dy),
        };
        let coverage = if self.feather == 0.0 {
            if distance <= 1.0 {
                1.0
            } else {
                0.0
            }
        } else {
            ((1.0 - distance) / f64::from(self.feather)).clamp(0.0, 1.0)
        };
        if self.invert {
            (1.0 - coverage) as f32
        } else {
            coverage as f32
        }
    }

    /// The existing continuous rectangle coverage M, on the fitted PiP
    /// alpha plane. The renderer multiplies its already quantized key
    /// and opacity by this value before one final alpha-byte rounding.
    /// No alternate geometry or change to legacy mask-only rendering.
    pub(crate) fn pip_chroma_rectangle_multiplier(&self) -> Result<String> {
        self.validate()?;
        ensure!(
            self.shape == MaskShape::Rectangle && !self.invert,
            "Цветовой ключ SDR можно сочетать только с прямоугольной маской без инверсии"
        );
        Ok(self.alpha_multiplier())
    }

    fn alpha_multiplier(&self) -> String {
        let minimum = f64::from(f32::from_bits(1));
        let w = decimal(f64::from(self.width).max(minimum) / 2.0);
        let h = decimal(f64::from(self.height).max(minimum) / 2.0);
        let cx = number(self.center_x);
        let cy = number(self.center_y);
        let dx = format!("(((X+0.5)/W-{cx})/{w})");
        let dy = format!("(((Y+0.5)/H-{cy})/{h})");
        let radius = match self.shape {
            MaskShape::Rectangle => format!("max(abs({dx}),abs({dy}))"),
            MaskShape::Ellipse => format!("sqrt(pow({dx},2)+pow({dy},2))"),
        };
        let inside = if self.feather > 0.0 && self.feather.is_finite() {
            format!("clip((1-{radius})/{},0,1)", number(self.feather))
        } else {
            format!("lte({radius},1)")
        };
        if self.invert {
            format!("(1-{inside})")
        } else {
            inside
        }
    }
}

impl VisualFx {
    pub fn validate(&self, duration_ms: u64) -> Result<()> {
        ensure!(
            self.keys.len() <= MAX_KEYFRAMES,
            "An overlay supports at most {MAX_KEYFRAMES} keyframes"
        );
        ensure!(
            self.keys
                .windows(2)
                .all(|pair| pair[0].at_ms < pair[1].at_ms),
            "Overlay keyframe times must be sorted and unique"
        );
        for key in &self.keys {
            ensure!(
                key.at_ms <= duration_ms,
                "Keyframe {} ms lies outside the overlay duration ({duration_ms} ms)",
                key.at_ms
            );
            key.validate()?;
        }
        if let Some(mask) = self.mask {
            mask.validate()?;
        }
        Ok(())
    }

    /// Repair ordering after timeline edits and prune keys after the new end.
    /// Equal-time edits keep the last inserted key. Values are not clamped:
    /// validation still detects malformed project data.
    pub fn normalize(&mut self, duration_ms: u64) {
        self.keys.retain(|key| key.at_ms <= duration_ms);
        self.keys.sort_by_key(|key| key.at_ms);
        self.keys.dedup_by(|later, earlier| {
            if later.at_ms == earlier.at_ms {
                *earlier = *later;
                true
            } else {
                false
            }
        });
    }

    pub fn set_key(&mut self, key: Keyframe) -> Result<()> {
        key.validate()?;
        ensure!(
            self.keys
                .windows(2)
                .all(|pair| pair[0].at_ms < pair[1].at_ms),
            "Overlay keyframe times must be sorted and unique"
        );
        match self
            .keys
            .binary_search_by_key(&key.at_ms, |existing| existing.at_ms)
        {
            Ok(index) => self.keys[index] = key,
            Err(index) => {
                ensure!(
                    self.keys.len() < MAX_KEYFRAMES,
                    "An overlay supports at most {MAX_KEYFRAMES} keyframes"
                );
                self.keys.insert(index, key);
            }
        }
        Ok(())
    }

    /// Sample absolute normalized x/y/opacity at a clip-local millisecond.
    /// No keys uses the caller's defaults; otherwise hold the outside endpoints.
    pub fn sample(&self, at_ms: u64, fallback: [f32; 3]) -> [f32; 3] {
        let split = self.keys.partition_point(|key| key.at_ms <= at_ms);
        match (split, self.keys.get(split)) {
            (0, first) => first.map_or(fallback, Keyframe::values),
            (split, None) => self.keys[split - 1].values(),
            (split, Some(right)) => {
                let left = self.keys[split - 1];
                let width = right.at_ms.saturating_sub(left.at_ms);
                if width == 0 {
                    return right.values();
                }
                let t = (at_ms.saturating_sub(left.at_ms) as f64 / width as f64).clamp(0.0, 1.0);
                let t = match left.ease {
                    Ease::Hold => 0.0,
                    Ease::Linear => t,
                    Ease::Smooth => t * t * (3.0 - 2.0 * t),
                };
                let begin = left.values();
                let end = right.values();
                std::array::from_fn(|axis| {
                    let a = f64::from(begin[axis]);
                    (a + (f64::from(end[axis]) - a) * t) as f32
                })
            }
        }
    }

    /// Generate one clip-local curve as a balanced FFmpeg expression. The
    /// caller provides a trusted internal seconds expression; never user text.
    /// Axis 0/1/2 is x/y/opacity. Public inputs are validated before rendering.
    pub(crate) fn component_expr(&self, axis: usize, time_expr: &str, fallback: f32) -> String {
        assert!(axis < 3, "animation axis must be x/y/opacity");
        let Some(first) = self.keys.first() else {
            return number(fallback);
        };
        if self
            .keys
            .iter()
            .all(|key| key.values()[axis] == first.values()[axis])
        {
            return number(first.values()[axis]);
        }
        let last = &self.keys[self.keys.len() - 1];
        // FFmpeg overlay time is a floating PTS. Keeping comparisons in
        // seconds, instead of multiplying the clock by 1000, avoids ambiguous
        // rounding at integral-key jumps (especially on 1001-derived PTS).
        let time = format!("({time_expr})");
        let tree = key_intervals(&self.keys, axis, &time);
        format!(
            "if(lt({time},{}),{},if(gte({time},{}),{},{tree}))",
            seconds(first.at_ms),
            number(first.values()[axis]),
            seconds(last.at_ms),
            number(last.values()[axis]),
        )
    }

    /// geq alpha in native alpha units. Apply before timeline PTS shifting;
    /// geq W/H are the scaled overlay's local dimensions and T is local time.
    pub(crate) fn alpha_expr(&self, fallback_opacity: f32) -> String {
        let opacity = self.component_expr(2, "T", fallback_opacity);
        match self.mask {
            Some(mask) => format!("alpha(X,Y)*({opacity})*({})", mask.alpha_multiplier()),
            None => format!("alpha(X,Y)*({opacity})"),
        }
    }
}

fn unit(value: f32) -> bool {
    (0.0..=1.0).contains(&value)
}

fn number(value: f32) -> String {
    if !value.is_finite() {
        return "0".into();
    }
    decimal(f64::from(value.clamp(0.0, 1.0)))
}

fn decimal(value: f64) -> String {
    if value == 0.0 {
        return "0".into();
    }
    // Trim display noise without rounding a positive, tiny valid width to 0.
    if value.abs() < 0.000_001 {
        return format!("{value:e}");
    }
    format!("{value:.10}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

fn seconds(ms: u64) -> String {
    format!("{}.{:03}", ms / 1_000, ms % 1_000)
}

fn key_intervals(keys: &[Keyframe], axis: usize, time: &str) -> String {
    if keys.len() == 2 {
        let first = keys[0];
        let last = keys[1];
        let from = first.values()[axis];
        let to = last.values()[axis];
        if first.ease == Ease::Hold || from == to {
            return number(from);
        }
        let elapsed = format!(
            "(({time}-{})/{})",
            seconds(first.at_ms),
            seconds(last.at_ms - first.at_ms)
        );
        let u = match first.ease {
            Ease::Linear => elapsed,
            Ease::Smooth => format!("({elapsed}*{elapsed}*(3-2*{elapsed}))"),
            Ease::Hold => unreachable!(),
        };
        // Negative deltas must not be clamped as position/opacity inputs are.
        let delta = decimal(f64::from(to) - f64::from(from));
        return format!("({}+({delta})*{u})", number(from));
    }
    let middle = keys.len() / 2;
    let left = key_intervals(&keys[..=middle], axis, time);
    let right = key_intervals(&keys[middle..], axis, time);
    format!(
        "if(lt({time},{}),{left},{right})",
        seconds(keys[middle].at_ms)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{command, MediaTools};

    fn rgba(fx: &VisualFx, frames: usize) -> Vec<u8> {
        let tools =
            MediaTools::discover().expect("FFmpeg/FFprobe are required for effect render tests");
        let graph = format!(
            "geq=lum='lum(X,Y)':cb='cb(X,Y)':cr='cr(X,Y)':a='{}'",
            fx.alpha_expr(0.9),
        );
        let output = command(tools.ffmpeg())
            .args([
                "-nostdin",
                "-hide_banner",
                "-v",
                "error",
                "-filter_threads",
                "1",
                "-f",
                "lavfi",
                "-i",
                "color=c=white@0.5:s=16x16:r=4:d=1.25,format=yuva444p",
                "-vf",
                &graph,
                "-frames:v",
                &frames.to_string(),
                "-c:v",
                "rawvideo",
                "-threads:v",
                "1",
                "-pix_fmt",
                "rgba",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()
            .expect("start FFmpeg");
        assert!(
            output.status.success(),
            "effect graph failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout.len(), frames * 16 * 16 * 4);
        output.stdout
    }

    fn alpha(bytes: &[u8], frame: usize, x: usize, y: usize) -> f32 {
        f32::from(bytes[((frame * 16 + y) * 16 + x) * 4 + 3])
    }

    #[test]
    fn ffmpeg_retains_input_alpha_and_applies_smooth_animation_and_feather() {
        let fx = VisualFx {
            keys: vec![
                Keyframe {
                    at_ms: 0,
                    x: 0.0,
                    y: 1.0,
                    opacity: 0.2,
                    ease: Ease::Smooth,
                },
                Keyframe {
                    at_ms: 1000,
                    x: 1.0,
                    y: 0.0,
                    opacity: 0.8,
                    ease: Ease::Hold,
                },
            ],
            mask: Some(Mask {
                width: 0.5,
                height: 0.5,
                feather: 0.5,
                ..Mask::default()
            }),
        };
        let bytes = rgba(&fx, 5);
        let mask = fx.mask.unwrap();
        for frame in 0..5 {
            let at = frame as u64 * 250;
            let opacity = fx.sample(at, [0.0, 0.0, 0.9])[2];
            for (x, y) in [(0, 0), (8, 8), (11, 8), (12, 8)] {
                let coverage = mask.coverage((x as f32 + 0.5) / 16.0, (y as f32 + 0.5) / 16.0);
                let expected = 127.0 * opacity * coverage;
                assert!(
                    (alpha(&bytes, frame, x, y) - expected).abs() <= 2.0,
                    "frame {frame}, pixel {x},{y}"
                );
            }
        }
    }

    #[test]
    fn ffmpeg_inverts_only_the_elliptical_mask() {
        let fx = VisualFx {
            keys: vec![],
            mask: Some(Mask {
                shape: MaskShape::Ellipse,
                width: 0.5,
                height: 0.5,
                feather: 0.5,
                invert: true,
                ..Mask::default()
            }),
        };
        let bytes = rgba(&fx, 1);
        assert!(alpha(&bytes, 0, 0, 0) > 105.0);
        assert!(alpha(&bytes, 0, 8, 8) < 1.0);
        let edge = alpha(&bytes, 0, 11, 7);
        assert!(edge > 70.0 && edge < 100.0, "edge alpha was {edge}");
    }

    #[test]
    fn ffmpeg_positions_layer_using_trimmed_local_time_not_timeline_time() {
        let fx = VisualFx {
            keys: vec![
                Keyframe {
                    at_ms: 0,
                    x: 0.0,
                    y: 0.0,
                    opacity: 1.0,
                    ease: Ease::Linear,
                },
                Keyframe {
                    at_ms: 1000,
                    x: 1.0,
                    y: 0.0,
                    opacity: 1.0,
                    ease: Ease::Linear,
                },
            ],
            mask: None,
        };
        let x = fx.component_expr(0, "(round(t*4)-2)/4", 0.75);
        let graph = format!(
            "[1:v]setpts=PTS+0.5/TB[fg];[0:v][fg]overlay=x='(W-w)*({x})':y=0:             eval=frame:format=yuv444:alpha=straight:eof_action=pass:repeatlast=0[out]"
        );
        let tools =
            MediaTools::discover().expect("FFmpeg/FFprobe are required for effect render tests");
        let output = command(tools.ffmpeg())
            .args([
                "-nostdin",
                "-hide_banner",
                "-v",
                "error",
                "-filter_complex_threads",
                "1",
                "-f",
                "lavfi",
                "-i",
                "color=black:s=16x16:r=4:d=1.75,format=yuv444p",
                "-f",
                "lavfi",
                "-i",
                "color=red:s=4x4:r=4:d=1.25,format=yuva444p",
                "-filter_complex",
                &graph,
                "-map",
                "[out]",
                "-c:v",
                "rawvideo",
                "-threads:v",
                "1",
                "-pix_fmt",
                "rgba",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()
            .expect("start FFmpeg");
        assert!(
            output.status.success(),
            "position graph failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout.len(), 7 * 16 * 16 * 4);
        for (frame, left_edge) in [(1, None), (2, Some(0)), (4, Some(6)), (6, Some(12))] {
            for x in [0, 6, 12] {
                let red = output.stdout[(frame * 16 * 16 + 16 + x) * 4];
                if Some(x) == left_edge {
                    assert!(red > 200, "frame {frame}: layer should be at x={x}");
                } else {
                    assert!(red < 20, "frame {frame}: unexpected layer at x={x}");
                }
            }
        }
    }

    #[test]
    fn full_curve_uses_balanced_ffmpeg_intervals() {
        let keys: Vec<_> = (0..MAX_KEYFRAMES)
            .map(|index| Keyframe {
                at_ms: index as u64 * 10,
                x: 0.0,
                y: 0.0,
                opacity: (index % 2) as f32,
                ease: Ease::Smooth,
            })
            .collect();
        let fx = VisualFx { keys, mask: None };
        fx.validate(1500).unwrap();
        let expr = fx.component_expr(2, "T", 0.2);
        let mut depth = 0;
        let mut max_depth = 0;
        for byte in expr.bytes() {
            if byte == b'(' {
                depth += 1;
                max_depth = max_depth.max(depth);
            } else if byte == b')' {
                depth -= 1;
            }
        }
        assert_eq!(depth, 0);
        assert!(max_depth <= 20, "balanced depth was {max_depth}");
        assert_eq!(rgba(&fx, 5).len(), 5 * 16 * 16 * 4);
    }
}
