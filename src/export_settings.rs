//! Render-only settings for Kadrs' SDR H.264/AAC MP4 export.
//! These values never change the editable timeline.

use crate::timeline::Timeline;
use anyhow::{bail, ensure, Result};

const MAX_EXPORT_DIMENSION: u32 = 8192;
const MAX_EXPORT_FPS: u32 = 240;
pub const MAX_EXPORT_CRF: u8 = 51;
pub const MIN_TARGET_VIDEO_KBPS: u32 = 500;
pub const MAX_TARGET_VIDEO_KBPS: u32 = 200_000;
pub const MIN_AUDIO_KBPS: u32 = 64;
pub const MAX_AUDIO_KBPS: u32 = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoRate {
    /// x264 quality parameter: smaller values retain more detail.
    Crf(u8),
    /// Decimal kbit/s target with a short x264 VBV window to control bursts.
    /// This is constrained VBR, not CBR or a strict file size/bitrate promise.
    TargetKbps(u32),
}

impl VideoRate {
    pub(crate) fn ffmpeg_argument(self) -> (&'static str, String) {
        match self {
            Self::Crf(crf) => ("-crf", crf.to_string()),
            Self::TargetKbps(kbps) => ("-b:v", format!("{kbps}k")),
        }
    }
    /// Numeric settings only. A 250 ms VBV reservoir and low initial
    /// fullness prevent the usual unconstrained ABR startup overshoot on
    /// very short clips. No minrate, filler, or strict CBR is forced.
    pub(crate) fn apply(self, command: &mut std::process::Command) {
        let (option, value) = self.ffmpeg_argument();
        command.arg(option).arg(&value);
        if let Self::TargetKbps(kbps) = self {
            command.args([
                "-maxrate",
                &value,
                "-bufsize",
                &format!("{}k", kbps.div_ceil(4)),
                "-x264-params",
                "vbv-init=0.25",
            ]);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportSettings {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_rate: VideoRate,
    pub audio_kbps: u32,
}

impl ExportSettings {
    /// The project clock/geometry with the preexisting export codec defaults.
    pub fn from_timeline(timeline: &Timeline) -> Self {
        Self {
            width: timeline.base.width,
            height: timeline.base.height,
            fps: timeline.base.fps,
            video_rate: VideoRate::Crf(17),
            audio_kbps: 192,
        }
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            (2..=MAX_EXPORT_DIMENSION).contains(&self.width) && self.width % 2 == 0,
            "Export width must be even and between 2 and {MAX_EXPORT_DIMENSION} pixels"
        );
        ensure!(
            (2..=MAX_EXPORT_DIMENSION).contains(&self.height) && self.height % 2 == 0,
            "Export height must be even and between 2 and {MAX_EXPORT_DIMENSION} pixels"
        );
        ensure!(
            (1..=MAX_EXPORT_FPS).contains(&self.fps),
            "Export FPS must be between 1 and {MAX_EXPORT_FPS}"
        );
        match self.video_rate {
            VideoRate::Crf(crf) => ensure!(
                crf <= MAX_EXPORT_CRF,
                "H.264 CRF must be from 0 to {MAX_EXPORT_CRF}"
            ),
            VideoRate::TargetKbps(rate) => ensure!(
                (MIN_TARGET_VIDEO_KBPS..=MAX_TARGET_VIDEO_KBPS).contains(&rate),
                "H.264 target bitrate must be {MIN_TARGET_VIDEO_KBPS}–{MAX_TARGET_VIDEO_KBPS} kbit/s"
            ),
        }
        ensure!(
            (MIN_AUDIO_KBPS..=MAX_AUDIO_KBPS).contains(&self.audio_kbps),
            "AAC bitrate must be {MIN_AUDIO_KBPS}–{MAX_AUDIO_KBPS} kbit/s"
        );
        Ok(())
    }

    /// High-quality local viewing/archive preset (not lossless). Keeps the
    /// selected resolution/FPS and uses H.264 CRF 12 with stereo AAC 320k.
    pub fn local_master(self) -> Self {
        Self {
            video_rate: VideoRate::Crf(12),
            audio_kbps: 320,
            ..self
        }
    }

    /// Bitrate preset based on the official YouTube SDR upload table:
    /// https://support.google.com/youtube/answer/1722171
    ///
    /// Supports the listed horizontal frame sizes and integer frame rates;
    /// does not resize, convert FPS, certify HDR, tag, or convert to BT.709.
    /// Use Custom for other sizes/FPS, including 120.
    pub fn youtube_sdr(self) -> Result<Self> {
        let high_fps = match self.fps {
            24 | 25 | 30 => false,
            48 | 50 | 60 => true,
            _ => bail!(
                "The YouTube SDR bitrate preset covers 24/25/30 and 48/50/60 FPS. Use Custom for {} FPS.",
                self.fps
            ),
        };
        let rates = match (self.width, self.height) {
            (640, 360) => (1_000, 1_500),
            (854, 480) => (2_500, 4_000),
            (1280, 720) => (5_000, 7_500),
            (1920, 1080) => (8_000, 12_000),
            (2560, 1440) => (16_000, 24_000),
            (3840, 2160) => (40_000, 60_000),
            _ => bail!(
                "The YouTube SDR bitrate preset does not map {}×{}. Use a listed horizontal resolution or Custom.",
                self.width, self.height
            ),
        };
        let settings = Self {
            video_rate: VideoRate::TargetKbps(if high_fps { rates.1 } else { rates.0 }),
            audio_kbps: 384,
            ..self
        };
        settings.validate()?;
        Ok(settings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_defaults_and_local_master_do_not_change_geometry() {
        let mut timeline = Timeline::default();
        timeline.base.width = 2560;
        timeline.base.height = 1440;
        timeline.base.fps = 120;
        let defaults = ExportSettings::from_timeline(&timeline);
        assert_eq!(
            defaults,
            ExportSettings {
                width: 2560,
                height: 1440,
                fps: 120,
                video_rate: VideoRate::Crf(17),
                audio_kbps: 192,
            }
        );
        assert_eq!(
            defaults.local_master(),
            ExportSettings {
                video_rate: VideoRate::Crf(12),
                audio_kbps: 320,
                ..defaults
            }
        );
        assert_eq!(
            defaults.video_rate.ffmpeg_argument(),
            ("-crf", "17".to_owned())
        );
        assert!(defaults.validate().is_ok());
    }

    #[test]
    fn youtube_1440p_exact_rates_preserve_fps_and_reject_unlisted_modes() {
        let defaults = ExportSettings {
            width: 2560,
            height: 1440,
            fps: 30,
            video_rate: VideoRate::Crf(17),
            audio_kbps: 192,
        };
        for fps in [24, 25, 30, 48, 50, 60] {
            let settings = ExportSettings { fps, ..defaults }.youtube_sdr().unwrap();
            let rate = if fps >= 48 { 24_000 } else { 16_000 };
            assert_eq!(settings.fps, fps);
            assert_eq!(settings.video_rate, VideoRate::TargetKbps(rate));
            assert_eq!(
                settings.video_rate.ffmpeg_argument(),
                ("-b:v", format!("{rate}k"))
            );
            assert_eq!(settings.audio_kbps, 384);
        }
        for fps in [29, 90, 120, 144] {
            let error = ExportSettings { fps, ..defaults }
                .youtube_sdr()
                .unwrap_err();
            assert!(error.to_string().contains("Use Custom"));
        }
        assert!(ExportSettings {
            width: 1440,
            height: 2560,
            ..defaults
        }
        .youtube_sdr()
        .is_err());
    }

    #[test]
    fn vbv_limits_target_only_and_keeps_crf_argv_unchanged() {
        let arguments = |rate: VideoRate| {
            let mut command = std::process::Command::new("ffmpeg");
            rate.apply(&mut command);
            command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(arguments(VideoRate::Crf(17)), ["-crf", "17"]);
        assert_eq!(
            arguments(VideoRate::TargetKbps(12_001)),
            [
                "-b:v",
                "12001k",
                "-maxrate",
                "12001k",
                "-bufsize",
                "3001k",
                "-x264-params",
                "vbv-init=0.25",
            ]
        );
    }

    #[test]
    fn custom_bounds_are_typed_and_reject_invalid_settings() {
        let defaults = ExportSettings::from_timeline(&Timeline::default());
        for settings in [
            ExportSettings {
                width: 3,
                ..defaults
            },
            ExportSettings {
                height: 0,
                ..defaults
            },
            ExportSettings {
                height: 8194,
                ..defaults
            },
            ExportSettings {
                fps: 241,
                ..defaults
            },
            ExportSettings {
                video_rate: VideoRate::Crf(52),
                ..defaults
            },
            ExportSettings {
                video_rate: VideoRate::TargetKbps(499),
                ..defaults
            },
            ExportSettings {
                video_rate: VideoRate::TargetKbps(200_001),
                ..defaults
            },
            ExportSettings {
                audio_kbps: 63,
                ..defaults
            },
            ExportSettings {
                audio_kbps: 513,
                ..defaults
            },
        ] {
            assert!(settings.validate().is_err(), "{settings:?}");
        }
        for settings in [
            ExportSettings {
                video_rate: VideoRate::Crf(0),
                audio_kbps: 64,
                ..defaults
            },
            ExportSettings {
                video_rate: VideoRate::Crf(51),
                audio_kbps: 512,
                ..defaults
            },
            ExportSettings {
                video_rate: VideoRate::TargetKbps(500),
                ..defaults
            },
            ExportSettings {
                video_rate: VideoRate::TargetKbps(200_000),
                ..defaults
            },
        ] {
            settings.validate().unwrap();
        }
    }
}
