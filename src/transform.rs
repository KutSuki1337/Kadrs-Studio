//! Clip-local overlay scale, rotation, and non-resizing source inset crops.

use crate::effects::{Ease, Keyframe, VisualFx, MAX_KEYFRAMES};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

pub const MIN_SCALE: f32 = 0.1;
pub const MAX_SCALE: f32 = 2.0;
pub const MAX_ROTATION_DEG: f32 = 180.0;
pub const MAX_TRANSFORM_KEYS: usize = MAX_KEYFRAMES;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TransformFx {
    pub keys: Vec<TransformKey>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TransformKey {
    pub at_ms: u64,
    pub scale: f32,
    /// Degrees; interpolate the numeric angle directly, not the shortest arc.
    pub rotation_deg: f32,
    #[serde(default)]
    pub crop: Crop,
    /// Interpolation from this key toward the following key.
    #[serde(default)]
    pub ease: Ease,
}

/// Insets measured as fractions of the original overlay dimensions. Cropping
/// makes excluded pixels transparent without zooming or moving retained pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Crop {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Crop {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            [self.left, self.top, self.right, self.bottom]
                .into_iter()
                .all(|value| (0.0..=1.0).contains(&value)),
            "Crop insets must be finite values from 0 to 1"
        );
        ensure!(
            self.left + self.right < 1.0 && self.top + self.bottom < 1.0,
            "Crop must leave a positive area: left + right and top + bottom must each be below 1"
        );
        Ok(())
    }

    pub fn is_identity(&self) -> bool {
        *self == Self::default()
    }
}

impl Default for TransformKey {
    fn default() -> Self {
        Self {
            at_ms: 0,
            scale: 1.0,
            rotation_deg: 0.0,
            crop: Crop::default(),
            ease: Ease::Linear,
        }
    }
}

impl TransformKey {
    fn values(&self) -> [f32; 6] {
        [
            self.scale,
            self.rotation_deg,
            self.crop.left,
            self.crop.top,
            self.crop.right,
            self.crop.bottom,
        ]
    }

    fn from_values(
        at_ms: u64,
        [scale, rotation_deg, left, top, right, bottom]: [f32; 6],
        ease: Ease,
    ) -> Self {
        Self {
            at_ms,
            scale,
            rotation_deg,
            crop: Crop {
                left,
                top,
                right,
                bottom,
            },
            ease,
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            (MIN_SCALE..=MAX_SCALE).contains(&self.scale),
            "Transform key {} ms scale must be finite and between {MIN_SCALE} and {MAX_SCALE}",
            self.at_ms
        );
        ensure!(
            (-MAX_ROTATION_DEG..=MAX_ROTATION_DEG).contains(&self.rotation_deg),
            "Transform key {} ms rotation must be finite and between -{MAX_ROTATION_DEG} and {MAX_ROTATION_DEG} degrees",
            self.at_ms
        );
        self.crop.validate()
    }
}

impl TransformFx {
    pub fn validate(&self, duration_ms: u64) -> Result<()> {
        ensure!(
            self.keys.len() <= MAX_TRANSFORM_KEYS,
            "An overlay supports at most {MAX_TRANSFORM_KEYS} transform keys"
        );
        ensure!(
            self.keys
                .windows(2)
                .all(|pair| pair[0].at_ms < pair[1].at_ms),
            "Transform keyframe times must be sorted and unique"
        );
        for key in &self.keys {
            ensure!(
                key.at_ms <= duration_ms,
                "Transform keyframe {} ms lies outside the overlay duration ({duration_ms} ms)",
                key.at_ms
            );
            key.validate()?;
        }
        Ok(())
    }

    /// Retain the in-range keys after timeline edits, ordered by time. On
    /// duplicate timestamps keep the last inserted key; don't clamp values.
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

    pub fn set_key(&mut self, key: TransformKey) -> Result<()> {
        key.validate()?;
        ensure!(
            self.keys
                .windows(2)
                .all(|pair| pair[0].at_ms < pair[1].at_ms),
            "Transform keyframe times must be sorted and unique"
        );
        match self
            .keys
            .binary_search_by_key(&key.at_ms, |entry| entry.at_ms)
        {
            Ok(index) => self.keys[index] = key,
            Err(index) => {
                ensure!(
                    self.keys.len() < MAX_TRANSFORM_KEYS,
                    "An overlay supports at most {MAX_TRANSFORM_KEYS} transform keys"
                );
                self.keys.insert(index, key);
            }
        }
        Ok(())
    }

    /// The sampled transform carries the requested time and the active
    /// segment's outgoing easing. Out-of-range positions hold nearest key.
    pub fn sample(&self, at_ms: u64) -> TransformKey {
        let split = self.keys.partition_point(|key| key.at_ms <= at_ms);
        match (split, self.keys.get(split)) {
            (0, first) => TransformKey {
                at_ms,
                ..first.copied().unwrap_or_default()
            },
            (split, None) => TransformKey {
                at_ms,
                ..self.keys[split - 1]
            },
            (split, Some(right)) => {
                let left = self.keys[split - 1];
                let width = right.at_ms.saturating_sub(left.at_ms);
                if width == 0 {
                    return TransformKey { at_ms, ..*right };
                }
                let t = (at_ms.saturating_sub(left.at_ms) as f64 / width as f64).clamp(0.0, 1.0);
                let u = match left.ease {
                    Ease::Hold => 0.0,
                    Ease::Linear => t,
                    Ease::Smooth => t * t * (3.0 - 2.0 * t),
                };
                let begin = left.values();
                let end = right.values();
                let values = std::array::from_fn(|axis| {
                    let a = f64::from(begin[axis]);
                    (a + (f64::from(end[axis]) - a) * u) as f32
                });
                TransformKey::from_values(at_ms, values, left.ease)
            }
        }
    }

    pub fn has_crop(&self) -> bool {
        self.keys.iter().any(|key| !key.crop.is_identity())
    }

    /// Render a curve in clip-local seconds using effects' balanced FFmpeg
    /// expression generator, including the same inclusive hold-key transitions.
    /// Axis 0/1/2/3/4/5 is scale/degrees/left/top/right/bottom respectively.
    /// Only callers in this crate provide the trusted seconds expression.
    pub(crate) fn component_expr(&self, axis: usize, time_expr: &str) -> String {
        assert!(
            axis < 6,
            "transform axis must be scale/degrees/left/top/right/bottom"
        );
        let value = self.keys.first().copied().unwrap_or_default().values()[axis];
        if self.keys.iter().all(|key| key.values()[axis] == value) {
            return value.to_string();
        }
        let (min, span) = match axis {
            0 => (
                f64::from(MIN_SCALE),
                f64::from(MAX_SCALE) - f64::from(MIN_SCALE),
            ),
            1 => (
                -f64::from(MAX_ROTATION_DEG),
                2.0 * f64::from(MAX_ROTATION_DEG),
            ),
            _ => (0.0, 1.0),
        };
        // Ease curves and interpolation are affine, so normalize these two
        // scalar ranges before reusing the existing generator and unmap once.
        let keys = self
            .keys
            .iter()
            .map(|key| Keyframe {
                at_ms: key.at_ms,
                x: ((f64::from(key.values()[axis]) - min) / span) as f32,
                y: 0.0,
                opacity: 1.0,
                ease: key.ease,
            })
            .collect();
        let normalized = VisualFx { keys, mask: None }.component_expr(0, time_expr, 0.0);
        if axis >= 2 {
            normalized
        } else {
            format!("({min}+{span}*({normalized}))")
        }
    }

    /// Hard crop coverage for FFmpeg geq with original-sized input, local
    /// seconds T and pixel centers (X+0.5)/W, (Y+0.5)/H. Inclusive left/top,
    /// exclusive right/bottom. Multiply with source alpha prior to geometric
    /// scale/rotation; do not resize the post-crop visible part on its own.
    pub(crate) fn crop_alpha_multiplier(&self) -> String {
        if !self.has_crop() {
            return "1".into();
        }
        let left = self.component_expr(2, "T");
        let top = self.component_expr(3, "T");
        let right = self.component_expr(4, "T");
        let bottom = self.component_expr(5, "T");
        format!(
            "gte((X+0.5)/W,({left}))*gte((Y+0.5)/H,({top}))*\
             lt((X+0.5)/W,1-({right}))*lt((Y+0.5)/H,1-({bottom}))"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{command, MediaTools};

    fn rgba(alpha: &str, frames: usize) -> Vec<u8> {
        let tools =
            MediaTools::discover().expect("FFmpeg/FFprobe are required for transform render tests");
        let graph = format!("geq=lum='lum(X,Y)':cb='cb(X,Y)':cr='cr(X,Y)':a='{alpha}'");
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
            "transform graph failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout.len(), frames * 16 * 16 * 4);
        output.stdout
    }

    fn alpha(bytes: &[u8], frame: usize, x: usize, y: usize) -> u8 {
        bytes[((frame * 16 + y) * 16 + x) * 4 + 3]
    }

    #[test]
    fn ffmpeg_crop_preserves_canvas_source_alpha_and_distinct_animating_insets() {
        let fx = TransformFx {
            keys: vec![
                TransformKey {
                    crop: Crop {
                        top: 0.25,
                        right: 0.25,
                        ..Crop::default()
                    },
                    ..TransformKey::default()
                },
                TransformKey {
                    at_ms: 1000,
                    crop: Crop {
                        left: 0.5,
                        bottom: 0.5,
                        ..Crop::default()
                    },
                    ..TransformKey::default()
                },
            ],
        };
        let multiplier = fx.crop_alpha_multiplier();
        let bytes = rgba(&format!("alpha(X,Y)*({multiplier})"), 5);
        for frame in 0..5 {
            let crop = fx.sample(frame as u64 * 250).crop;
            for x in 0..16 {
                for y in 0..16 {
                    let cx = (x as f32 + 0.5) / 16.0;
                    let cy = (y as f32 + 0.5) / 16.0;
                    let visible = cx >= crop.left
                        && cx < 1.0 - crop.right
                        && cy >= crop.top
                        && cy < 1.0 - crop.bottom;
                    let actual = alpha(&bytes, frame, x, y);
                    assert_eq!(
                        actual,
                        if visible { 127 } else { 0 },
                        "frame {frame}, pixel {x},{y}"
                    );
                }
            }
        }
    }

    #[test]
    fn ffmpeg_scale_and_signed_rotation_follow_local_clock_and_easing() {
        let fx = TransformFx {
            keys: vec![
                TransformKey {
                    scale: 0.25,
                    rotation_deg: 160.0,
                    ease: Ease::Smooth,
                    ..TransformKey::default()
                },
                TransformKey {
                    at_ms: 1000,
                    scale: 1.75,
                    rotation_deg: -160.0,
                    ..TransformKey::default()
                },
            ],
        };
        let scale = fx.component_expr(0, "T");
        let degrees = fx.component_expr(1, "T");
        let expression = format!("if(eq(X,0),({scale})*100,({degrees})/2+128)");
        let bytes = rgba(&expression, 5);
        for frame in 0..5 {
            let key = fx.sample(frame as u64 * 250);
            let scale = f32::from(alpha(&bytes, frame, 0, 8));
            let angle = f32::from(alpha(&bytes, frame, 2, 8));
            assert!((scale - key.scale * 100.0).abs() <= 2.0);
            assert!((angle - (key.rotation_deg / 2.0 + 128.0)).abs() <= 2.0);
        }
    }
}
