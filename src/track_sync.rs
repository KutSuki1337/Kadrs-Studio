//! Sync protection for authored audio lanes. This is a transaction guard,
//! not auto-follow: neither audio nor picture is moved by the guard.

use crate::{
    model::{Clip, Media},
    native_v1::{supports_native_rate, NativeSpan, NativeV1},
    timeline::{AudioClip, Timeline},
};
use anyhow::{bail, ensure, Context, Result};
use std::collections::BTreeMap;

const SAMPLES_PER_SECOND: u128 = 48_000;
const SAMPLES_PER_MS: u128 = SAMPLES_PER_SECOND / 1_000;

/// Checks validated snapshots as part of normal edit authorization. A mark
/// on an existing lane governs this edit, even if the draft removes the mark.
/// Mute, name and gain do not release or move a protected audio interval.
pub(crate) fn authorize_sync(before: &Timeline, after: &Timeline) -> Result<()> {
    let protected = &before.track_locks.audio_sync;
    if protected.is_empty() {
        return Ok(());
    }

    // Key by ID, not array order. An existing item on a protected track can
    // neither leave nor be replaced; an unprotected item cannot enter, and
    // a new item cannot be inserted there. Active and muted lanes both count.
    let old: BTreeMap<_, _> = before
        .audio
        .iter()
        .filter(|item| protected.contains(&item.track))
        .map(|item| (item.id, item))
        .collect();
    let new: BTreeMap<_, _> = after
        .audio
        .iter()
        .filter(|item| protected.contains(&item.track))
        .map(|item| (item.id, item))
        .collect();
    for (&id, &item) in &old {
        ensure!(
            new.get(&id).is_some_and(|other| same_audio_anchor(item, other))
                && before.detached_audio.get(&id) == after.detached_audio.get(&id),
            "Защита синхронизации дорожки «{}»: нельзя удалять, перемещать, обрезать или заменять аудио №{id}, либо менять его связь с V1",
            lane_name(before, item.track)
        );
    }
    for (&id, item) in &new {
        ensure!(
            old.contains_key(&id),
            "Защита синхронизации дорожки «{}»: нельзя добавлять на неё аудио №{id}",
            lane_name(before, item.track)
        );
    }

    if old.is_empty() || same_v1_mapping_spec(before, after) {
        return Ok(());
    }

    let fps = before.base.fps;
    ensure!(
        fps == after.base.fps && supports_native_rate(fps),
        "Защита синхронизации: изменённую V1 нельзя сравнить на одной точной кадровой сетке"
    );
    let unresolved =
        "Защита синхронизации: не удалось доказать неизменность V1 на защищённом участке";
    let left = exact_spans(before).context(unresolved)?;
    let right = exact_spans(after).context(unresolved)?;

    // Walk the union of span starts/ends without iterating programme frames,
    // gaps or individual audio samples. Native spans are nonoverlapping and
    // bounded by MAX_NATIVE_CLIPS. There are at most two boundaries per
    // span, regardless of programme duration.
    let mut at = 0;
    let (mut li, mut ri) = (0, 0);
    loop {
        let (l, l_next) = interval_at(&left, &before.base.clips, &mut li, at);
        let (r, r_next) = interval_at(&right, &after.base.clips, &mut ri, at);
        let end = match (l_next, r_next) {
            (Some(l), Some(r)) => l.min(r),
            (Some(end), None) | (None, Some(end)) => end,
            (None, None) => break,
        };
        // At fixed FPS both sides advance one source frame per programme
        // frame. Equal first mappings imply equality on the whole interval.
        if l != r {
            let from = frame_sample(at, fps);
            let to = frame_sample(end, fps);
            if let Some(item) = old.values().find(|item| overlaps_audio(from, to, item)) {
                bail!(
                    "Защита синхронизации дорожки «{}»: правка V1 меняет кадры [{at}, {end}) под аудио №{}",
                    lane_name(before, item.track),
                    item.id
                );
            }
        }
        at = end;
    }
    Ok(())
}

fn same_audio_anchor(a: &AudioClip, b: &AudioClip) -> bool {
    a.id == b.id
        && a.track == b.track
        && a.path == b.path
        && a.source_duration_ms == b.source_duration_ms
        && (a.in_ms, a.out_ms, a.start_ms) == (b.in_ms, b.out_ms, b.start_ms)
}

fn lane_name(timeline: &Timeline, id: u8) -> String {
    timeline
        .audio_tracks
        .iter()
        .find(|track| track.id == id)
        .map(|track| track.name.clone())
        .unwrap_or_else(|| format!("ID {id}"))
}

fn same_v1_mapping_spec(a: &Timeline, b: &Timeline) -> bool {
    // This fast path permits unrelated edits even on a legacy/VFR project
    // whose mapping we cannot prove from authored data. Color, volume, lane
    // flags, canvas dimensions and non-V1 content are deliberately omitted.
    a.base.fps == b.base.fps
        && a.native_v1 == b.native_v1
        && a.transitions == b.transitions
        && a.transition_projections == b.transition_projections
        && a.transition_graphs == b.transition_graphs
        && a.detached_audio == b.detached_audio
        && a.motion_blurs == b.motion_blurs
        && a.temporal_strokes == b.temporal_strokes
        && a.base.clips.len() == b.base.clips.len()
        && a.base.clips.iter().zip(&b.base.clips).all(|(l, r)| {
            l.id == r.id
                && l.media == r.media
                && (l.in_ms, l.out_ms, l.blur_frames) == (r.in_ms, r.out_ms, r.blur_frames)
                && a.gap_before(l.id) == b.gap_before(r.id)
                && a.primary_retime(l.id) == b.primary_retime(r.id)
                && a.speed_curve(l.id) == b.speed_curve(r.id)
        })
}

fn exact_spans(timeline: &Timeline) -> Result<Vec<NativeSpan>> {
    if let Some(native) = &timeline.native_v1 {
        // Keep this public transaction boundary panic-free even if a caller
        // has not yet validated its proposed native shape against V1.
        native.validate_against(timeline)?;
        native.spans()
    } else {
        // Only a positively exact *authored* 1x legacy grid is eligible here.
        // This is not a media cadence probe; using native media still needs
        // the normal source authentication in precision edit / rendering.
        NativeV1::from_legacy(timeline)?.spans()
    }
}

#[derive(PartialEq, Eq)]
struct Mapping<'a> {
    clip_id: u64,
    media: &'a Media,
    source_frame: u64,
}

/// Resolve the current piece (including a black gap) and its next boundary.
/// Both arrays come from validated timelines in the same V1 order.
fn interval_at<'a>(
    spans: &[NativeSpan],
    clips: &'a [Clip],
    index: &mut usize,
    at: u64,
) -> (Option<Mapping<'a>>, Option<u64>) {
    while spans.get(*index).is_some_and(|span| span.end <= at) {
        *index += 1;
    }
    let Some(span) = spans.get(*index) else {
        return (None, None);
    };
    if at < span.start {
        return (None, Some(span.start));
    }
    (
        Some(Mapping {
            clip_id: span.id,
            media: &clips[*index].media,
            source_frame: span.source_in + (at - span.start),
        }),
        Some(span.end),
    )
}

fn frame_sample(frame: u64, fps: u32) -> u128 {
    // All supported native rates divide 48 kHz exactly. Use u128 so a legal
    // long blank interval/large programme origin cannot wrap sample values.
    u128::from(frame) * SAMPLES_PER_SECOND / u128::from(fps)
}

fn overlaps_audio(from: u128, to: u128, audio: &AudioClip) -> bool {
    let start = u128::from(audio.start_ms) * SAMPLES_PER_MS;
    let end = u128::from(audio.end_ms()) * SAMPLES_PER_MS;
    from < end && start < to
}
