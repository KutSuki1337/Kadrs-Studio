//! Exact native-clock V1 planning without rounding, repairs, or writes.
//!
//! The model can prove authored millisecond/frame geometry but not media
//! cadence. The caller must positively check original CFR for every returned
//! proof ID, reject a stale snapshot and honor the V1 lock before applying.

use crate::foundation::clock::FrameRate;
use crate::model::Clip;
use crate::native_v1::{supports_native_rate, NativeClip, NativeSpan, NativeV1};
use crate::precision_clock::{grid, Grid};
use crate::timeline::{Timeline, VideoSpan};
use crate::track_locks::authorize_edit;
use anyhow::{bail, ensure, Context, Result};
use std::collections::HashSet;

pub const MAX_PRECISION_CHANGES: usize = 32;
const LEGACY_ROLL_ERROR: &str = "Roll доступен только на нативной кадровой сетке V1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    RippleHead,
    RippleTail,
    Slip,
    Slide,
    /// Move the shared seam of the selected left V1 and its right neighbor.
    Roll,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrecisionChange {
    pub id: u64,
    /// [programme start, programme end, source in, source out], whole
    /// frames at the verified native project rate. End values are exclusive.
    pub before: [u64; 4],
    pub after: [u64; 4],
}

#[derive(Debug, Clone, PartialEq)]
pub struct PrecisionPlan {
    pub timeline: Timeline,
    /// Selected V1 ID first, then any additional source-modified donor IDs.
    /// A rigidly shifted suffix is not itself a new source-read proof.
    pub proof_ids: Vec<u64>,
    /// Changes in V1 playback order; unchanged items are not listed.
    pub changes: Vec<PrecisionChange>,
}

/// Build a candidate without mutating or repairing the supplied timeline.
///
/// Head moves source-in and ripples the suffix oppositely. Tail moves
/// source-out and ripples the suffix with it. Slip moves both source edges
/// with programme placement fixed. Slide retains the selected source trim,
/// extends/trims its immediate donors and preserves the outer programme seam.
/// Roll is only available in the native planner.
pub fn plan(
    timeline: &Timeline,
    id: u64,
    op: Operation,
    delta_frames: i64,
    v1_locked: bool,
) -> Result<Option<PrecisionPlan>> {
    ensure!(op != Operation::Roll, "{LEGACY_ROLL_ERROR}");
    if delta_frames == 0 {
        return Ok(None);
    }
    ensure!(!v1_locked, "Разблокируйте V1 перед точной правкой");
    ensure!(
        timeline.native_v1.is_none(),
        "Совместимый шаг (мс) недоступен для нативной сетки V1"
    );
    let clips = &timeline.base.clips;
    let selected = clips
        .iter()
        .position(|clip| clip.id == id)
        .context("Для точной правки выберите существующий клип V1")?;
    let (begin, end, source_deltas, proof_ids) = match op {
        Operation::RippleHead | Operation::RippleTail => {
            (selected, clips.len() - 1, vec![selected], vec![id])
        }
        Operation::Slip => (selected, selected, vec![selected], vec![id]),
        Operation::Slide => {
            ensure!(
                selected > 0 && selected + 1 < clips.len(),
                "Для Slide нужны соседние клипы слева и справа"
            );
            let left = selected - 1;
            let right = selected + 1;
            (
                left,
                right,
                vec![left, right],
                vec![id, clips[left].id, clips[right].id],
            )
        }
        Operation::Roll => bail!("{LEGACY_ROLL_ERROR}"),
    };
    ensure!(
        end - begin < MAX_PRECISION_CHANGES,
        "Эта правка затрагивает больше {MAX_PRECISION_CHANGES} клипов V1; сократите цепочку"
    );

    timeline
        .validate()
        .context("Исходный таймлайн не прошёл проверку")?;
    let grid = grid(FrameRate::new(timeline.base.fps, 1)?)?;
    let delta = i128::from(grid.frames_delta_to_ms(delta_frames).with_context(|| {
        format!(
            "Смещение {delta_frames} к. не сохраняется точно: шаг {} к.",
            grid.step_frames()
        )
    })?);
    let spans = timeline.video_spans();
    let before_frames = exact_programme(grid, clips, &spans)?;
    if op == Operation::Slide {
        ensure!(
            timeline.gap_before(id) == 0
                && timeline.gap_before(clips[selected + 1].id) == 0
                && spans[selected - 1].end_ms == spans[selected].start_ms
                && spans[selected].end_ms == spans[selected + 1].start_ms,
            "Для Slide оба стыка должны примыкать без зазора или перехода"
        );
    }

    for clip in &clips[begin..=end] {
        let id = clip.id;
        ensure!(
            timeline.primary_retime(id).is_identity() && timeline.speed_curve(id).is_none(),
            "Точная правка V1 №{id} требует скорости 1× без Reverse, Freeze и кривой скорости"
        );
        ensure!(
            timeline.linked_audio_for_video(id).is_none(),
            "Сначала верните отделённый звук клипа V1 №{id}; правка изменила бы его якорь"
        );
    }

    let seams: HashSet<_> = timeline
        .transitions
        .iter()
        .map(|seam| seam.after_id)
        .collect();
    let mut trims = Vec::with_capacity(source_deltas.len());
    for index in source_deltas {
        let clip = &clips[index];
        let id = clip.id;
        ensure!(
            !seams.contains(&id)
                && !index
                    .checked_sub(1)
                    .is_some_and(|left| seams.contains(&clips[left].id)),
            "Сначала удалите переход у клипа V1 №{id}, чья обрезка меняется"
        );
        ensure!(
            clip.blur_frames == 0
                && timeline.motion_blur(id).is_none()
                && timeline.temporal_strokes_for(id).is_empty(),
            "Сначала снимите Motion Trail, Motion Blur или Temporal Brush с клипа V1 №{id}, чья обрезка меняется"
        );
        let (input_shift, output_shift) = match op {
            Operation::RippleHead => (delta, 0),
            Operation::RippleTail => (0, delta),
            Operation::Slip => (delta, delta),
            Operation::Slide if index < selected => (0, delta),
            Operation::Slide => (delta, 0),
            Operation::Roll => bail!("{LEGACY_ROLL_ERROR}"),
        };
        let input = shift(clip.in_ms, input_shift)
            .with_context(|| format!("Недостаточно исходного материала перед клипом V1 №{id}"))?;
        let output = shift(clip.out_ms, output_shift).with_context(|| {
            format!("Конец исходного диапазона V1 №{id} вне допустимого времени")
        })?;
        ensure!(
            input < output && output <= clip.media.duration_ms,
            "Недостаточно исходного материала для V1 №{id}: нужен непустой диапазон 0…{} мс",
            clip.media.duration_ms
        );
        trims.push((index, input, output));
    }

    let mut candidate = timeline.clone();
    for (index, input, output) in trims {
        // The entire edit is one candidate. Do not repair or normalize any
        // sidecar or transition in response to tentative lengths.
        candidate.base.clips[index].in_ms = input;
        candidate.base.clips[index].out_ms = output;
    }
    candidate
        .validate()
        .context("Точная правка не может быть применена без изменения других данных")?;
    authorize_edit(timeline, &candidate)?;
    let after_spans = candidate.video_spans();
    let after_frames = exact_programme(grid, &candidate.base.clips, &after_spans)?;
    for (index, (before, after)) in spans.iter().zip(&after_spans).enumerate() {
        let (ds, de) = programme_delta(index, selected, op, delta);
        let id = clips[index].id;
        ensure!(
            shift(before.start_ms, ds) == Some(after.start_ms)
                && shift(before.end_ms, de) == Some(after.end_ms),
            "Не удалось доказать точные границы V1 №{id} без сдвига других клипов"
        );
    }

    let mut changes = Vec::with_capacity(end - begin + 1);
    for index in begin..=end {
        let old_clip = &clips[index];
        let new_clip = &candidate.base.clips[index];
        let id = old_clip.id;
        let before = frame_row(grid, before_frames[index], old_clip)?;
        let after = frame_row(grid, after_frames[index], new_clip)?;
        ensure!(
            before != after,
            "Точная правка не изменила границы клипа V1 №{id}"
        );
        changes.push(PrecisionChange { id, before, after });
    }
    Ok(Some(PrecisionPlan {
        timeline: candidate,
        proof_ids,
        changes,
    }))
}

/// Plan whole-frame native V1 operations at 24/30/60/120 fps. A nonzero
/// first edit prepares a v18 candidate, but leaves the open project in its
/// old schema until the caller verifies the originals and explicitly applies.
pub fn plan_native(
    timeline: &Timeline,
    id: u64,
    op: Operation,
    delta_frames: i64,
    v1_locked: bool,
) -> Result<Option<PrecisionPlan>> {
    if delta_frames == 0 {
        return Ok(None);
    }
    ensure!(!v1_locked, "Разблокируйте V1 перед точной правкой");
    ensure!(
        supports_native_rate(timeline.base.fps),
        "Нативная сетка V1 поддерживает 24, 30, 60 и 120 кадров/с"
    );
    timeline
        .validate()
        .context("Исходный таймлайн не прошёл проверку")?;
    let first_conversion = timeline.native_v1.is_none();
    let before = match &timeline.native_v1 {
        Some(native) => native.clone(),
        None => NativeV1::from_legacy(timeline)
            .context("Этот V1 нельзя преобразовать без округления или удаления данных")?,
    };
    let selected = before
        .clips
        .iter()
        .position(|clip| clip.id == id)
        .context("Для точной правки выберите существующий клип V1")?;
    let before_spans = before.spans()?;
    let mut next = before.clone();
    let last = next.clips.len() - 1;
    let delta = i128::from(delta_frames);
    let (begin, end) = match op {
        Operation::RippleHead => {
            change_native_trim(&mut next.clips[selected], delta, 0)?;
            (selected, last)
        }
        Operation::RippleTail => {
            change_native_trim(&mut next.clips[selected], 0, delta)?;
            (selected, last)
        }
        Operation::Slip => {
            change_native_trim(&mut next.clips[selected], delta, delta)?;
            (selected, selected)
        }
        Operation::Slide => {
            ensure!(
                selected > 0 && selected < last,
                "Для Slide нужны соседние клипы слева и справа"
            );
            ensure!(
                next.clips[selected].gap == 0 && next.clips[selected + 1].gap == 0,
                "Для Slide оба стыка должны примыкать без зазора"
            );
            change_native_trim(&mut next.clips[selected - 1], 0, delta)?;
            change_native_trim(&mut next.clips[selected + 1], delta, 0)?;
            (selected - 1, selected + 1)
        }
        Operation::Roll => {
            ensure!(
                selected < last,
                "Для Roll выберите левый клип с непосредственным соседом справа"
            );
            let right = selected + 1;
            ensure!(
                next.clips[right].gap == 0
                    && before_spans[selected].end == before_spans[right].start,
                "Roll требует плотного стыка без зазора между клипами"
            );
            change_native_trim(&mut next.clips[selected], 0, delta)?;
            change_native_trim(&mut next.clips[right], delta, 0)?;
            (selected, right)
        }
    };
    let after_spans = next.spans()?;
    // Verify the canonical result, not the rounded shadow. No operation
    // creates a gap or changes an existing gap's integer frame length.
    for (index, (old, new)) in before_spans.iter().zip(&after_spans).enumerate() {
        let (ds, de) = programme_delta(index, selected, op, delta);
        ensure!(
            old.id == new.id
                && shift(old.start, ds) == Some(new.start)
                && shift(old.end, de) == Some(new.end)
                && before.clips[index].gap == next.clips[index].gap,
            "Не удалось доказать кадровые границы V1 №{} без сдвига других клипов",
            old.id
        );
    }

    let mut candidate = timeline.clone();
    next.apply_projection(&mut candidate)
        .context("Недостаточно исходных кадров или невозможно отразить новое состояние V1")?;
    candidate.native_v1 = Some(next);
    candidate
        .validate()
        .context("Точная правка V1 несовместима с исходниками или данными проекта")?;
    authorize_edit(timeline, &candidate)?;

    let mut changes = Vec::with_capacity(end - begin + 1);
    for index in begin..=end {
        let old = &before_spans[index];
        let new = &after_spans[index];
        let was = native_row(old);
        let now = native_row(new);
        ensure!(
            was != now,
            "Точная правка не изменила границы клипа V1 №{}",
            old.id
        );
        changes.push(PrecisionChange {
            id: old.id,
            before: was,
            after: now,
        });
    }

    // One whole original-source proof per affected ID on subsequent native
    // edits; conversion needs all originals, even those not moved in this edit.
    let mut proof_ids = vec![id];
    for (index, clip) in before.clips.iter().enumerate() {
        if index != selected && (first_conversion || (begin..=end).contains(&index)) {
            proof_ids.push(clip.id);
        }
    }
    Ok(Some(PrecisionPlan {
        timeline: candidate,
        proof_ids,
        changes,
    }))
}

fn change_native_trim(clip: &mut NativeClip, head: i128, tail: i128) -> Result<()> {
    let source_in = shift(clip.source_in, head)
        .with_context(|| format!("Недостаточно исходных кадров перед V1 №{}", clip.id))?;
    let source_out = shift(clip.source_out, tail).with_context(|| {
        format!(
            "Конец исходных кадров V1 №{} вне допустимого диапазона",
            clip.id
        )
    })?;
    ensure!(
        source_in < source_out,
        "Клип V1 №{} должен сохранить хотя бы один исходный кадр",
        clip.id
    );
    clip.source_in = source_in;
    clip.source_out = source_out;
    Ok(())
}

fn native_row(span: &NativeSpan) -> [u64; 4] {
    [span.start, span.end, span.source_in, span.source_out]
}

fn shift(value: u64, delta: i128) -> Option<u64> {
    u64::try_from(i128::from(value) + delta).ok()
}

fn programme_delta(index: usize, selected: usize, op: Operation, delta: i128) -> (i128, i128) {
    match op {
        Operation::RippleHead if index == selected => (0, -delta),
        Operation::RippleHead if index > selected => (-delta, -delta),
        Operation::RippleTail if index == selected => (0, delta),
        Operation::RippleTail if index > selected => (delta, delta),
        Operation::Slide if index + 1 == selected => (0, delta),
        Operation::Slide if index == selected => (delta, delta),
        Operation::Slide if index == selected + 1 => (delta, 0),
        Operation::Roll if index == selected => (0, delta),
        Operation::Roll if index == selected + 1 => (delta, 0),
        _ => (0, 0),
    }
}

/// A tiny or off-grid legacy span/gap may receive an extra render frame and
/// change all later joins. Require every programme edge, not every unrelated
/// source timestamp. Exact edges and the validated transition reserve mean
/// compositor's minimum length and gap padding cannot move these joins.
fn exact_programme(grid: Grid, clips: &[Clip], spans: &[VideoSpan]) -> Result<Vec<[u64; 2]>> {
    spans
        .iter()
        .map(|span| {
            let id = clips[span.index].id;
            let from = grid.ms_to_frames(span.start_ms).with_context(|| {
                format!(
            "Позиция V1 №{id} ({} мс) не на точной кадровой сетке; выровняйте границы всей V1",
            span.start_ms
        )
            })?;
            let to = grid.ms_to_frames(span.end_ms).with_context(|| {
                format!(
            "Конец V1 №{id} ({} мс) не на точной кадровой сетке; выровняйте границы всей V1",
            span.end_ms
        )
            })?;
            ensure!(from < to, "У клипа V1 №{id} нет целого кадра");
            Ok([from, to])
        })
        .collect()
}

fn frame_row(grid: Grid, programme: [u64; 2], clip: &Clip) -> Result<[u64; 4]> {
    let source_frame = |ms| {
        grid.ms_to_frames(ms).with_context(|| {
            format!(
                "Граница исходника V1 №{} ({ms} мс) не на точной кадровой сетке",
                clip.id
            )
        })
    };
    Ok([
        programme[0],
        programme[1],
        source_frame(clip.in_ms)?,
        source_frame(clip.out_ms)?,
    ])
}
