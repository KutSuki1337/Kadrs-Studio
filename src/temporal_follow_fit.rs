//! Analyze an existing Temporal Brush stroke against its own original
//! source. This is measured global XY translation, not subject tracking.
//! The model supplies the exact active/reference/donor scope; decoder and
//! fitter are the same observed-PTS route used by Motion DNA.

use crate::{
    media::MediaTools,
    motion_dna_decode::decode_motion_similarity_pts,
    motion_dna_similarity_fit::fit_pts,
    motion_transition::SourceStamp,
    temporal_follow::{request_for, TemporalFollow},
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
