//! Non-destructive SDR color adjustments shared by draft preview and export.

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

pub const BRIGHTNESS_MIN: f32 = -0.35;
pub const BRIGHTNESS_MAX: f32 = 0.35;
pub const CONTRAST_MIN: f32 = 0.5;
pub const CONTRAST_MAX: f32 = 1.5;
pub const SATURATION_MIN: f32 = 0.0;
pub const SATURATION_MAX: f32 = 2.0;
pub const GAMMA_MIN: f32 = 0.5;
pub const GAMMA_MAX: f32 = 2.0;

/// Static FFmpeg eq controls. Brightness offsets luma; contrast scales it
/// around mid-level; saturation moves chroma away from neutral (0 = gray);
/// gamma above 1 brightens midtones, below 1 darkens them. This is SDR grading,
/// not linear-light exposure or HDR color management; extreme settings can clip.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColorGrade {
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
    pub gamma: f32,
}

impl Default for ColorGrade {
    fn default() -> Self {
        Self {
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            gamma: 1.0,
        }
    }
}

impl ColorGrade {
    pub fn validate(&self) -> Result<()> {
        for (name, value, min, max) in [
            (
                "Brightness",
                self.brightness,
                BRIGHTNESS_MIN,
                BRIGHTNESS_MAX,
            ),
            ("Contrast", self.contrast, CONTRAST_MIN, CONTRAST_MAX),
            (
                "Saturation",
                self.saturation,
                SATURATION_MIN,
                SATURATION_MAX,
            ),
            ("Gamma", self.gamma, GAMMA_MIN, GAMMA_MAX),
        ] {
            ensure!(
                (min..=max).contains(&value),
                "{name} must be a finite value between {min} and {max}"
            );
        }
        Ok(())
    }

    pub fn is_identity(&self) -> bool {
        *self == Self::default()
    }

    /// The caller validates the project first; range clamping below is a last
    /// line of defense at the graph boundary, not a way to repair saved grades.
    /// No pixel format conversions are forced: when grading an alpha-bearing
    /// layer, the renderer holds it in yuva444p to preserve that alpha.
    pub(crate) fn filter(&self) -> Option<String> {
        if self.is_identity() {
            return None;
        }
        let brightness = bounded(self.brightness, BRIGHTNESS_MIN, BRIGHTNESS_MAX, 0.0);
        let contrast = bounded(self.contrast, CONTRAST_MIN, CONTRAST_MAX, 1.0);
        let saturation = bounded(self.saturation, SATURATION_MIN, SATURATION_MAX, 1.0);
        let gamma = bounded(self.gamma, GAMMA_MIN, GAMMA_MAX, 1.0);
        Some(format!(
            "eq=brightness={brightness}:contrast={contrast}:saturation={saturation}:gamma={gamma}"
        ))
    }
}

fn bounded(value: f32, min: f32, max: f32, default: f32) -> f32 {
    let clamped = if value.is_finite() {
        value.clamp(min, max)
    } else {
        default
    };
    if clamped == 0.0 {
        0.0
    } else {
        clamped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{command, MediaTools};

    fn rgba(tools: &MediaTools, source_color: &str, grade: ColorGrade) -> [u8; 4] {
        let source = format!("color=c={source_color}@0.4:s=16x16:r=1:d=1,format=rgba");
        let graph = grade.filter().map_or_else(
            || "format=yuva444p".to_owned(),
            |eq| format!("format=yuva444p,{eq},format=yuva444p"),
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
                &source,
                "-vf",
                &graph,
                "-frames:v",
                "1",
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
            "color grade failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout.len(), 16 * 16 * 4);
        let offset = (8 * 16 + 8) * 4;
        output.stdout[offset..offset + 4].try_into().unwrap()
    }

    #[test]
    fn filter_omits_identity_and_never_interpolates_nonfinite_numeric_text() {
        assert_eq!(ColorGrade::default().filter(), None);
        let grade = ColorGrade {
            brightness: 2.0,
            saturation: f32::NAN,
            ..ColorGrade::default()
        };
        assert!(grade.validate().is_err());
        assert_eq!(
            grade.filter().unwrap(),
            "eq=brightness=0.35:contrast=1:saturation=1:gamma=1"
        );
    }

    #[test]
    fn ffmpeg_changes_brightness_contrast_and_gamma_in_expected_directions() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for grading tests");
        let base = ColorGrade::default();
        let gray = "0x505050";
        let a = rgba(&tools, gray, base);
        let b = rgba(
            &tools,
            gray,
            ColorGrade {
                brightness: 0.15,
                ..base
            },
        );
        let c = rgba(
            &tools,
            gray,
            ColorGrade {
                brightness: -0.15,
                ..base
            },
        );
        let d = rgba(
            &tools,
            gray,
            ColorGrade {
                contrast: 1.4,
                ..base
            },
        );
        let e = rgba(
            &tools,
            gray,
            ColorGrade {
                contrast: 0.65,
                ..base
            },
        );
        let f = rgba(
            &tools,
            gray,
            ColorGrade {
                gamma: 1.55,
                ..base
            },
        );
        let g = rgba(
            &tools,
            gray,
            ColorGrade {
                gamma: 0.65,
                ..base
            },
        );
        assert!(
            b[0] > a[0] + 25 && c[0] + 25 < a[0],
            "brightness: {a:?} {b:?} {c:?}"
        );
        assert!(
            d[0] + 7 < a[0] && e[0] > a[0] + 7,
            "contrast: {a:?} {d:?} {e:?}"
        );
        assert!(
            f[0] > a[0] + 15 && g[0] + 15 < a[0],
            "gamma: {a:?} {f:?} {g:?}"
        );
        assert!([a, b, c, d, e, f, g]
            .iter()
            .all(|pixel| pixel[3] == a[3] && (a[3] as i16 - 102).abs() <= 1));
    }

    #[test]
    fn ffmpeg_zero_saturation_removes_chroma_not_existing_alpha() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for grading tests");
        let base = ColorGrade::default();
        let red = rgba(&tools, "red", base);
        let gray = rgba(
            &tools,
            "red",
            ColorGrade {
                saturation: 0.0,
                ..base
            },
        );
        assert!(red[0] > 230 && red[1] < 20 && red[2] < 20, "{red:?}");
        assert!(
            gray[..3]
                .iter()
                .all(|channel| channel.abs_diff(gray[0]) <= 4),
            "{gray:?}"
        );
        // Some YUV builds quantize neutral U/V one integer below center.
        assert!((50..=100).contains(&gray[0]));
        assert!((101..=103).contains(&red[3]));
        assert_eq!(gray[3], red[3]);
    }
}
