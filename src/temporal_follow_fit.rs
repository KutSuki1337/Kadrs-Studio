//! Analyze an existing Temporal Brush stroke against its own original.
//! Global follows the whole frame; Subject uses explicitly chosen fitted
//! pixels. Both share ordinary Follow's active/reference/donor clock.

use crate::{
    media::MediaTools,
    media_source_witness::MediaSourceWitness,
    motion_dna_decode::decode_motion_similarity_pts,
    motion_dna_roi::{analyze_subject_roi, load_subject_roi_anchor, SubjectRoi, SubjectRoiAnchor},
    motion_dna_similarity_fit::fit_pts,
    motion_transition::SourceStamp,
    temporal_brush::TemporalMode,
    temporal_follow::{request_for, FollowRequest, TemporalFollow},
    timeline::Timeline,
};
use anyhow::{ensure, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Temporal Brush motion analysis canceled"
    );
    Ok(())
}

/// Analyze the bounded source scope for one existing Freeze or Delay
/// stroke. No timeline edits, cross-clip donor, proxy, or preexisting
/// Motion DNA profile is used. The caller separately reviews and applies
/// the returned validated evidence as one edit.
pub fn analyze_temporal_follow(
    tools: &MediaTools,
    t: &Timeline,
    clip_id: u64,
    stroke_id: u64,
    reference_ms: u64,
    cancel: &AtomicBool,
) -> Result<TemporalFollow> {
    check_cancel(cancel)?;
    let request = request_for(t, clip_id, stroke_id, reference_ms)?;
    let clip = request.clip;
    let stroke = request.stroke;

    check_cancel(cancel)?;
    let source = SourceStamp::read(&clip.media.path)
        .context("Cannot stamp original Temporal Brush source before analysis")?;
    check_cancel(cancel)?;
    // No proxy lookup or user-selected second reference. Keep the decoder's
    // original-picture identity and seek-relative integer PTS together.
    let decoded = decode_motion_similarity_pts(
        tools,
        &clip.media,
        request.seek_ms,
        request.window_ms,
        cancel,
    )
    .context("Cannot decode observed Temporal Brush source frames")?;
    let (fit_width, fit_height) = (decoded.decoded.width, decoded.decoded.height);
    let mut profile =
        fit_pts(&decoded, cancel).context("Cannot fit observed Temporal Brush source motion")?;
    let similarity = profile
        .similarity
        .as_mut()
        .context("Temporal Brush analysis returned no similarity evidence")?;
    ensure!(
        similarity.source_clock.is_some(),
        "Temporal Brush analysis returned no observed source clock"
    );
    // Leave measured coefficients intact. This effect consumes only the
    // global translation and does not offer scale or rotation tracking.
    similarity.translation_enabled = true;
    similarity.zoom_enabled = false;
    similarity.roll_enabled = false;

    let candidate = TemporalFollow {
        clip_id,
        stroke_id,
        trim_in_ms: clip.in_ms,
        trim_out_ms: clip.out_ms,
        stroke_start_ms: stroke.start_ms,
        stroke_end_ms: stroke.end_ms,
        mode: stroke.mode,
        reference_ms: request.reference_ms,
        seek_ms: request.seek_ms,
        window_ms: request.window_ms,
        fit_width,
        fit_height,
        profile,
        source,
        strength: 1.0,
    };
    // Shared model requires uninterrupted relevant coverage, enough
    // trusted measured intervals, and ranges including actual donors. Do
    // not pad, bridge a cut, extrapolate, or save an untrusted draft.
    candidate
        .validate()
        .context("Temporal Brush motion did not have trustworthy source coverage")?;
    check_cancel(cancel)?;

    let after = SourceStamp::read(&clip.media.path)
        .context("Cannot recheck original Temporal Brush source after analysis")?;
    ensure!(
        after == candidate.source,
        "Original Temporal Brush source changed during motion analysis"
    );
    check_cancel(cancel)?;
    Ok(candidate)
}

/// Load the actual first observed grayscale picture in the inherited
/// active/reference/donor seek window. The ROI is a new tracking seed,
/// not a paint mask or a change to the original brush reference.
pub fn load_temporal_follow_subject_anchor(
    tools: &MediaTools,
    t: &Timeline,
    clip_id: u64,
    stroke_id: u64,
    reference_ms: u64,
    cancel: &AtomicBool,
) -> Result<SubjectRoiAnchor> {
    check_cancel(cancel)?;
    let request = subject_request(t, clip_id, stroke_id, reference_ms)?;
    check_cancel(cancel)?;
    // Preserve identity across a cold stream probe and the first decode;
    // the returned anchor then retains its own existing original witness.
    let original = MediaSourceWitness::capture(&request.clip.media.path)
        .context("Не удалось закрепить исходник выбора области Freeze")?;
    let selected = subject_stream(tools, &request, cancel)?;
    original.revalidate_at(&request.clip.media.path)?;
    let anchor = load_subject_roi_anchor(
        tools,
        &request.clip.media,
        request.seek_ms,
        request.window_ms,
        cancel,
    )
    .context("Не удалось открыть реальный кадр для выбора области Freeze")?;
    check_cancel(cancel)?;
    anchor.verify_subject_roi_source(&request.clip.media, request.seek_ms, request.window_ms)?;
    original.revalidate_at(&request.clip.media.path)?;
    check_selected_subject_stream(tools, &request, selected)?;
    check_cancel(cancel)?;
    Ok(anchor)
}

/// Measure the explicitly selected region, using the existing ROI fitter
/// and the ordinary Freeze Follow producer/consumer clock. The returned
/// data is the old path-free Follow evidence, not the rectangle or an
/// authority to attach it. The editor must also retain the exact selection,
/// stroke, reference and project revision around its review and Apply.
pub fn analyze_temporal_follow_subject(
    tools: &MediaTools,
    t: &Timeline,
    clip_id: u64,
    stroke_id: u64,
    reference_ms: u64,
    anchor: &SubjectRoiAnchor,
    roi: SubjectRoi,
    cancel: &AtomicBool,
) -> Result<TemporalFollow> {
    check_cancel(cancel)?;
    let request = subject_request(t, clip_id, stroke_id, reference_ms)?;
    let clip = request.clip;
    let stroke = request.stroke;
    roi.validate(anchor.width, anchor.height)
        .context("Недопустимая область на исходном кадре Freeze")?;
    let recheck = || -> Result<()> {
        check_cancel(cancel)?;
        anchor
            .verify_subject_roi_source(&clip.media, request.seek_ms, request.window_ms)
            .context("Исходник или диапазон выбранной области Freeze изменился")
    };
    recheck()?;
    let selected = subject_stream(tools, &request, cancel)?;
    recheck()?;
    // Preserve the saved/original format: this stamp reads bounded strips
    // and is portable. The transient anchor separately binds the actual
    // opened file, exact raw path, first pixels and observed source clock.
    let source = SourceStamp::read(&clip.media.path)
        .context("Не удалось закрепить исходник выбранной области Freeze")?;
    recheck()?;
    let profile = analyze_subject_roi(
        tools,
        &clip.media,
        request.seek_ms,
        request.window_ms,
        anchor,
        roi,
        cancel,
    )
    .context("Выбранную область Freeze не удалось надежно проследить")?;
    check_cancel(cancel)?;

    let candidate = TemporalFollow {
        clip_id,
        stroke_id,
        trim_in_ms: clip.in_ms,
        trim_out_ms: clip.out_ms,
        stroke_start_ms: stroke.start_ms,
        stroke_end_ms: stroke.end_ms,
        mode: stroke.mode,
        reference_ms: request.reference_ms,
        seek_ms: request.seek_ms,
        window_ms: request.window_ms,
        fit_width: anchor.width,
        fit_height: anchor.height,
        profile,
        source,
        strength: 1.0,
    };
    // Same exact donor/recipient/reference coverage and minimum trusted
    // measured intervals. No extending, thinning or padding the profile
    // and no fallback to the whole-frame fitter.
    candidate
        .validate()
        .context("Выбранная область не покрывает время мазка, опоры и донора Freeze")?;
    recheck()?;
    let after = SourceStamp::read(&clip.media.path)
        .context("Не удалось повторно проверить исходник выбранной области Freeze")?;
    ensure!(
        after == candidate.source,
        "Исходник изменился во время анализа выбранной области Freeze"
    );
    recheck()?;
    check_selected_subject_stream(tools, &request, selected)?;
    check_cancel(cancel)?;
    Ok(candidate)
}

/// Match the ordinary compositor’s selected stream, even on a cold
/// cache. The existing bounded header call has no token; keep the two
/// cancellable phases and never accept its result after cancellation.
fn subject_stream(
    tools: &MediaTools,
    request: &FollowRequest<'_>,
    cancel: &AtomicBool,
) -> Result<u32> {
    check_cancel(cancel)?;
    let path = &request.clip.media.path;
    let (_, cached) = tools.cached_video_input(path)?;
    if let Some(video) = cached {
        return Ok(video);
    }
    check_cancel(cancel)?;
    let streams = tools.stream_indices(path);
    check_cancel(cancel)?;
    let (video, _) = streams.context("Не удалось определить видеопоток оригинала Freeze")?;
    check_selected_subject_stream(tools, request, video)?;
    Ok(video)
}

fn check_selected_subject_stream(
    tools: &MediaTools,
    request: &FollowRequest<'_>,
    video: u32,
) -> Result<()> {
    ensure!(
        tools.cached_video_input(&request.clip.media.path)?.1 == Some(video),
        "Выбранный видеопоток оригинала Freeze изменился; откройте область заново"
    );
    Ok(())
}

fn subject_request(
    t: &Timeline,
    clip_id: u64,
    stroke_id: u64,
    reference_ms: u64,
) -> Result<FollowRequest<'_>> {
    let request = request_for(t, clip_id, stroke_id, reference_ms)?;
    ensure!(
        matches!(request.stroke.mode, TemporalMode::Freeze { .. }),
        "Выбор области доступен только для обычного мазка Freeze; для Delay остаётся весь кадр"
    );
    Ok(request)
}

#[cfg(test)]
mod subject_follow_bridge_tests {
    use super::*;
    use crate::{
        model::Media,
        temporal_brush::{BrushPoint, TemporalStroke},
    };

    const STROKE: u64 = 7;

    fn fixture(mode: TemporalMode) -> Result<(Timeline, u64)> {
        let mut cut = Timeline::default();
        cut.base.fps = 24;
        let id = cut.append_video(Media {
            path: std::env::temp_dir().join("unopened-temporal-follow-original.mp4"),
            duration_ms: 2_000,
            has_audio: false,
        })?;
        cut.base.clips[0].in_ms = 500;
        cut.base.clips[0].out_ms = 1_750;
        cut.set_temporal_strokes(
            id,
            vec![TemporalStroke {
                id: STROKE,
                start_ms: 800,
                end_ms: 1_200,
                mode,
                points: vec![BrushPoint { x: 0.55, y: 0.4 }],
                radius: 0.08,
                feather: 0.3,
                strength: 1.0,
            }],
        )?;
        Ok((cut, id))
    }

    #[test]
    fn original_donor_recipient_and_reference_window_is_identical() -> Result<()> {
        let (mut cut, id) = fixture(TemporalMode::Freeze { anchor_ms: 750 })?;
        for fps in [24, 30, 60, 120] {
            cut.base.fps = fps;
            for reference in [800, 1_000, 1_010, 1_199] {
                let whole = request_for(&cut, id, STROKE, reference)?;
                let area = subject_request(&cut, id, STROKE, reference)?;
                assert!(std::ptr::eq(whole.clip, area.clip));
                assert!(std::ptr::eq(whole.stroke, area.stroke));
                assert_eq!(
                    (area.seek_ms, area.window_ms, area.reference_ms),
                    (whole.seek_ms, whole.window_ms, whole.reference_ms)
                );
            }
        }
        let pick = subject_request(&cut, id, STROKE, 1_000)?;
        // The donor snaps to 733 1/3 ms on the existing 30fps grid;
        // the latest eligible recipient over the grids is 1191 2/3 ms.
        assert_eq!((pick.seek_ms, pick.window_ms), (483, 959));
        let other_ref = subject_request(&cut, id, STROKE, 1_010)?;
        assert_eq!(
            (pick.seek_ms, pick.window_ms),
            (other_ref.seek_ms, other_ref.window_ms)
        );
        assert_ne!(pick.reference_ms, other_ref.reference_ms);
        assert!(subject_request(&cut, id, STROKE, 1_200).is_err());
        assert!(subject_request(&cut, id, STROKE, 799).is_err());
        Ok(())
    }

    #[test]
    fn new_entry_refuses_delay_wrong_scope_and_inactive_stroke_without_media() -> Result<()> {
        let (mut cut, id) = fixture(TemporalMode::Delay { delay_ms: 125 })?;
        assert!(request_for(&cut, id, STROKE, 1_000).is_ok());
        let err = subject_request(&cut, id, STROKE, 1_000).unwrap_err();
        assert!(
            err.to_string().contains("только для обычного мазка Freeze"),
            "{err:#}"
        );
        let mut mark = cut.temporal_strokes_for(id)[0].clone();
        mark.mode = TemporalMode::Freeze { anchor_ms: 750 };
        mark.strength = 0.0;
        cut.set_temporal_strokes(id, vec![mark])?;
        assert!(subject_request(&cut, id, STROKE, 1_000).is_err());
        assert!(subject_request(&cut, id, STROKE + 1, 1_000).is_err());
        assert!(subject_request(&cut, id + 1, STROKE, 1_000).is_err());
        assert!(check_cancel(&AtomicBool::new(true)).is_err());
        Ok(())
    }
}
