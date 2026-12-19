//! Strictly qualified physical-ordinal input for ordinary 1× Reverse.
//! The existing renderer owns all audio, scaling and out-of-scope fallback.

use super::{check_cancel, MAX_REVERSE_MS, SOURCE_PREROLL_MS};
use crate::{
    foundation::clock::FrameRate,
    media::MediaTools,
    model::Clip,
    precision_probe::{authenticate_sdr_lut, VerifiedCfrSource},
    retime::Retime,
    timeline::Timeline,
};
use anyhow::{Context, Result};
use std::sync::atomic::AtomicBool;

const FPS: u32 = 24;

#[derive(Clone, Copy, Debug)]
pub(super) struct Request {
    pub authored_fps: u32,
    pub program_start: u64,
    pub picture_frames: u64,
    pub total_frames: u64,
    pub original_seek_ms: u64,
    pub original_streams: (u32, Option<u32>),
    pub proxy_selected: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FrameWindow {
    source_in: u64,
    source_out: u64,
}

impl FrameWindow {
    fn filter(self, video: u32, canvas: &str) -> String {
        format!(
            "[0:{video}]trim=start_frame={}:end_frame={},{canvas},reverse,settb=expr=1/24,setpts=N",
            self.source_in, self.source_out,
        )
    }

    fn fits_decoded(
        self,
        count: u64,
        raster: (u32, u32),
        streams: (u32, Option<u32>),
        original_streams: (u32, Option<u32>),
    ) -> bool {
        self.source_out <= count
            && (1..=1920).contains(&raster.0)
            && (1..=1080).contains(&raster.1)
            && streams == original_streams
    }
}

pub(super) struct ExactReverse24 {
    source: VerifiedCfrSource,
    window: FrameWindow,
}

impl ExactReverse24 {
    pub(super) fn video_filter(&self, canvas: &str) -> String {
        self.window.filter(self.source.streams().0, canvas)
    }

    pub(super) fn revalidate(&self) -> Result<()> {
        self.source
            .revalidate()
            .context("Reverse 24 fps original changed after qualification")
    }
}

pub(super) fn certify(
    tools: &MediaTools,
    timeline: &Timeline,
    clip: &Clip,
    request: Request,
    cancel: &AtomicBool,
) -> Result<Option<ExactReverse24>> {
    check_cancel(cancel)?;
    let Some(window) = eligible_window(timeline, clip, request) else {
        return Ok(None);
    };
    // This existing positive cache certifies the complete selected stream,
    // including effective signal and geometry on every actual decoded frame.
    // Failed admission only preserves legacy; cancellation is not a fallback.
    let inspected = authenticate_sdr_lut(tools, &clip.media, FrameRate::new(FPS, 1)?, cancel);
    check_cancel(cancel)?;
    let Ok(source) = inspected else {
        return Ok(None);
    };
    let (Some((frames, _, _)), Some(raster)) = (source.decoded_timing(), source.decoded_raster())
    else {
        return Ok(None);
    };
    if !window.fits_decoded(frames, raster, source.streams(), request.original_streams) {
        return Ok(None);
    }
    source
        .revalidate_media(&clip.media)
        .context("Reverse 24 fps original changed after qualification")?;
    check_cancel(cancel)?;
    Ok(Some(ExactReverse24 { source, window }))
}

fn eligible_window(timeline: &Timeline, clip: &Clip, request: Request) -> Option<FrameWindow> {
    let [only] = timeline.base.clips.as_slice() else {
        return None;
    };
    if request.authored_fps != FPS
        || timeline.base.fps != FPS
        || request.program_start != 0
        || request.original_seek_ms != 0
        || request.proxy_selected
        || only != clip
        || only.media.path.as_os_str() != clip.media.path.as_os_str()
        || !clip.media.path.is_absolute()
        || clip.media.has_audio != request.original_streams.1.is_some()
        || request.original_streams.1 == Some(request.original_streams.0)
        || clip.in_ms > SOURCE_PREROLL_MS
        || clip.out_ms > clip.media.duration_ms
        || clip.out_ms.checked_sub(clip.in_ms)? > MAX_REVERSE_MS
        || timeline.gap_before(clip.id) != 0
        || !matches!(timeline.primary_retime(clip.id), Retime::Reverse { speed } if speed == 1.0)
        || timeline.native_v1.is_some()
        || clip.blur_frames >= 2
        || !timeline.speed_curves.is_empty()
        || !timeline.transitions.is_empty()
        || !timeline.transition_projections.is_empty()
        || !timeline.transition_graphs.is_empty()
        || !timeline.motion_transitions.is_empty()
        || !timeline.color_grades.is_empty()
        || !timeline.motion_blurs.is_empty()
        || !timeline.transform_fx.is_empty()
        || !timeline.visual_fx.is_empty()
        || !timeline.motion_bindings.is_empty()
        || !timeline.impact_pulses.is_empty()
        || !timeline.impact_chroma.is_empty()
        || !timeline.impact_duck_offsets.is_empty()
        || !timeline.impact_flash_offsets.is_empty()
        || !timeline.temporal_strokes.is_empty()
        || !timeline.temporal_follows.is_empty()
        || !timeline.temporal_impacts.is_empty()
        || timeline.v1_sdr_lut.is_some()
        || !timeline.overlays.is_empty()
        || !timeline.scenes3d.is_empty()
        || !timeline.scene_clips.is_empty()
        || !timeline.titles.is_empty()
        || !timeline.captions.is_empty()
        || timeline.track_matte.is_some()
        || timeline.pip_chroma.is_some()
        || !timeline.detached_audio.is_empty()
        || timeline.hfr_pitch_audio.is_some()
        || timeline.source_relink_pin.is_some()
        || timeline.source_relink_group_pin.is_some()
        || timeline.a1_gain_envelope.is_some()
        || timeline.a1_bell_eq.is_some()
        || timeline.a1_compressor.is_some()
    {
        return None;
    }

    let ordinal = |ms: u64| {
        let ticks = ms.checked_mul(u64::from(FPS))?;
        (ticks % 1_000 == 0).then_some(ticks / 1_000)
    };
    let source_in = ordinal(clip.in_ms)?;
    let source_out = ordinal(clip.out_ms)?;
    let length = source_out.checked_sub(source_in)?;
    (length >= 2 && length == request.picture_frames && length == request.total_frames).then_some(
        FrameWindow {
            source_in,
            source_out,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        a1_bell_eq::A1BellEq,
        grade::ColorGrade,
        linked_audio::DetachedAudioLink,
        media_relink_identity::{RelinkFingerprint, RelinkPin},
        model::Media,
        rhythm::BeatMarker,
        speed_curve::SpeedCurve,
        timeline::{AudioClip, Overlay, Transition, TransitionKind},
    };

    const REQUEST: Request = Request {
        authored_fps: 24,
        program_start: 0,
        picture_frames: 24,
        total_frames: 24,
        original_seek_ms: 0,
        original_streams: (0, Some(1)),
        proxy_selected: false,
    };
    const WINDOW: FrameWindow = FrameWindow {
        source_in: 6,
        source_out: 30,
    };

    fn example() -> Timeline {
        let mut cut = Timeline::default();
        cut.base.width = 320;
        cut.base.height = 180;
        cut.base.fps = 24;
        let id = cut
            .append_video(Media {
                path: std::env::temp_dir().join("reverse24-model-only.mov"),
                duration_ms: 2_000,
                has_audio: true,
            })
            .unwrap();
        cut.base.trim(0, 250, 1_250).unwrap();
        cut.set_primary_retime(id, Retime::Reverse { speed: 1.0 })
            .unwrap();
        cut
    }

    fn eligible(cut: &Timeline, request: Request) -> Option<FrameWindow> {
        eligible_window(cut, &cut.base.clips[0], request)
    }

    #[test]
    fn exact_half_open_window_and_no_output_raster_gate() {
        let mut cut = example();
        assert_eq!(eligible(&cut, REQUEST), Some(WINDOW));
        for (width, height) in [(640, 360), (512, 288), (2560, 1440)] {
            cut.base.width = width;
            cut.base.height = height;
            assert_eq!(eligible(&cut, REQUEST), Some(WINDOW));
        }
        let audio_id = cut.fresh_id().unwrap();
        cut.audio.push(AudioClip {
            id: audio_id,
            path: std::env::temp_dir().join("reverse24-model-only.wav"),
            source_duration_ms: 1_000,
            in_ms: 100,
            out_ms: 600,
            start_ms: 150,
            gain: 0.75,
            track: 0,
        });
        let beat_id = cut.fresh_id().unwrap();
        cut.beat_markers.push(BeatMarker {
            id: beat_id,
            sample: 8_000,
        });
        cut.validate().unwrap();
        assert_eq!(eligible(&cut, REQUEST), Some(WINDOW));
        cut.base.clips[0].volume = 0.0;
        assert_eq!(eligible(&cut, REQUEST), Some(WINDOW));
        cut.base.clips[0].media.has_audio = false;
        assert_eq!(
            eligible(
                &cut,
                Request {
                    original_streams: (0, None),
                    ..REQUEST
                }
            ),
            Some(WINDOW)
        );

        // Finite video trim only, at the exact same canvas and native cadence.
        assert_eq!(
            WINDOW.filter(4, "stock_canvas"),
            "[0:4]trim=start_frame=6:end_frame=30,stock_canvas,reverse,settb=expr=1/24,setpts=N"
        );
    }

    #[test]
    fn exact_clock_program_origin_and_original_input_are_independent_gates() {
        let cut = example();
        for request in [
            Request {
                authored_fps: 60,
                ..REQUEST
            },
            Request {
                program_start: 1,
                ..REQUEST
            },
            Request {
                picture_frames: 23,
                ..REQUEST
            },
            Request {
                total_frames: 25,
                ..REQUEST
            },
            Request {
                original_seek_ms: 1,
                ..REQUEST
            },
            Request {
                proxy_selected: true,
                ..REQUEST
            },
            Request {
                original_streams: (0, None),
                ..REQUEST
            },
            Request {
                original_streams: (1, Some(1)),
                ..REQUEST
            },
        ] {
            assert_eq!(eligible(&cut, request), None, "{request:?}");
        }
        for fps in [0, 23, 30, 60, 120] {
            let mut other = cut.clone();
            other.base.fps = fps;
            assert_eq!(eligible(&other, REQUEST), None, "effective {fps}");
        }
        let mut other_clip = cut.base.clips[0].clone();
        other_clip.media.path = std::env::temp_dir().join("different-original.mov");
        assert_eq!(eligible_window(&cut, &other_clip, REQUEST), None);
        let mut other = cut.clone();
        other.base.clips.push(other_clip);
        assert_eq!(eligible(&other, REQUEST), None);
    }

    #[test]
    fn subframe_trim_late_in_and_impossible_duration_do_not_qualify() {
        let mut cut = example();
        cut.base.clips[0].media.duration_ms = u64::MAX;
        for (start, end) in [
            (251, 1_251),
            (250, 1_249),
            (251, 1_250),
            (2_125, 3_125),
            (250, 250),
            (250, 125),
            (250, u64::MAX),
        ] {
            cut.base.clips[0].in_ms = start;
            cut.base.clips[0].out_ms = end;
            assert_eq!(eligible(&cut, REQUEST), None, "{start}..{end}");
        }
        cut.base.clips[0].in_ms = 2_000;
        cut.base.clips[0].out_ms = 3_000;
        cut.base.clips[0].media.duration_ms = 3_000;
        assert_eq!(
            eligible(&cut, REQUEST),
            Some(FrameWindow {
                source_in: 48,
                source_out: 72
            })
        );
        cut.base.clips[0].media.duration_ms -= 1;
        assert_eq!(eligible(&cut, REQUEST), None);
    }

    #[test]
    fn authored_retime_effects_and_other_bindings_keep_legacy() {
        let cut = example();
        let id = cut.base.clips[0].id;
        for mode in [
            Retime::Forward { speed: 1.0 },
            Retime::Reverse { speed: 1.25 },
            Retime::Reverse {
                speed: 1.0 + f32::EPSILON,
            },
            Retime::Freeze {
                source_ms: 250,
                duration_ms: 1_000,
            },
        ] {
            let mut other = cut.clone();
            other.primary_retimes.insert(id, mode);
            assert_eq!(eligible(&other, REQUEST), None, "{mode:?}");
        }
        let mut other = cut.clone();
        other.v1_gaps.insert(id, 125);
        assert_eq!(eligible(&other, REQUEST), None);
        let mut other = cut.clone();
        other.speed_curves.insert(id, SpeedCurve::default());
        assert_eq!(eligible(&other, REQUEST), None);
        let mut other = cut.clone();
        other.color_grades.insert(id, ColorGrade::default());
        assert_eq!(eligible(&other, REQUEST), None);
        let mut other = cut.clone();
        other.base.clips[0].blur_frames = 2;
        assert_eq!(eligible(&other, REQUEST), None);
        let mut other = cut.clone();
        other.transitions.push(Transition {
            after_id: id,
            kind: TransitionKind::Dissolve,
            duration_ms: 125,
        });
        assert_eq!(eligible(&other, REQUEST), None);
        let mut other = cut.clone();
        other.overlays.push(Overlay {
            id: id + 1,
            media: cut.base.clips[0].media.clone(),
            in_ms: 0,
            out_ms: 1_000,
            start_ms: 0,
            x: 0.0,
            y: 0.0,
            width: 0.5,
            opacity: 0.0,
        });
        assert_eq!(eligible(&other, REQUEST), None);
        let mut other = cut.clone();
        other.detached_audio.insert(
            id + 1,
            DetachedAudioLink {
                video_id: id,
                stream_index: 1,
                anchor_start_ms: 0,
                anchor_end_ms: 1_000,
            },
        );
        assert_eq!(eligible(&other, REQUEST), None);
        let mut other = cut.clone();
        other.source_relink_pin = Some(RelinkPin {
            clip_id: id,
            fingerprint: RelinkFingerprint {
                bytes: 1_024,
                sha256: "1".repeat(64),
            },
        });
        assert_eq!(eligible(&other, REQUEST), None);
        let mut other = cut.clone();
        other.a1_bell_eq = Some(A1BellEq {
            clip_id: id + 1,
            visible_samples: 24_000,
            center_hz: 1_000,
            q_milli: 1_000,
            gain_cdb: 0,
            enabled: false,
        });
        assert_eq!(eligible(&other, REQUEST), None);
    }

    #[test]
    fn actual_frame_extent_raster_and_stream_pair_are_checked_at_eof() {
        let raster = (640, 360);
        let selected = REQUEST.original_streams;
        assert!(WINDOW.fits_decoded(30, raster, selected, selected));
        assert!(WINDOW.fits_decoded(31, raster, selected, selected));
        assert!(!WINDOW.fits_decoded(29, raster, selected, selected));
        for wrong in [(0, 360), (640, 0), (1921, 360), (640, 1081)] {
            assert!(!WINDOW.fits_decoded(30, wrong, selected, selected));
        }
        for wrong in [(2, Some(1)), (0, Some(2)), (0, None)] {
            assert!(!WINDOW.fits_decoded(30, raster, wrong, selected));
        }
    }
}
