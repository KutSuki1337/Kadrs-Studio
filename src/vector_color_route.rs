//! Conservative qualification for the existing vector-blur RGB transport.
//! This attests to the effective decoded AVFrames, not the independent
//! provenance or agreement of source container color atoms and H.264 VUI.

use crate::{
    foundation::clock::FrameRate,
    media::MediaTools,
    model::Clip,
    precision_probe::{authenticate_sdr_lut, VerifiedCfrSource},
    timeline::Timeline,
};
use anyhow::{ensure, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};

/// For a matching job only, keep the same selected physical original as
/// the legacy renderer. The caller checks the authored FPS against the
/// effective snapshot and revalidates the retained witness around I/O.
/// Only the dedicated original Program Draft entry can supply the
/// authored raster for its one proved smaller profile. No matching
/// profile (including failed preliminary certification) keeps the legacy
/// path. Cancellation is not a request for a legacy retry.
pub(crate) fn certify(
    tools: &MediaTools,
    timeline: &Timeline,
    clip: &Clip,
    total_frames: u64,
    picture_start: u64,
    picture_frames: u64,
    uses_project_proxies: bool,
    authored_draft_raster: Option<(u32, u32)>,
    cancel: &AtomicBool,
) -> Result<Option<VerifiedCfrSource>> {
    check_cancel(cancel)?;
    let Some(source_out) = eligible_trim_end(
        timeline,
        clip,
        total_frames,
        picture_start,
        picture_frames,
        uses_project_proxies,
    ) else {
        return Ok(None);
    };
    let fps = FrameRate::new(timeline.base.fps, 1)?;
    // Existing bounded verification checks the chosen source stream and
    // every decoded frame, not just inheritable stream headers. No extra
    // requests or new persistent proof/cache; failed proofs aren't cached.
    let inspected = authenticate_sdr_lut(tools, &clip.media, fps, cancel);
    check_cancel(cancel)?;
    let Ok(source) = inspected else {
        return Ok(None);
    };
    if source.streams().0 != 0
        || !matches_raster(
            timeline.base.fps,
            (timeline.base.width, timeline.base.height),
            source.decoded_raster(),
            authored_draft_raster,
        )
        || source
            .decoded_timing()
            .is_none_or(|(frames, _, _)| source_out > frames)
    {
        return Ok(None);
    }
    source
        .revalidate_media(&clip.media)
        .context("Vector Motion Blur original changed after SDR BT.709 qualification")?;
    check_cancel(cancel)?;
    Ok(Some(source))
}

fn matches_raster(
    fps: u32,
    effective: (u32, u32),
    decoded: Option<(u32, u32)>,
    authored_draft: Option<(u32, u32)>,
) -> bool {
    // KD-01 remains independent of the additional draft context.
    if decoded == Some(effective) {
        return true;
    }
    // A mathematically equal DAR does not guarantee that the legacy
    // floating-point fit fills the canvas. Admit only the measured pair.
    matches!(
        (fps, effective, decoded, authored_draft),
        (24, (512, 288), Some((640, 360)), Some((640, 360)))
    )
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Render canceled");
    Ok(())
}

fn eligible_trim_end(
    cut: &Timeline,
    clip: &Clip,
    total_frames: u64,
    picture_start: u64,
    picture_frames: u64,
    uses_project_proxies: bool,
) -> Option<u64> {
    let [only] = cut.base.clips.as_slice() else {
        return None;
    };
    let (width, height, fps) = (cut.base.width, cut.base.height, cut.base.fps);
    if only != clip
        || only.media.path.as_os_str() != clip.media.path.as_os_str()
        || uses_project_proxies
        || cut.native_v1.is_some()
        || !matches!(fps, 24 | 60 | 120)
        || !(2..=1920).contains(&width)
        || !(2..=1080).contains(&height)
        || width % 2 != 0
        || height % 2 != 0
        || picture_start != 0
        || picture_frames < 2
        || picture_frames != total_frames
        || cut.gap_before(clip.id) != 0
        || !cut.primary_retime(clip.id).is_identity()
        || cut.speed_curve(clip.id).is_some()
        || cut.motion_blur(clip.id).is_none()
        || clip.blur_frames >= 2
        || !cut.color_grade(clip.id).is_identity()
        || cut.v1_sdr_lut.is_some()
        || !cut.transitions.is_empty()
        || !cut.transition_graphs.is_empty()
        || !cut.motion_transitions.is_empty()
        || !cut.temporal_strokes.is_empty()
        || !cut.temporal_follows.is_empty()
        || !cut.temporal_impacts.is_empty()
        || !cut.transform_fx.is_empty()
        || !cut.visual_fx.is_empty()
        || !cut.motion_bindings.is_empty()
        || !cut.overlays.is_empty()
        || cut.track_matte.is_some()
        || cut.pip_chroma.is_some()
        || !cut.scene_clips.is_empty()
        || !cut.titles.is_empty()
        || (cut.captions_visible && !cut.captions.is_empty())
        || cut
            .impact_pulses
            .iter()
            .any(|pulse| pulse.intensity > 0.0 && pulse.flash > 0.0)
        || !cut.impact_chroma.is_empty()
        || !cut.detached_audio.is_empty()
        || cut.hfr_pitch_audio.is_some()
        || clip.in_ms >= clip.out_ms
        || clip.out_ms > clip.media.duration_ms
    {
        return None;
    }

    // Do not round a legacy shadow to a nearby frame. The half-open edit
    // must inhabit the same exact grid as the confirmed physical original.
    let ordinal = |millis: u64| {
        let ticks = millis.checked_mul(u64::from(fps))?;
        (ticks % 1_000 == 0).then_some(ticks / 1_000)
    };
    let source_in = ordinal(clip.in_ms)?;
    let source_out = ordinal(clip.out_ms)?;
    (source_out.checked_sub(source_in)? == picture_frames).then_some(source_out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::Media, motion_blur::MotionBlur, retime::Retime};

    fn plain(fps: u32) -> Timeline {
        let mut cut = Timeline::default();
        cut.base.width = 320;
        cut.base.height = 180;
        cut.base.fps = fps;
        let id = cut
            .append_video(Media {
                path: std::env::temp_dir().join("vector-color-709-model-fixture.mp4"),
                duration_ms: 2_000,
                has_audio: false,
            })
            .unwrap();
        cut.base.clips[0].in_ms = 250;
        cut.base.clips[0].out_ms = 1_250;
        cut.set_motion_blur(
            id,
            Some(MotionBlur {
                amount: 70,
                ..MotionBlur::default()
            }),
        )
        .unwrap();
        cut
    }

    fn at_authored_bounds(cut: &Timeline) -> Option<u64> {
        let frames = u64::from(cut.base.fps);
        eligible_trim_end(cut, &cut.base.clips[0], frames, 0, frames, false)
    }

    #[test]
    fn exact_raster_kd01_is_independent_of_draft_context() {
        for fps in [24, 60, 120] {
            for size in [(320, 180), (512, 288), (640, 360), (1920, 1080)] {
                for authored in [None, Some((640, 360)), Some((1280, 720))] {
                    assert!(matches_raster(fps, size, Some(size), authored));
                }
            }
        }
        assert!(!matches_raster(24, (512, 288), None, Some((640, 360))));
    }

    #[test]
    fn only_measured_authored_original_draft_matches_smaller_raster() {
        const SMALL: (u32, u32) = (512, 288);
        const ORIGINAL: Option<(u32, u32)> = Some((640, 360));
        assert!(matches_raster(24, SMALL, ORIGINAL, ORIGINAL));
        for fps in [30, 60, 120] {
            assert!(!matches_raster(fps, SMALL, ORIGINAL, ORIGINAL));
        }
        assert!(!matches_raster(24, SMALL, ORIGINAL, None));
        assert!(!matches_raster(24, SMALL, ORIGINAL, Some((1280, 720))));
        assert!(!matches_raster(24, SMALL, Some((1280, 720)), ORIGINAL));
        assert!(!matches_raster(
            24,
            SMALL,
            Some((1280, 720)),
            Some((1280, 720))
        ));
        assert!(!matches_raster(24, (480, 270), ORIGINAL, ORIGINAL));
        assert!(!matches_raster(
            24,
            (528, 432),
            Some((990, 810)),
            Some((990, 810))
        ));
    }

    #[test]
    fn exact_nonzero_trims_and_complete_picture_are_required() {
        for fps in [24, 60, 120] {
            let cut = plain(fps);
            assert_eq!(at_authored_bounds(&cut), Some(5 * u64::from(fps) / 4));
            let clip = &cut.base.clips[0];
            let n = u64::from(fps);
            assert!(eligible_trim_end(&cut, clip, n, 1, n, false).is_none());
            assert!(eligible_trim_end(&cut, clip, n + 1, 0, n, false).is_none());
            assert!(eligible_trim_end(&cut, clip, n - 1, 0, n - 1, false).is_none());
            assert!(eligible_trim_end(&cut, clip, n, 0, n, true).is_none());
            let mut inexact = cut;
            inexact.base.clips[0].in_ms += 1;
            assert!(at_authored_bounds(&inexact).is_none());
            inexact.base.clips[0].out_ms += 1;
            assert!(at_authored_bounds(&inexact).is_none());
        }
    }

    #[test]
    fn changed_member_retimed_picture_trail_noop_or_added_clip_keeps_legacy() {
        let cut = plain(24);
        let id = cut.base.clips[0].id;
        let mut other = cut.base.clips[0].clone();
        other.media.path.set_file_name("another-original.mp4");
        assert!(eligible_trim_end(&cut, &other, 24, 0, 24, false).is_none());
        let mut candidate = cut.clone();
        candidate
            .primary_retimes
            .insert(id, Retime::Forward { speed: 0.5 });
        assert!(at_authored_bounds(&candidate).is_none());
        let mut candidate = cut.clone();
        candidate.base.clips[0].blur_frames = 2;
        assert!(at_authored_bounds(&candidate).is_none());
        let mut candidate = cut.clone();
        candidate.motion_blurs.get_mut(&id).unwrap().amount = 0;
        assert!(at_authored_bounds(&candidate).is_none());
        let mut candidate = cut.clone();
        candidate.v1_gaps.insert(id, 1);
        assert!(at_authored_bounds(&candidate).is_none());
        let mut candidate = cut;
        candidate
            .append_video(other.media)
            .expect("second original is legal but not qualified");
        assert!(at_authored_bounds(&candidate).is_none());
    }

    #[test]
    fn unsupported_rate_geometry_and_cancellation_are_not_promoted() {
        assert!(at_authored_bounds(&plain(30)).is_none());
        let mut cut = plain(60);
        cut.base.width = 321;
        assert!(at_authored_bounds(&cut).is_none());
        cut.base.width = 1920;
        cut.base.height = 1082;
        assert!(at_authored_bounds(&cut).is_none());
        let canceled = AtomicBool::new(true);
        assert!(check_cancel(&canceled).is_err());
    }
}
