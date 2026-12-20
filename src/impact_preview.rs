//! Disposable A/B stills for the Impact review. Both frames come from the
//! normal program compositor, at the same project ordinal, with no authored
//! timeline mutation and no source/preview proxy replacement.

use crate::compose;
use crate::export_settings::{ExportSettings, VideoRate};
use crate::foundation::graph::{NodeId, PublishedField};
use crate::impact::{ImpactPulse, IMPACT_SAMPLE_RATE};
use crate::impact_catalog_draft::{
    catalog_peak_end_sample, catalog_program_frames, catalog_snapshot_digest, has_enabled_channel,
};
use crate::impact_render::{impact_chroma_changes, impact_flash_weight_at_frame};
use crate::impact_v2::{ImpactPresetFx, MAX_CHROMA_AMOUNT};
use crate::media::MediaTools;
use crate::media_source_witness::MediaSourceWitness;
use crate::motion_transition::{is_twin_mix_curve, review_pair, MotionTransition, ReviewPair};
use crate::native_v1::supports_native_rate;
use crate::timeline::Timeline;
use crate::transition_catalog_draft::TransitionCatalogDraft;
use crate::transition_hold::{self, HoldPlan, HoldWitness};
use anyhow::{ensure, Context, Result};
use same_file::Handle;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::SystemTime,
};

pub const MAX_IMPACT_REVIEW_MS: u64 = 30_000;
pub const MAX_IMPACT_REVIEW_ITEMS: usize = 40;
const MAX_EDGE: u32 = 480;
const REVIEW_BITRATE_KBPS: u32 = 1_200;
const MAX_REVIEW_FILE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug)]
pub struct ImpactAbFrame {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub frame: u64,
    pub before: Vec<u8>,
    pub after: Vec<u8>,
}

/// An exact authored-raster Impact X comparison and a short-lived source
/// proof. The editor must also recheck its live draft/project before Apply.
pub struct ImpactXAb {
    pub frame: ImpactAbFrame,
    witness: crate::impact_x_source::Witness,
}

impl ImpactXAb {
    pub fn revalidate(&self) -> Result<()> {
        self.witness.revalidate()
    }
}

/// A real stopped Program A/B pair and the physical original identities
/// that proved its outgoing hold. UI must still compare its exact live
/// project, revision, seam and draft before the separate Apply.
pub struct TransitionHoldAb {
    pub frame: ImpactAbFrame,
    plan: HoldPlan,
    witness: HoldWitness,
}

impl TransitionHoldAb {
    /// Metadata-only late verification of the same original pair.
    pub fn revalidate(&self) -> Result<()> {
        self.witness.revalidate()
    }

    pub fn donor_source_frame(&self) -> u64 {
        self.plan.donor
    }

    /// The two guard frames are excluded from this interval.
    pub fn affected_program_frames(&self) -> std::ops::Range<u64> {
        self.plan.start + 1..self.plan.start + self.plan.frames - 1
    }
}

/// Known bounds at which the editor may explicitly review a binding
/// without an A/B still. Invalid candidates, cancellation and I/O or
/// compositor failures are not this error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemporalImpactAbUnavailable {
    Duration,
    ItemCount,
    FrameRate,
    NoActiveFrame,
}

impl std::fmt::Display for TemporalImpactAbUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::Duration => "Сравнение A/B Impact поддерживает проекты до 30 секунд",
            Self::ItemCount => "Для сравнения A/B нужны V1 и не более 40 элементов проекта",
            Self::FrameRate => "Точный кадр A/B пока поддерживает проектные 24, 30, 60 и 120 FPS",
            Self::NoActiveFrame => {
                "Нет кадра, где видимый мазок пересекается с активной огибающей Impact"
            }
        };
        f.write_str(text)
    }
}

impl std::error::Error for TemporalImpactAbUnavailable {}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Сравнение Impact отменено");
    Ok(())
}

fn review_settings(t: &Timeline) -> Result<ExportSettings> {
    let duration = t.duration_ms();
    if !(1..=MAX_IMPACT_REVIEW_MS).contains(&duration) {
        return Err(TemporalImpactAbUnavailable::Duration.into());
    }
    let count = [
        t.base.clips.len(),
        t.audio.len(),
        t.overlays.len(),
        t.titles.len(),
        t.captions.len(),
        t.scene_clips.len(),
    ]
    .into_iter()
    .fold(0usize, usize::saturating_add);
    if t.base.clips.is_empty() || count > MAX_IMPACT_REVIEW_ITEMS {
        return Err(TemporalImpactAbUnavailable::ItemCount.into());
    }
    let mut settings = ExportSettings::from_timeline(t);
    if !supports_native_rate(settings.fps) {
        return Err(TemporalImpactAbUnavailable::FrameRate.into());
    }
    let (w, h) = review_extent(settings.width, settings.height)?;
    (settings.width, settings.height) = (w, h);
    settings.video_rate = VideoRate::TargetKbps(REVIEW_BITRATE_KBPS);
    settings.audio_kbps = 96;
    settings.validate()?;
    Ok(settings)
}

fn comparison_settings(t: &Timeline, peak_sample: u64) -> Result<(ExportSettings, u64)> {
    let settings = review_settings(t)?;
    ensure!(
        peak_sample < t.impact_canvas_end_sample(),
        "Точка A/B находится вне проекта"
    );
    let duration = t.duration_ms();

    // Integer nearest frame, never a seek rounded via milliseconds. Clamp
    // the tail to the last full timestamp seen by the exact poster reader.
    let full_frames = duration * u64::from(settings.fps) / 1000;
    ensure!(full_frames > 0, "Проект короче одного кадра A/B");
    let frame = ((peak_sample * u64::from(settings.fps) + u64::from(IMPACT_SAMPLE_RATE) / 2)
        / u64::from(IMPACT_SAMPLE_RATE))
    .min(full_frames - 1);
    Ok((settings, frame))
}

fn review_extent(w: u32, h: u32) -> Result<(u32, u32)> {
    ensure!(
        w >= 2 && h >= 2 && w % 2 == 0 && h % 2 == 0,
        "Некорректный холст сравнения Impact"
    );
    let den = u64::from(w.max(h).max(MAX_EDGE));
    let even = |n: u32| {
        let v = u64::from(n);
        (((v * u64::from(MAX_EDGE) + den) / (2 * den) * 2)
            .max(2)
            .min(v)) as u32
    };
    Ok((even(w), even(h)))
}

/// A/B data is two exact authored-clock stills from scaled, independently
/// encoded versions of the ordinary composition. The comparison does not
/// play audio; full preview after Apply and export retain unchanged clocks.
pub fn render_impact_ab(
    tools: &MediaTools,
    before: &Timeline,
    after: &Timeline,
    peak_sample: u64,
    cancel: &AtomicBool,
) -> Result<ImpactAbFrame> {
    check_cancel(cancel)?;
    let (settings, frame) = comparison_settings(before, peak_sample)?;
    let mut only_impact = before.clone();
    only_impact.set_impact_state(after.impact_pulses.clone(), after.impact_chroma.clone())?;
    ensure!(
        only_impact == *after && before != after,
        "Сравнение A/B допускает только изменения Impact"
    );
    render_ab_stills(tools, before, after, settings, frame, cancel)
}

/// Pure geometry and clock check; no original is read for a dormant
/// channel. Use the actual chosen raster to account for even-pixel rounding.
pub fn impact_x_has_visible_frames(timeline: &Timeline) -> Result<bool> {
    if timeline.impact_x_pulse().is_none() {
        return Ok(false);
    }
    let frames = compose::canonical_program_frames(timeline)?;
    Ok(compose::impact_x_plan(timeline, frames)?.is_some())
}

/// Review only the isolated X binding on the same physical Program frame
/// and the authored output raster. The proof stays with the comparison.
pub fn render_impact_x_ab(
    tools: &MediaTools,
    before: &Timeline,
    after: &Timeline,
    cancel: &AtomicBool,
) -> Result<ImpactXAb> {
    check_cancel(cancel)?;
    before.validate()?;
    after.validate()?;
    let mut candidate = before.clone();
    candidate.set_impact_x_displacement(after.impact_x_displacement)?;
    ensure!(
        before.impact_x_displacement != after.impact_x_displacement
            && impact_catalog_same_timeline(&candidate, after)?,
        "Сравнение допускает только изменение смещения X Impact"
    );
    let frames = compose::canonical_program_frames(before)?;
    ensure!(
        frames == compose::canonical_program_frames(after)?,
        "Границы Program изменились во время сравнения смещения X"
    );
    let (plan, scope) = if let Some(plan) = compose::impact_x_plan(after, frames)? {
        (plan, after)
    } else {
        ensure!(
            after.impact_x_displacement.is_none(),
            "Для этого значения нет физического двухпиксельного сдвига X на холсте"
        );
        (
            compose::impact_x_plan(before, frames)?
                .context("Нет физического сдвига X для сравнения")?,
            before,
        )
    };
    let witness = crate::impact_x_source::prove(tools, scope, frames, cancel)?;
    let mut settings = ExportSettings::from_timeline(before);
    settings.video_rate = VideoRate::TargetKbps(REVIEW_BITRATE_KBPS);
    settings.audio_kbps = 96;
    settings.validate()?;
    witness.revalidate()?;
    let frame = render_ab_stills(
        tools,
        before,
        after,
        settings,
        plan.strongest_frame(),
        cancel,
    )?;
    witness.revalidate()?;
    check_cancel(cancel)?;
    Ok(ImpactXAb { frame, witness })
}

/// Compare the real Program for a detached, one-marker catalogue draft.
/// Use a genuinely affected exact frame, not a still at the unshifted
/// marker for every channel. A valid audio-only draft returns no image.
/// Pixel equality can still happen under occlusion or on uniform material.
pub fn render_impact_catalog_ab(
    tools: &MediaTools,
    before: &Timeline,
    after: &Timeline,
    pulse_id: u64,
    cancel: &AtomicBool,
) -> Result<Option<ImpactAbFrame>> {
    check_cancel(cancel)?;
    let Some((candidate, settings, frame)) = catalog_comparison(before, after, pulse_id, cancel)?
    else {
        return Ok(None);
    };
    render_ab_stills(tools, before, &candidate, settings, frame, cancel).map(Some)
}

fn catalog_comparison(
    before: &Timeline,
    after: &Timeline,
    pulse_id: u64,
    cancel: &AtomicBool,
) -> Result<Option<(Timeline, ExportSettings, u64)>> {
    check_cancel(cancel)?;
    let settings = review_settings(before)?;
    before.validate()?;
    let frames = catalog_program_frames(before)?;
    let end_sample = catalog_peak_end_sample(before)?;
    // Bound the owned comparison snapshot before cloning it.
    catalog_snapshot_digest(before)?;
    ensure!(
        after.impact_pulses.len() == before.impact_pulses.len() + 1
            && before.impact_pulses.iter().all(|old| old.id != pulse_id),
        "Сравнение каталога Impact допускает только один новый маркер"
    );
    let pulse = *after
        .impact_pulses
        .iter()
        .find(|pulse| pulse.id == pulse_id)
        .context("В черновике нет нового маркера каталога Impact")?;
    pulse.validate()?;
    ensure!(
        pulse.peak_sample < end_sample,
        "Точка каталога Impact находится за пределами активной программы"
    );
    ensure!(
        before
            .impact_pulses
            .iter()
            .all(|old| old.peak_sample != pulse.peak_sample),
        "В этой точке уже есть маркер Impact"
    );
    let mut candidate = before.clone();
    let mut pulses = before.impact_pulses.clone();
    pulses.push(pulse);
    let chroma = after.impact_chroma.get(&pulse_id).copied();
    let mut bindings = before.impact_chroma.clone();
    if let Some(chroma) = chroma {
        bindings.insert(pulse_id, chroma);
    }
    candidate.set_impact_state(pulses, bindings)?;
    ensure!(
        impact_catalog_same_timeline(&candidate, after)?,
        "Сравнение каталога Impact не допускает других изменений проекта"
    );
    candidate.validate()?;
    check_cancel(cancel)?;
    ensure!(
        has_enabled_channel(ImpactPresetFx {
            shape: pulse.preset(),
            chroma
        }),
        "В рецепте каталога Impact нет активных каналов"
    );
    if pulse.flash == 0.0 && chroma.is_none() {
        return Ok(None); // a legal duck-only draft; no media I/O
    }

    let frame = catalog_visual_frame(before, &candidate, pulse, frames, cancel)?
        .context("У нового маркера Impact нет видимого действия ни на одном кадре программы")?;
    Ok(Some((candidate, settings, frame)))
}

/// Determine whether the added marker changes the actual maximum flash
/// or signed integer Chroma. Existing pulses can mask the new one. Compare
/// the strongest relative channel differences; a tie takes the earlier
/// Programme ordinal. The last emitted frame, not an exclusive tail, may win.
fn catalog_visual_frame(
    before: &Timeline,
    candidate: &Timeline,
    pulse: ImpactPulse,
    frames: u64,
    cancel: &AtomicBool,
) -> Result<Option<u64>> {
    let fps = before.base.fps;
    let old_flash = before.active_impact_pulses();
    let old_chroma = impact_chroma_changes(&before.active_impact_chroma(), fps, frames);
    let new_chroma = impact_chroma_changes(&candidate.active_impact_chroma(), fps, frames);
    let mut old_chroma = old_chroma.into_iter().peekable();
    let mut new_chroma = new_chroma.into_iter().peekable();
    let mut old_shift = 0i32;
    let mut new_shift = 0i32;
    let mut best = None;
    let mut highest = 0.0f64;
    for frame in 0..frames {
        if frame % 64 == 0 {
            check_cancel(cancel)?;
        }
        while let Some((_, shift)) = old_chroma.next_if(|(n, _)| *n <= frame) {
            old_shift = shift;
        }
        while let Some((_, shift)) = new_chroma.next_if(|(n, _)| *n <= frame) {
            new_shift = shift;
        }
        // Catalogue drafts never author Flash offsets. Current manual
        // offsets remain in the candidate and can mask the new Flash.
        let new_flash = impact_flash_weight_at_frame(&pulse, None, fps, frame);
        let previous = if new_flash > 0.0 {
            old_flash
                .iter()
                .map(|p| {
                    impact_flash_weight_at_frame(
                        p,
                        before.impact_flash_offsets.get(&p.id).copied(),
                        fps,
                        frame,
                    )
                })
                .fold(0.0, f64::max)
        } else {
            0.0
        };
        let delta_flash = (new_flash - previous).max(0.0);
        let delta_shift = f64::from(new_shift.abs_diff(old_shift)) / f64::from(MAX_CHROMA_AMOUNT);
        let strength = delta_flash.max(delta_shift);
        if strength > highest {
            highest = strength;
            best = Some(frame);
        }
    }
    Ok(best)
}

/// Typed comparison plus bounded serialization without retaining a second
/// project (e.g. protects the sign bit of an untouched zero-valued field).
fn impact_catalog_same_timeline(a: &Timeline, b: &Timeline) -> Result<bool> {
    Ok(a == b && catalog_snapshot_digest(a)? == catalog_snapshot_digest(b)?)
}

/// Compare the ordinary programme with a candidate change to just one
/// measured Graph seam. No changes to the installed preset, clip
/// geometry/placement, SoundPlan or source paths are permitted here.
pub fn render_motion_transition_ab(
    tools: &MediaTools,
    before: &Timeline,
    after: &Timeline,
    after_id: u64,
    cancel: &AtomicBool,
) -> Result<ImpactAbFrame> {
    check_cancel(cancel)?;
    let motion = after
        .motion_transition(after_id)
        .context("Нет черновика Twin Drift на выбранном стыке")?;
    let mut only_motion = before.clone();
    only_motion.set_motion_transition(after_id, Some(motion.clone()))?;
    ensure!(
        only_motion == *after && before != after,
        "Сравнение Twin Drift допускает изменение только одного выбранного стыка"
    );
    let pair = review_pair(after, after_id)?;
    ensure!(
        motion.matches_timeline(after, after_id) && motion.sources_match(&pair),
        "Стык Twin Drift или исходное медиа изменились; нужен новый анализ"
    );
    let (start, overlap) = compose::motion_transition_overlap_frames(after, after_id)
        .context("Стык Twin Drift не виден на шкале программы")?;
    // With default phase zero the midpoint is exactly neutral, even
    // for a strongly measured transfer. Use a real first-quarter frame
    // from the shared overlap to avoid a falsely identical review.
    let offset = (overlap + 2) / 4;
    let frame = start
        .checked_add(offset)
        .context("Переполнение номера кадра сравнения Twin Drift")?;
    let rate = u64::from(IMPACT_SAMPLE_RATE);
    let fps = u64::from(after.base.fps);
    let sample = frame
        .checked_mul(rate)
        .context("Переполнение времени кадра Twin Drift")?
        / fps;
    let (settings, checked_frame) = comparison_settings(before, sample)?;
    ensure!(
        frame == checked_frame,
        "Кадр сравнения Twin Drift за пределами программы"
    );
    if after
        .transition_graph(after_id)
        .is_some_and(is_twin_mix_curve)
        && twin_mix_drift_reviewable(motion, overlap, after, &settings, cancel)?
    {
        ensure!(
            impact_catalog_same_timeline(&only_motion, after)?,
            "Сравнение Twin Drift с кривой Mix допускает только одну точную привязку"
        );
        let review = TwinMixReview::hold(motion, pair, cancel)?;
        return review.render_stills(
            tools,
            before,
            &only_motion,
            settings,
            frame,
            StillReviewKind::TwinMix {
                seam: after_id,
                both_sides: false,
            },
            cancel,
        );
    }
    let result = render_ab_stills(tools, before, after, settings, frame, cancel)?;
    ensure!(
        motion.sources_match(&pair),
        "Исходное медиа Twin Drift изменилось во время сравнения"
    );
    Ok(result)
}

/// Compare the existing programme with a candidate change to one saved
/// Temporal Brush–Impact association. Strength, style, pulse timing, media
/// and other associations stay untouched. Use a genuine project ordinal
/// from the shared brush prepass. Clearing (or switching to a dormant
/// envelope) can use the previous positive overlap for comparison.
///
/// Both frames use the normal compositor at the existing review extent.
/// The same strongest sample can legitimately look identical: for example
/// full gain on a plateau, a matching donor, or occlusion by a later layer.
pub fn render_temporal_impact_ab(
    tools: &MediaTools,
    before: &Timeline,
    after: &Timeline,
    clip_id: u64,
    stroke_id: u64,
    cancel: &AtomicBool,
) -> Result<ImpactAbFrame> {
    check_cancel(cancel)?;
    let (candidate, settings, frame) =
        temporal_impact_comparison(before, after, clip_id, stroke_id)?;
    render_ab_stills(tools, before, &candidate, settings, frame, cancel)
}

fn temporal_impact_comparison(
    before: &Timeline,
    after: &Timeline,
    clip_id: u64,
    stroke_id: u64,
) -> Result<(Timeline, ExportSettings, u64)> {
    let settings = review_settings(before)?;
    let new_binding = after.temporal_impact(clip_id, stroke_id);
    ensure!(
        new_binding != before.temporal_impact(clip_id, stroke_id),
        "Нет изменения выбранной привязки Temporal Brush к Impact"
    );
    before.validate()?;
    let mut candidate = before.clone();
    candidate.set_temporal_impact(clip_id, stroke_id, new_binding)?;
    ensure!(
        candidate == *after,
        "Сравнение допускает изменение только одной выбранной привязки Temporal Brush к Impact"
    );
    candidate.validate()?;
    let frame = compose::temporal_impact_review_frame(&candidate, clip_id, stroke_id)
        .or_else(|| compose::temporal_impact_review_frame(before, clip_id, stroke_id))
        .ok_or(TemporalImpactAbUnavailable::NoActiveFrame)?;
    // Never render an externally supplied value for an unedited group.
    Ok((candidate, settings, frame))
}

/// Review the ordinary saved Dissolve/static Graph against a detached
/// catalogue replacement. Use the same real interior Programme ordinal on
/// both sides; uniform footage can legitimately yield equal pixels.
pub fn render_transition_catalog_ab(
    tools: &MediaTools,
    before: &Timeline,
    draft: &TransitionCatalogDraft,
    cancel: &AtomicBool,
) -> Result<ImpactAbFrame> {
    check_cancel(cancel)?;
    let settings = review_settings(before)?;
    let candidate = draft.candidate(before)?;
    let seam = draft.seam();
    let (start, overlap) = compose::catalog_transition_overlap_frames(before, seam)
        .context("У текущего стыка каталога нет видимого перекрытия Program")?;
    let program_frames = compose::canonical_program_frames(before)?;
    ensure!(
        overlap >= 2
            && compose::catalog_transition_overlap_frames(&candidate, seam)
                == Some((start, overlap))
            && before.video_spans() == candidate.video_spans()
            && before.duration_ms() == candidate.duration_ms()
            && program_frames == compose::canonical_program_frames(&candidate)?,
        "Изменились кадровые границы стыка каталога Transition Lab"
    );

    // Nearest one-third frame, never a millisecond seek or either
    // exclusive end. A two-frame overlap reviews its second real frame.
    let near_third = overlap / 3 + u64::from(overlap % 3 == 2);
    let frame = start
        .checked_add(near_third.clamp(1, overlap - 1))
        .context("Переполнение номера кадра каталога Transition Lab")?;
    ensure!(frame < program_frames, "Кадр сравнения вне программы");
    check_cancel(cancel)?;
    render_ab_stills(tools, before, &candidate, settings, frame, cancel)
        .context("Не удалось сравнить черновик каталога Transition Lab")
}

/// Compare an isolated add/change/clear of the masked first outgoing
/// physical A frame. The candidate must preserve the installed baseline
/// Graph/seam and the complete rest of the saved timeline. Both stills
/// come from the normal compositor at a real *interior* Program ordinal.
pub fn render_transition_hold_ab(
    tools: &MediaTools,
    before: &Timeline,
    after: &Timeline,
    after_id: u64,
    cancel: &AtomicBool,
) -> Result<TransitionHoldAb> {
    check_cancel(cancel)?;
    let (candidate, settings, plan, frame) = transition_hold_comparison(before, after, after_id)?;
    let scope = if candidate
        .transition_graph(after_id)
        .is_some_and(|p| p.outgoing_hold.is_some())
    {
        &candidate
    } else {
        before // Clear reviews the previously active physical plate.
    };
    let witness = transition_hold::prove_sources(tools, scope, &plan, cancel)?;
    witness.revalidate()?;
    let frame = render_ab_stills(tools, before, &candidate, settings, frame, cancel)
        .context("Не удалось сравнить стоп-кадр A через обычный рендер Program")?;
    witness.revalidate()?;
    check_cancel(cancel)?;
    Ok(TransitionHoldAb {
        frame,
        plan,
        witness,
    })
}

fn transition_hold_comparison(
    before: &Timeline,
    after: &Timeline,
    after_id: u64,
) -> Result<(Timeline, ExportSettings, HoldPlan, u64)> {
    let settings = review_settings(before)?;
    before.validate()?;
    let installed = before
        .transition_graph(after_id)
        .context("Сначала установите обычный Graph на выбранный стык")?;
    let proposed = after
        .transition_graph(after_id)
        .context("В черновике не найден выбранный стык Graph")?;
    ensure!(
        installed.outgoing_hold != proposed.outgoing_hold,
        "Стоп-кадр A на выбранном стыке не изменился"
    );
    let duration = before
        .transitions
        .iter()
        .find(|t| t.after_id == after_id)
        .context("У выбранного Graph нет сохранённой длительности стыка")?
        .duration_ms;
    // Bound the snapshot before taking an owned copy, then use the same
    // isolated model transaction as Apply. Comparing its digest also
    // checks raw distinctions like a surviving signed zero elsewhere.
    catalog_snapshot_digest(before)?;
    let mut preset = installed.clone();
    preset.set_outgoing_hold(proposed.outgoing_hold)?;
    let mut candidate = before.clone();
    candidate.set_transition_graph(after_id, duration, preset)?;
    ensure!(
        impact_catalog_same_timeline(&candidate, after)?,
        "Сравнение допускает только изменение маски стоп-кадра A выбранного стыка"
    );
    let new_plan = transition_hold::plan(&candidate)?;
    let old_plan = transition_hold::plan(before)?;
    for actual in [old_plan, new_plan].into_iter().flatten() {
        ensure!(
            actual.after_id == after_id,
            "Маска относится к другому стыку Graph"
        );
        // The review raster may differ from the authored one. Do not
        // claim a preview for a rectangle that vanishes on this grid.
        actual
            .rect
            .pixel_bounds(settings.width, settings.height)
            .context("На растре A/B слишком маленькая маска стоп-кадра A")?;
    }
    let plan = new_plan
        .or(old_plan)
        .context("Нет точного стыка стоп-кадра A")?;
    let program_frames = compose::canonical_program_frames(before)?;
    ensure!(
        compose::motion_transition_overlap_frames(before, after_id)
            == Some((plan.start, plan.frames))
            && compose::motion_transition_overlap_frames(&candidate, after_id)
                == Some((plan.start, plan.frames))
            && compose::canonical_program_frames(&candidate)? == program_frames
            && before.video_spans() == candidate.video_spans()
            && before.duration_ms() == candidate.duration_ms(),
        "Изменились физические границы выбранного стыка Graph"
    );
    let frame = plan
        .start
        .checked_add(plan.frames / 2)
        .context("Переполнение номера кадра сравнения стоп-кадра A")?;
    ensure!(frame < program_frames, "Кадр стоп-кадра A вне программы");
    Ok((candidate, settings, plan, frame))
}

/// Compare one saved Transition Lab scalar against a draft. Both stills
/// use the exact same programme ordinal from the renderer's actual overlap,
/// rather than a millisecond seek or a generated graph preview. Equal output
/// is legitimate at this ordinal (e.g. an inactive parameter, matching A/B
/// sources, or an opaque layer above the seam).
pub fn render_transition_parameter_ab(
    tools: &MediaTools,
    before: &Timeline,
    after: &Timeline,
    seam: u64,
    node: NodeId,
    field: PublishedField,
    cancel: &AtomicBool,
) -> Result<ImpactAbFrame> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Сравнение параметра Transition Lab отменено"
    );
    let (candidate, settings, frame) =
        transition_parameter_comparison(before, after, seam, node, field)?;
    render_ab_stills(tools, before, &candidate, settings, frame, cancel)
        .context("Не удалось сравнить параметр Transition Lab")
}

fn transition_parameter_comparison(
    before: &Timeline,
    after: &Timeline,
    seam: u64,
    node: NodeId,
    field: PublishedField,
) -> Result<(Timeline, ExportSettings, u64)> {
    let settings = review_settings(before)?;
    before.validate()?;
    let installed = before
        .transition_graph(seam)
        .context("Сначала установите граф Transition Lab на выбранный стык")?;
    let saved_value = installed
        .published_value(node, field)
        .context("Нет сохранённого опубликованного параметра на выбранном стыке")?;
    let new_value = after
        .transition_graph(seam)
        .and_then(|preset| preset.published_value(node, field))
        .context("В черновике нет выбранного опубликованного параметра")?;
    ensure!(
        saved_value != new_value,
        "Числовое значение выбранного параметра не изменилось"
    );
    let duration_ms = before
        .transitions
        .iter()
        .find(|t| t.after_id == seam)
        .context("У графа нет сохранённой длительности стыка")?
        .duration_ms;
    let mut preset = installed.clone();
    preset.set_published_value(node, field, new_value)?;

    // Reconstruct through the same model transaction as Apply, so a draft
    // cannot alter publication labels/slots, sources, the audio plan or
    // any other node. Render only the reconstructed timeline.
    let mut candidate = before.clone();
    candidate.set_transition_graph(seam, duration_ms, preset)?;
    ensure!(
        candidate == *after,
        "Сравнение A/B допускает изменение только одного числового значения выбранного стыка"
    );
    let (start, overlap) = compose::motion_transition_overlap_frames(before, seam)
        .context("Стык не образует видимого перекрытия на шкале программы")?;
    ensure!(
        compose::motion_transition_overlap_frames(&candidate, seam) == Some((start, overlap))
            && candidate.video_spans() == before.video_spans()
            && candidate.duration_ms() == before.duration_ms(),
        "Изменились границы стыка Transition Lab"
    );

    // Use an interior sample close to 1/3, away from the guaranteed A
    // endpoint. A one-frame seam has no interior: its real ordinal is A.
    let near_third = overlap / 3 + u64::from(overlap % 3 == 2);
    let offset = if overlap == 1 {
        0
    } else {
        near_third.clamp(1, overlap - 1)
    };
    let frame = start
        .checked_add(offset)
        .context("Переполнение номера кадра сравнения Transition Lab")?;
    Ok((candidate, settings, frame))
}

/// Review a change to one already-published, eligible curve (Reveal
/// Feather or direct A/B Mix). Both stills use one exact actual programme
/// ordinal. At 1000 the virtual endpoint is shown at the last visible
/// overlap frame; an active one-frame curve can show only clean A.
pub fn render_transition_curve_ab(
    tools: &MediaTools,
    before: &Timeline,
    after: &Timeline,
    seam: u64,
    node: NodeId,
    field: PublishedField,
    at_permille: u16,
    cancel: &AtomicBool,
) -> Result<ImpactAbFrame> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Сравнение анимации Transition Lab отменено"
    );
    let (candidate, settings, frame) =
        transition_curve_comparison(before, after, seam, node, field, at_permille)?;
    let Some(review) = TwinMixReview::capture(before, &candidate, seam, &settings, cancel)? else {
        return render_ab_stills(tools, before, &candidate, settings, frame, cancel)
            .context("Не удалось сравнить анимацию Transition Lab");
    };
    review.render_stills(
        tools,
        before,
        &candidate,
        settings,
        frame,
        StillReviewKind::TwinMix {
            seam,
            both_sides: true,
        },
        cancel,
    )
}

/// A scaled review must not silently add or remove the authored Twin map.
/// Compare the compositor's geometric activity gate at both rasters; this
/// is not a promise of identical pixel displacements after downscaling.
fn twin_mix_drift_reviewable(
    motion: &MotionTransition,
    overlap: u64,
    cut: &Timeline,
    settings: &ExportSettings,
    cancel: &AtomicBool,
) -> Result<bool> {
    check_cancel(cancel)?;
    let authored = compose::motion_transition_has_drift_at_raster(
        motion,
        overlap,
        cut.base.width,
        cut.base.height,
    );
    let preview = compose::motion_transition_has_drift_at_raster(
        motion,
        overlap,
        settings.width,
        settings.height,
    );
    ensure!(
        authored == preview,
        "Уменьшенный растр A/B меняет активность Twin Drift относительно Program. Сравнение Mix отменено."
    );
    Ok(authored)
}

/// The saved measurement's portable sampled stamps and real file identity
/// do different jobs. Match the first before and after the bakes, and hold
/// the latter across both programs, so even a same-byte replacement fails
/// an in-flight review. Other A/B sources retain the old generic seals.
struct TwinMixReview<'a> {
    motion: &'a MotionTransition,
    pair: ReviewPair<'a>,
    originals: [MediaSourceWitness; 2],
}

impl<'a> TwinMixReview<'a> {
    fn capture(
        before: &'a Timeline,
        after: &Timeline,
        seam: u64,
        settings: &ExportSettings,
        cancel: &AtomicBool,
    ) -> Result<Option<Self>> {
        let Some(motion) = before.motion_transition(seam) else {
            return Ok(None);
        };
        let is_mix = |t: &Timeline| t.transition_graph(seam).is_some_and(is_twin_mix_curve);
        if motion.strength == 0.0 || !(is_mix(before) || is_mix(after)) {
            return Ok(None);
        }
        check_cancel(cancel)?;
        motion.validate()?;
        let (_, overlap) = compose::motion_transition_overlap_frames(before, seam)
            .context("Кривая Mix с Twin Drift требует действующего стыка Graph")?;
        if !twin_mix_drift_reviewable(motion, overlap, before, settings, cancel)? {
            return Ok(None);
        }
        ensure!(
            after.motion_transition(seam) == Some(motion)
                && motion.matches_timeline(before, seam)
                && motion.matches_timeline(after, seam),
            "Для сравнения кривой Mix нужен тот же действующий Twin Drift; повторите анализ стыка"
        );
        let pair = review_pair(before, seam)?;
        let draft_pair = review_pair(after, seam)?;
        let paths = [&pair.a.media.path, &pair.b.media.path];
        ensure!(
            paths[0].as_os_str() == draft_pair.a.media.path.as_os_str()
                && paths[1].as_os_str() == draft_pair.b.media.path.as_os_str(),
            "В сравнении кривой Mix изменились пути исходников Twin Drift"
        );
        Ok(Some(Self::hold(motion, pair, cancel)?))
    }

    fn hold(
        motion: &'a MotionTransition,
        pair: ReviewPair<'a>,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        let capture = |path: &Path| -> Result<MediaSourceWitness> {
            check_cancel(cancel)?;
            MediaSourceWitness::capture(path)
                .context("Для сравнения кривой Mix нужен тот же локальный исходник Twin Drift")
        };
        let review = Self {
            motion,
            originals: [capture(&pair.a.media.path)?, capture(&pair.b.media.path)?],
            pair,
        };
        review.check_stamps(cancel)?;
        Ok(review)
    }

    fn render_stills(
        &self,
        tools: &MediaTools,
        before: &Timeline,
        after: &Timeline,
        settings: ExportSettings,
        frame: u64,
        kind: StillReviewKind,
        cancel: &AtomicBool,
    ) -> Result<ImpactAbFrame> {
        let frames = compose::canonical_program_frames(before)?;
        ensure!(
            frame < frames && compose::canonical_program_frames(after)? == frames,
            "Сравнение Mix с Twin Drift изменило кадровые границы Program"
        );
        let revalidate = || self.revalidate(cancel);
        let result = render_ab_stills_with_clock_for(
            tools,
            before,
            after,
            settings,
            frame,
            Some((
                frames,
                &revalidate,
                "Сравнение Mix с Twin Drift изменило число кадров Program",
            )),
            cancel,
            kind,
        )
        .context("Не удалось сравнить кривую Mix с Twin Drift")?;
        self.check_stamps(cancel)?;
        Ok(result)
    }

    fn revalidate(&self, cancel: &AtomicBool) -> Result<()> {
        check_cancel(cancel)?;
        for (original, clip) in self.originals.iter().zip([self.pair.a, self.pair.b]) {
            original.revalidate_at(&clip.media.path).context(
                "Исходник Twin Drift изменился во время сравнения кривой Mix; повторите анализ",
            )?;
            check_cancel(cancel)?;
        }
        Ok(())
    }

    fn check_stamps(&self, cancel: &AtomicBool) -> Result<()> {
        self.revalidate(cancel)?;
        ensure!(
            self.motion.sources_match(&self.pair),
            "Исходник не совпадает с сохранённым анализом Twin Drift; повторите анализ стыка"
        );
        self.revalidate(cancel)
    }
}

fn transition_curve_comparison(
    before: &Timeline,
    after: &Timeline,
    seam: u64,
    node: NodeId,
    field: PublishedField,
    at_permille: u16,
) -> Result<(Timeline, ExportSettings, u64)> {
    ensure!(
        at_permille <= 1_000,
        "Позиция сравнения анимации должна быть в пределах 0–1000"
    );
    let settings = review_settings(before)?;
    before.validate()?;
    let installed = before
        .transition_graph(seam)
        .context("Сначала установите граф Transition Lab на выбранный стык")?;
    let draft = after
        .transition_graph(seam)
        .context("В черновике нет графа выбранного стыка")?;
    ensure!(
        installed.published_value(node, field).is_some()
            && draft.published_value(node, field).is_some(),
        "На выбранном стыке нужен сохранённый опубликованный параметр"
    );
    let old = installed.animation.as_ref();
    let new = draft.animation.as_ref();
    ensure!(
        old.into_iter()
            .chain(new)
            .all(|curve| curve.node == node && curve.field == field),
        "В этом графе анимируется другой параметр"
    );
    ensure!(old != new, "Кривая выбранного параметра не изменилась");

    let duration_ms = before
        .transitions
        .iter()
        .find(|t| t.after_id == seam)
        .context("У графа нет сохранённой длительности стыка")?
        .duration_ms;
    let mut preset = installed.clone();
    preset.set_published_animation(node, field, new.map(|curve| curve.keys.clone()))?;
    let mut candidate = before.clone();
    candidate.set_transition_graph(seam, duration_ms, preset)?;
    let paired_mix = before.motion_transition(seam).is_some()
        && (is_twin_mix_curve(installed) || is_twin_mix_curve(draft));
    ensure!(
        if paired_mix {
            impact_catalog_same_timeline(&candidate, after)?
        } else {
            candidate == *after
        },
        "Сравнение A/B допускает изменение только одной кривой выбранного стыка"
    );

    let (start, overlap) = compose::motion_transition_overlap_frames(before, seam)
        .context("Стык не образует видимого перекрытия на шкале программы")?;
    ensure!(
        compose::motion_transition_overlap_frames(&candidate, seam) == Some((start, overlap))
            && candidate.video_spans() == before.video_spans()
            && candidate.duration_ms() == before.duration_ms(),
        "Изменились границы стыка Transition Lab"
    );
    // Half-up in the exact rational programme clock, not rounded
    // milliseconds. The model endpoint 1000 is not an extra seam frame.
    let nearest = (u128::from(at_permille) * u128::from(overlap) + 500) / 1000;
    let offset = nearest.min(u128::from(overlap - 1)) as u64;
    let frame = start
        .checked_add(offset)
        .context("Переполнение номера кадра сравнения Transition Lab")?;
    Ok((candidate, settings, frame))
}

fn render_ab_stills(
    tools: &MediaTools,
    before: &Timeline,
    after: &Timeline,
    settings: ExportSettings,
    frame: u64,
    cancel: &AtomicBool,
) -> Result<ImpactAbFrame> {
    render_ab_stills_with_clock(tools, before, after, settings, frame, None, cancel)
}

/// Only the checked sibling-source path supplies an exact expected
/// frame count and a retained whole-file guard. Ordinary authoring and
/// other review callers keep their original render/preview route.
pub(crate) fn render_impact_x_sibling_stills(
    tools: &MediaTools,
    before: &Timeline,
    after: &Timeline,
    frame: u64,
    frames: u64,
    cancel: &AtomicBool,
    sources_still_current: impl Fn() -> Result<()>,
) -> Result<ImpactAbFrame> {
    ensure!(
        frame < frames,
        "Кадр сравнения смещения X выходит за границы Program"
    );
    let mut settings = ExportSettings::from_timeline(before);
    settings.video_rate = VideoRate::TargetKbps(REVIEW_BITRATE_KBPS);
    settings.audio_kbps = 96;
    settings.validate()?;
    render_ab_stills_with_clock(
        tools,
        before,
        after,
        settings,
        frame,
        Some((
            frames,
            &sources_still_current,
            "Запечённое сравнение смещения X изменило физическое число кадров",
        )),
        cancel,
    )
}

/// Original versus stabilized stock Program, both physically addressed in
/// the exact authored bake. Scope and file ownership belong to the caller.
pub(crate) fn render_stabilize_stills(
    tools: &MediaTools,
    original: &Timeline,
    stabilized: &Timeline,
    frame: u64,
    frames: u64,
    cancel: &AtomicBool,
    sources_still_current: impl Fn() -> Result<()>,
) -> Result<ImpactAbFrame> {
    ensure!(
        frame < frames,
        "Кадр сравнения стабилизации выходит за границы Program"
    );
    let mut settings = ExportSettings::from_timeline(original);
    settings.video_rate = VideoRate::TargetKbps(REVIEW_BITRATE_KBPS);
    settings.audio_kbps = 96;
    settings.validate()?;
    render_ab_stills_with_clock(
        tools,
        original,
        stabilized,
        settings,
        frame,
        Some((
            frames,
            &sources_still_current,
            "Сравнение стабилизации изменило физическое число кадров",
        )),
        cancel,
    )
}

/// Show the installed and detached topology on the same physical Program
/// picture through the ordinary configured export route. The caller owns
/// the exact V1 edit, selected overlap and the two live source witnesses.
pub(crate) fn render_graph_topology_stills(
    tools: &MediaTools,
    before: &Timeline,
    after: &Timeline,
    frame: u64,
    frames: u64,
    cancel: &AtomicBool,
    sources_still_current: impl Fn() -> Result<()>,
) -> Result<ImpactAbFrame> {
    let settings = ExportSettings::from_timeline(before);
    settings.validate()?;
    ensure!(
        matches!(settings.fps, 24 | 60 | 120)
            && (80..=640).contains(&settings.width)
            && (80..=360).contains(&settings.height)
            && (1..=12_000).contains(&before.duration_ms())
            && before.duration_ms() == after.duration_ms()
            && settings == ExportSettings::from_timeline(after)
            && frame < frames
            && compose::canonical_program_frames(before)? == frames
            && compose::canonical_program_frames(after)? == frames,
        "Кадр сравнения графа не совпал с точной шкалой или растром Program"
    );
    // No target-rate proxy or synthetic canvas copy: these are the same
    // authored geometry/clock and stock CRF 17 / AAC 192 as export.
    render_ab_stills_with_clock(
        tools,
        before,
        after,
        settings,
        frame,
        Some((
            frames,
            &sources_still_current,
            "Сравнение графа изменило физическое число кадров",
        )),
        cancel,
    )
    .context("Не удалось сравнить исходный и новый граф в штатном Program")
}

/// Compare a pair of saved snapshots already qualified by the Branches
/// workflow. The callback owns the exact project, branch and common source
/// identity checks; the same configured compositor supplies both stills.
pub(crate) fn render_branch_visual_stills(
    tools: &MediaTools,
    before: &Timeline,
    after: &Timeline,
    frame: u64,
    frames: u64,
    cancel: &AtomicBool,
    still_current: impl Fn() -> Result<()>,
) -> Result<ImpactAbFrame> {
    let settings = ExportSettings::from_timeline(before);
    settings.validate()?;
    ensure!(
        matches!(settings.fps, 24 | 60 | 120)
            && (80..=640).contains(&settings.width)
            && (80..=360).contains(&settings.height)
            && settings.width % 2 == 0
            && settings.height % 2 == 0
            && (1..=6_000).contains(&before.duration_ms())
            && before.duration_ms() == after.duration_ms()
            && settings == ExportSettings::from_timeline(after)
            && frame < frames
            && compose::canonical_program_frames(before)? == frames
            && compose::canonical_program_frames(after)? == frames,
        "Кадр двух ревизий требует общий точный Program и одинаковый исходный растр"
    );
    render_ab_stills_with_clock_for(
        tools,
        before,
        after,
        settings,
        frame,
        Some((
            frames,
            &still_current,
            "При сравнении ревизий изменилось физическое число кадров Program",
        )),
        cancel,
        StillReviewKind::Branches,
    )
}

#[derive(Clone, Copy)]
enum StillReviewKind {
    Legacy,
    Branches,
    TwinMix { seam: u64, both_sides: bool },
}

impl StillReviewKind {
    fn text<'a>(self, legacy: &'a str, branches: &'a str) -> &'a str {
        match self {
            Self::Legacy | Self::TwinMix { .. } => legacy,
            Self::Branches => branches,
        }
    }
}

fn render_ab_stills_with_clock(
    tools: &MediaTools,
    before: &Timeline,
    after: &Timeline,
    settings: ExportSettings,
    frame: u64,
    exact: Option<(u64, &dyn Fn() -> Result<()>, &str)>,
    cancel: &AtomicBool,
) -> Result<ImpactAbFrame> {
    render_ab_stills_with_clock_for(
        tools,
        before,
        after,
        settings,
        frame,
        exact,
        cancel,
        StillReviewKind::Legacy,
    )
}

fn render_ab_stills_with_clock_for(
    tools: &MediaTools,
    before: &Timeline,
    after: &Timeline,
    settings: ExportSettings,
    frame: u64,
    exact: Option<(u64, &dyn Fn() -> Result<()>, &str)>,
    cancel: &AtomicBool,
    kind: StillReviewKind,
) -> Result<ImpactAbFrame> {
    let revalidate = || match exact {
        Some((_, check, _)) => check(),
        None => Ok(()),
    };
    revalidate()?;
    let sources = match kind {
        StillReviewKind::Legacy | StillReviewKind::TwinMix { .. } => {
            Some(source_seals(before, cancel)?)
        }
        // Branch Visual has already proved both snapshots use exactly the
        // same held original and rechecks it in the exact callback.
        StillReviewKind::Branches => None,
    };
    let mut builder = tempfile::Builder::new();
    builder.prefix(kind.text("kadrs-impact-ab-", "kadrs-branches-ab-"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let dir = builder.tempdir().context(kind.text(
        "Cannot reserve Impact review directory",
        "Не удалось создать временную папку сравнения ревизий",
    ))?;
    let render_still = |source: &Timeline, name: &str, first: bool| -> Result<Vec<u8>> {
        check_cancel(cancel)?;
        revalidate()?;
        let file = dir.path().join(name);
        let render_error = kind.text(
            "Cannot render an Impact A/B still through the ordinary compositor",
            "Не удалось отрисовать ревизию штатным способом",
        );
        match kind {
            StillReviewKind::TwinMix { seam, both_sides } if both_sides || !first => {
                compose::render_twin_review_cancelable(
                    tools, source, &file, &settings, seam, cancel,
                )
            }
            _ => compose::render_with_settings_cancelable(
                tools,
                source,
                &file,
                &settings,
                cancel,
                |_| {},
            ),
        }
        .context(render_error)?;
        check_cancel(cancel)?;
        revalidate()?;
        let size = fs::symlink_metadata(&file)?;
        ensure!(
            size.is_file() && (1..=MAX_REVIEW_FILE_BYTES).contains(&size.len()),
            "{}",
            kind.text(
                "Временный файл сравнения Impact превышает 8 МиБ",
                "Временный MP4 сравнения ревизий должен быть непустым и не больше 8 МиБ",
            )
        );
        let rgba = if let Some((frames, _, frame_count_error)) = exact {
            let (media, clock) = tools.probe_baked_program(&file, settings.fps)?;
            ensure!(clock.frames() == frames, "{frame_count_error}");
            tools.preview_baked_program_frame(
                &media,
                clock,
                frame,
                settings.width,
                settings.height,
            )?
        } else {
            let media = tools.probe(&file)?;
            tools.preview_program_frame(
                &media,
                frame,
                settings.width,
                settings.height,
                settings.fps,
            )?
        };
        check_cancel(cancel)?;
        revalidate()?;
        fs::remove_file(file).context(kind.text(
            "Cannot remove temporary Impact review MP4",
            "Не удалось удалить временный MP4 сравнения ревизий",
        ))?;
        Ok(rgba)
    };
    let revalidate_legacy_sources = || -> Result<()> {
        if let Some(sources) = &sources {
            ensure!(
                &source_seals(before, cancel)? == sources,
                "Исходное медиа изменилось во время сравнения A/B"
            );
        }
        Ok(())
    };
    let before_frame = render_still(before, "before.mp4", true)?;
    revalidate_legacy_sources()?;
    let after_frame = render_still(after, "after.mp4", false)?;
    revalidate_legacy_sources()?;
    check_cancel(cancel)?;
    Ok(ImpactAbFrame {
        width: settings.width,
        height: settings.height,
        fps: settings.fps,
        frame,
        before: before_frame,
        after: after_frame,
    })
}

#[derive(Debug, PartialEq, Eq)]
struct Seal {
    canonical: PathBuf,
    identity: Handle,
    modified: SystemTime,
    size: u64,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl Seal {
    fn capture(path: &Path) -> Result<Self> {
        ensure!(
            path.is_absolute() && fs::symlink_metadata(path)?.is_file(),
            "Исходное медиа для A/B должно быть локальным обычным файлом"
        );
        let canonical = fs::canonicalize(path)?;
        let file = File::open(&canonical)?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.len() > 0,
            "Недоступное исходное медиа для A/B Impact"
        );
        let identity = Handle::from_file(file)?;
        ensure!(
            fs::symlink_metadata(path)?.is_file()
                && fs::canonicalize(path)? == canonical
                && Handle::from_path(&canonical)? == identity,
            "Исходное медиа изменилось при подготовке сравнения"
        );
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            canonical,
            identity,
            modified: meta.modified()?,
            size: meta.len(),
            #[cfg(unix)]
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }
}

fn source_seals(t: &Timeline, cancel: &AtomicBool) -> Result<BTreeMap<PathBuf, Seal>> {
    let mut out = BTreeMap::new();
    for p in t
        .base
        .clips
        .iter()
        .map(|clip| &clip.media.path)
        .chain(t.audio.iter().map(|clip| &clip.path))
        .chain(t.overlays.iter().map(|clip| &clip.media.path))
    {
        check_cancel(cancel)?;
        if !out.contains_key(p) {
            out.insert(
                p.clone(),
                Seal::capture(p)
                    .with_context(|| format!("Нельзя проверить исходник {}", p.display()))?,
            );
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Clip, Media};

    fn timeline(duration_ms: u64) -> Timeline {
        let mut t = Timeline::default();
        t.base.width = 2560;
        t.base.height = 1440;
        t.base.fps = 120;
        t.base.clips.push(Clip {
            id: 1,
            media: Media {
                path: "/unopened/fixture.mp4".into(),
                duration_ms,
                has_audio: false,
            },
            in_ms: 0,
            out_ms: duration_ms,
            blur_frames: 0,
            volume: 1.0,
        });
        t
    }

    #[test]
    fn hold_review_checks_a_real_interior_ordinal_and_one_exact_authored_change() -> Result<()> {
        use crate::foundation::graph::{HoldRect, OutgoingHold, TransitionPreset};
        let hold = OutgoingHold::FirstOverlapA {
            rect: HoldRect {
                x0: 2_500,
                y0: 2_500,
                x1: 7_500,
                y1: 7_500,
            },
        };
        for fps in [24, 60, 120] {
            let mut before = timeline(2_000);
            before.base.fps = fps;
            (before.base.width, before.base.height) = (320, 180);
            (before.base.clips[0].in_ms, before.base.clips[0].out_ms) = (250, 1_250);
            before.base.clips.push(Clip {
                id: 2,
                media: Media {
                    path: "/unopened/second.mp4".into(),
                    duration_ms: 2_000,
                    has_audio: false,
                },
                in_ms: 500,
                out_ms: 1_500,
                blur_frames: 0,
                volume: 1.0,
            });
            let mut baseline = TransitionPreset::twin_drift();
            baseline.graph.version = 1; // The four-node static crossfade is also a valid Graph v1.
            before.set_transition_graph(1, 250, baseline)?;
            let mut after = before.clone();
            let mut preset = before.transition_graph(1).unwrap().clone();
            preset.set_outgoing_hold(Some(hold))?;
            after.set_transition_graph(1, 250, preset)?;

            let (candidate, settings, plan, n) = transition_hold_comparison(&before, &after, 1)?;
            let (seam, frames) = (u64::from(fps) * 3 / 4, u64::from(fps) / 4);
            assert_eq!(candidate, after);
            assert_eq!(settings.fps, fps);
            assert_eq!(
                (plan.start, plan.frames, plan.donor),
                (seam, frames, u64::from(fps))
            );
            assert_eq!(n, seam + frames / 2);
            assert!((seam + 1..seam + frames - 1).contains(&n));
            assert_eq!(transition_hold_comparison(&after, &before, 1)?.0, before);

            let mut forbidden = after.clone();
            forbidden.base.clips[1].volume = 0.5;
            assert!(transition_hold_comparison(&before, &forbidden, 1).is_err());
            assert!(transition_hold_comparison(&before, &after, 2).is_err());
            assert!(transition_hold_comparison(&after, &after, 1).is_err());
        }
        Ok(())
    }

    #[test]
    fn review_still_keeps_nearest_exact_frame_and_canvas_does_not_mutate() {
        let t = timeline(2_000);
        let (settings, n) = comparison_settings(&t, 24_199).unwrap();
        assert_eq!(
            (settings.width, settings.height, settings.fps),
            (480, 270, 120)
        );
        assert_eq!(n, 60);
        assert_eq!(t.base.width, 2_560);
        assert_eq!(comparison_settings(&t, 24_200).unwrap().1, 61);
        assert_eq!(comparison_settings(&t, 95_999).unwrap().1, 239);
        assert!(comparison_settings(&t, 96_000).is_err());
        assert_eq!(review_extent(200, 102).unwrap(), (200, 102));
        assert_eq!(review_extent(100, 2560).unwrap(), (18, 480));
    }

    #[test]
    fn before_after_are_actual_composed_stills_without_project_edits() {
        use crate::impact::ImpactPulse;
        use std::io::Read;

        let tools = MediaTools::discover().expect("FFmpeg/FFprobe for Impact review");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("original.mp4");
        let rendered = crate::media::command(tools.ffmpeg())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=0x43546b:s=160x96:r=60:d=2",
                "-c:v",
                "libx264",
                "-threads",
                "1",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert!(rendered.status.success(), "{:?}", rendered.stderr);

        let mut before = timeline(2_000);
        before.base.width = 160;
        before.base.height = 96;
        before.base.fps = 60;
        before.base.clips[0].media.path = path.clone();
        let mut after = before.clone();
        after
            .set_impact_pulses(vec![ImpactPulse {
                id: 7,
                peak_sample: 48_095,
                attack_samples: 2400,
                hold_samples: 1200,
                decay_samples: 4800,
                intensity: 1.0,
                flash: 1.0,
                duck: 0.0,
            }])
            .unwrap();
        let old_bytes = fs::read(&path).unwrap();
        let result =
            render_impact_ab(&tools, &before, &after, 48_095, &AtomicBool::new(false)).unwrap();
        assert_eq!(
            (result.width, result.height, result.fps, result.frame),
            (160, 96, 60, 60)
        );
        assert_eq!(result.before.len(), 160 * 96 * 4);
        assert_eq!(result.after.len(), result.before.len());
        let center = (48 * 160 + 80) * 4;
        assert!(u16::from(result.after[center]) > u16::from(result.before[center]) + 20);
        assert!(before.impact_pulses.is_empty());
        assert_eq!(after.impact_pulses[0].peak_sample, 48_095);
        let mut file = File::open(&path).unwrap();
        let mut from_disk = Vec::new();
        file.read_to_end(&mut from_disk).unwrap();
        assert_eq!(old_bytes, from_disk);
        assert!(render_impact_ab(&tools, &before, &after, 48_095, &AtomicBool::new(true)).is_err());
    }

    fn temporal_fixture(path: PathBuf) -> Timeline {
        use crate::impact::ImpactPulse;
        use crate::temporal_brush::{BrushPoint, TemporalMode, TemporalStroke};

        let mut before = timeline(2_000);
        before.base.width = 96;
        before.base.height = 64;
        before.base.fps = 60;
        before.base.clips[0].media.path = path;
        before.base.clips[0].out_ms = 333;
        let mut clip = before.base.clips[0].clone();
        clip.id = 2;
        clip.in_ms = 213;
        clip.out_ms = 1_213;
        before.base.clips.push(clip);
        before.set_gap_before(2, 117).unwrap();
        before
            .set_temporal_strokes(
                2,
                vec![TemporalStroke {
                    id: 3,
                    start_ms: 451,
                    end_ms: 1_000,
                    mode: TemporalMode::Freeze { anchor_ms: 260 },
                    points: vec![BrushPoint { x: 0.5, y: 0.5 }],
                    radius: 0.23,
                    feather: 0.1,
                    strength: 1.0,
                }],
            )
            .unwrap();
        before
            .set_impact_pulses(vec![
                ImpactPulse {
                    id: 7,
                    peak_sample: 41_705,
                    attack_samples: 1_000,
                    hold_samples: 0,
                    decay_samples: 2_300,
                    intensity: 0.8,
                    flash: 0.0,
                    duck: 0.0,
                },
                ImpactPulse {
                    id: 8,
                    peak_sample: 8_000,
                    attack_samples: 10,
                    hold_samples: 0,
                    decay_samples: 1_000,
                    intensity: 0.8,
                    flash: 0.0,
                    duck: 0.0,
                },
            ])
            .unwrap();
        before
    }

    fn bind(t: &Timeline, pulse_id: u64) -> Timeline {
        let mut after = t.clone();
        after
            .set_temporal_impact(
                2,
                3,
                Some(crate::temporal_impact::TemporalImpactBinding {
                    pulse_id,
                    amount_permille: 400,
                }),
            )
            .unwrap();
        after
    }

    #[test]
    fn temporal_ab_guards_single_change_dormancy_and_clear() {
        let original = temporal_fixture(PathBuf::from("/unopened/fixture.mp4"));
        let active = bind(&original, 7);
        let dormant = bind(&original, 8);

        for (before, after) in [
            (&original, &active),
            (&active, &original),
            (&active, &dormant),
            (&dormant, &active),
        ] {
            let (built, settings, frame) = temporal_impact_comparison(before, after, 2, 3).unwrap();
            assert_eq!(&built, after);
            assert_eq!((settings.fps, frame), (60, 52));
        }
        for (before, after) in [(&original, &dormant), (&dormant, &original)] {
            let error = temporal_impact_comparison(before, after, 2, 3).unwrap_err();
            assert_eq!(
                error.downcast_ref::<TemporalImpactAbUnavailable>(),
                Some(&TemporalImpactAbUnavailable::NoActiveFrame)
            );
        }

        // Same association/no-op, second edit, or unrelated Impact edits are
        // hard refusals even if the changed pulse is active.
        let mut bad = active.clone();
        bad.base.clips[0].volume = 0.85;
        let mut changed_effect = active.clone();
        changed_effect.impact_pulses[0].flash = 0.6;
        for after in [&original, &bad, &changed_effect] {
            let error = temporal_impact_comparison(&original, after, 2, 3).unwrap_err();
            assert!(error
                .downcast_ref::<TemporalImpactAbUnavailable>()
                .is_none());
        }
        let tall = timeline(30_001);
        assert_eq!(
            review_settings(&tall)
                .unwrap_err()
                .downcast_ref::<TemporalImpactAbUnavailable>(),
            Some(&TemporalImpactAbUnavailable::Duration)
        );
    }

    #[test]
    fn temporal_ab_reads_the_same_exact_composed_ordinal_from_two_real_stills() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe for Temporal Impact review");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.mp4");
        let media = crate::media::command(tools.ffmpeg())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-filter_threads",
                "1",
                "-f",
                "lavfi",
                "-i",
                "nullsrc=s=96x64:r=60:d=2,geq=lum='40+120*gte(N,30)':cb=128:cr=128",
                "-c:v",
                "libx264",
                "-threads",
                "1",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            media.status.success(),
            "{}",
            String::from_utf8_lossy(&media.stderr)
        );
        let bytes = fs::read(&path).unwrap();
        let before = temporal_fixture(path.clone());
        let after = bind(&before, 7);
        let before_snapshot = before.clone();
        let after_snapshot = after.clone();
        let result =
            render_temporal_impact_ab(&tools, &before, &after, 2, 3, &AtomicBool::new(false))
                .unwrap();
        assert_eq!(
            (result.width, result.height, result.fps, result.frame),
            (96, 64, 60, 52)
        );
        assert_eq!(result.before.len(), 96 * 64 * 4);
        assert_eq!(result.after.len(), result.before.len());
        let center = (32 * 96 + 48) * 4;
        let outside = (8 * 96 + 8) * 4;
        assert!(result.before[outside].abs_diff(result.after[outside]) <= 5);
        assert!(
            result.before[center] + 60 < result.after[center]
                && result.after[center] + 15 < result.after[outside],
            "expected reduced but genuine Freeze painting, got center {}→{}, outside {}→{}",
            result.before[center],
            result.after[center],
            result.before[outside],
            result.after[outside]
        );
        assert_eq!(before, before_snapshot);
        assert_eq!(after, after_snapshot);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(
            render_temporal_impact_ab(&tools, &before, &after, 2, 3, &AtomicBool::new(true))
                .is_err()
        );
    }

    const REVEAL_NODE: NodeId = NodeId(5);

    fn parameter_fixture(a: PathBuf, b: PathBuf, fps: u32) -> Timeline {
        use crate::foundation::graph::{PublishedParameter, TransitionPreset};

        let mut before = timeline(2_000);
        before.base.fps = fps;
        before.base.width = 96;
        before.base.height = 64;
        let left = &mut before.base.clips[0];
        left.media.path = a;
        left.in_ms = 125;
        left.out_ms = 1_125;
        let mut right = left.clone();
        right.id = 2;
        right.media.path = b;
        right.in_ms = 75;
        right.out_ms = 1_075;
        before.base.clips.push(right);
        before.set_gap_before(1, 133).unwrap();

        let mut preset = TransitionPreset::sweep();
        preset
            .publish_parameter(PublishedParameter {
                node: REVEAL_NODE,
                field: PublishedField::RevealFeather,
                label: "Перо".into(),
            })
            .unwrap();
        preset
            .set_published_value(REVEAL_NODE, PublishedField::RevealFeather, 0.0)
            .unwrap();
        before.set_transition_graph(1, 450, preset).unwrap();
        before
    }

    fn feather_draft(before: &Timeline) -> Timeline {
        let mut after = before.clone();
        let mut preset = before.transition_graph(1).unwrap().clone();
        preset
            .set_published_value(REVEAL_NODE, PublishedField::RevealFeather, 0.24)
            .unwrap();
        after.set_transition_graph(1, 450, preset).unwrap();
        after
    }

    #[test]
    fn transition_parameter_ab_checks_exact_seam_ordinal_and_one_authorized_edit() {
        use crate::foundation::graph::{GraphNodeKind, RevealShape, TransitionPreset};

        let fixture = |fps| {
            parameter_fixture(
                PathBuf::from("/unopened/a.mp4"),
                PathBuf::from("/unopened/b.mp4"),
                fps,
            )
        };
        for (fps, expected) in [(24, 20), (30, 25), (60, 50), (120, 100)] {
            let before = fixture(fps);
            let after = feather_draft(&before);
            let (candidate, settings, frame) = transition_parameter_comparison(
                &before,
                &after,
                1,
                REVEAL_NODE,
                PublishedField::RevealFeather,
            )
            .unwrap();
            assert_eq!(candidate, after);
            assert_eq!((settings.fps, frame), (fps, expected));
            assert_eq!(candidate.video_spans(), before.video_spans());
            assert_eq!(candidate.duration_ms(), before.duration_ms());
        }

        let before = fixture(60);
        let after = feather_draft(&before);
        let mut different_duration = after.clone();
        different_duration
            .set_transition_graph(1, 500, after.transition_graph(1).unwrap().clone())
            .unwrap();
        let mut different_audio = after.clone();
        different_audio.base.clips[1].volume = 0.55;
        let mut different_label = after.clone();
        let mut relabeled = after.transition_graph(1).unwrap().clone();
        relabeled
            .set_published_label(
                REVEAL_NODE,
                PublishedField::RevealFeather,
                "Новое имя".into(),
            )
            .unwrap();
        different_label
            .set_transition_graph(1, 450, relabeled)
            .unwrap();
        let mut different_shape = after.clone();
        let mut reshaped = after.transition_graph(1).unwrap().clone();
        let kind = &mut reshaped
            .graph
            .nodes
            .iter_mut()
            .find(|n| n.id == REVEAL_NODE)
            .unwrap()
            .kind;
        let GraphNodeKind::Reveal { shape, .. } = kind else {
            panic!("expected Reveal fixture")
        };
        *shape = RevealShape::RightToLeft;
        different_shape
            .set_transition_graph(1, 450, reshaped)
            .unwrap();
        let mut different_source = after.clone();
        different_source.base.clips[1].media.path = "/unopened/c.mp4".into();
        let mut invalid = after.clone();
        let kind = &mut invalid
            .transition_graphs
            .get_mut(&1)
            .unwrap()
            .graph
            .nodes
            .iter_mut()
            .find(|n| n.id == REVEAL_NODE)
            .unwrap()
            .kind;
        let GraphNodeKind::Reveal { feather, .. } = kind else {
            panic!("expected Reveal fixture")
        };
        *feather = f32::NAN;
        let mut not_installed = before.clone();
        not_installed
            .set_transition_graph(1, 450, TransitionPreset::sweep())
            .unwrap();

        for bad in [
            &before,
            &different_duration,
            &different_audio,
            &different_label,
            &different_shape,
            &different_source,
            &invalid,
        ] {
            assert!(transition_parameter_comparison(
                &before,
                bad,
                1,
                REVEAL_NODE,
                PublishedField::RevealFeather,
            )
            .is_err());
        }
        assert!(transition_parameter_comparison(
            &not_installed,
            &after,
            1,
            REVEAL_NODE,
            PublishedField::RevealFeather,
        )
        .is_err());
        assert!(transition_parameter_comparison(
            &before,
            &after,
            2,
            REVEAL_NODE,
            PublishedField::RevealFeather,
        )
        .is_err());
        assert!(transition_parameter_comparison(
            &before,
            &after,
            1,
            REVEAL_NODE,
            PublishedField::ConstantValue,
        )
        .is_err());
        assert!(transition_parameter_comparison(
            &fixture(48),
            &after,
            1,
            REVEAL_NODE,
            PublishedField::RevealFeather,
        )
        .is_err());
        let mut over_budget = before.clone();
        over_budget.base.clips[1].media.duration_ms = 45_000;
        over_budget.base.clips[1].out_ms = 45_000;
        assert!(transition_parameter_comparison(
            &over_budget,
            &after,
            1,
            REVEAL_NODE,
            PublishedField::RevealFeather,
        )
        .is_err());
        let mut locked = before;
        locked
            .set_edit_lock(crate::track_locks::Lane::V1, true)
            .unwrap();
        let mut locked_after = after;
        locked_after
            .set_edit_lock(crate::track_locks::Lane::V1, true)
            .unwrap();
        assert!(transition_parameter_comparison(
            &locked,
            &locked_after,
            1,
            REVEAL_NODE,
            PublishedField::RevealFeather,
        )
        .is_err());
    }

    #[test]
    fn transition_parameter_ab_allows_the_other_scalar_and_a_single_frame_overlap() {
        use crate::foundation::graph::{GraphNodeKind, PublishedParameter, TransitionPreset};

        let mut before = parameter_fixture(
            PathBuf::from("/unopened/a.mp4"),
            PathBuf::from("/unopened/b.mp4"),
            24,
        );
        let node = NodeId(3);
        let mut graph = TransitionPreset::twin_drift();
        let kind = &mut graph
            .graph
            .nodes
            .iter_mut()
            .find(|n| n.id == node)
            .unwrap()
            .kind;
        *kind = GraphNodeKind::Constant { value: 0.2 };
        graph
            .publish_parameter(PublishedParameter {
                node,
                field: PublishedField::ConstantValue,
                label: "Вес".into(),
            })
            .unwrap();
        // The shortest valid V1 overlap at 24 FPS spans a single frame here.
        before.set_transition_graph(1, 42, graph.clone()).unwrap();
        graph
            .set_published_value(node, PublishedField::ConstantValue, 0.7)
            .unwrap();
        let mut after = before.clone();
        after.set_transition_graph(1, 42, graph).unwrap();
        let (_, _, frame) = transition_parameter_comparison(
            &before,
            &after,
            1,
            node,
            PublishedField::ConstantValue,
        )
        .unwrap();
        assert_eq!(
            compose::motion_transition_overlap_frames(&before, 1),
            Some((26, 1))
        );
        assert_eq!(frame, 26);
    }

    #[test]
    fn transition_parameter_ab_reads_real_composited_pixels_and_keeps_originals() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe for Transition Lab review");
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.mp4");
        let b = dir.path().join("b.mp4");
        for (path, luma, frequency) in [
            (&a, "40+2*floor(N/15)", 393),
            (&b, "196-2*floor(N/15)", 719),
        ] {
            let filter = format!("nullsrc=s=96x64:r=60:d=2,geq=lum='{luma}':cb=128:cr=128");
            let tone = format!("sine=frequency={frequency}:sample_rate=48000:duration=2");
            let run = crate::media::command(tools.ffmpeg())
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-filter_threads",
                    "1",
                    "-f",
                    "lavfi",
                    "-i",
                    &filter,
                    "-f",
                    "lavfi",
                    "-i",
                    &tone,
                    "-c:v",
                    "libx264",
                    "-threads",
                    "1",
                    "-pix_fmt",
                    "yuv420p",
                    "-c:a",
                    "aac",
                    "-ac",
                    "2",
                ])
                .arg(path)
                .output()
                .unwrap();
            assert!(
                run.status.success(),
                "{}",
                String::from_utf8_lossy(&run.stderr)
            );
        }
        let source_bytes = [fs::read(&a).unwrap(), fs::read(&b).unwrap()];
        let mut before = parameter_fixture(a.clone(), b.clone(), 60);
        for clip in &mut before.base.clips {
            clip.media.has_audio = true;
        }
        let after = feather_draft(&before);
        let snapshots = [before.clone(), after.clone()];
        let result = render_transition_parameter_ab(
            &tools,
            &before,
            &after,
            1,
            REVEAL_NODE,
            PublishedField::RevealFeather,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(
            (result.width, result.height, result.fps, result.frame),
            (96, 64, 60, 50)
        );
        assert_eq!(result.before.len(), 96 * 64 * 4);
        assert_eq!(result.after.len(), result.before.len());

        // The frame is 9/27 into the wipe. At x=26 the hard edge shows B;
        // the wider edge blends in dark A. At x=80 both still show A.
        let edge = (32 * 96 + 26) * 4;
        let out = (32 * 96 + 80) * 4;
        assert!(
            i16::from(result.before[edge]) - i16::from(result.after[edge]) > 40
                && i16::from(result.after[edge]) - i16::from(result.after[out]) > 20,
            "expected hard-to-soft real pixels, got edge {}→{}, outside {}→{}",
            result.before[edge],
            result.after[edge],
            result.before[out],
            result.after[out],
        );
        assert!(result.before[out].abs_diff(result.after[out]) <= 5);
        assert_eq!([before.clone(), after.clone()], snapshots);
        assert_eq!([fs::read(&a).unwrap(), fs::read(&b).unwrap()], source_bytes);
        let error = render_transition_parameter_ab(
            &tools,
            &before,
            &after,
            1,
            REVEAL_NODE,
            PublishedField::RevealFeather,
            &AtomicBool::new(true),
        )
        .unwrap_err();
        assert!(error.to_string().contains("отменено"));
    }

    fn animation_draft(before: &Timeline, keys: &[(u16, f32)]) -> Timeline {
        use crate::foundation::graph::PublishedCurveKey;
        let mut after = before.clone();
        let mut preset = before.transition_graph(1).unwrap().clone();
        preset
            .set_published_animation(
                REVEAL_NODE,
                PublishedField::RevealFeather,
                Some(
                    keys.iter()
                        .map(|&(at_permille, value)| PublishedCurveKey { at_permille, value })
                        .collect(),
                ),
            )
            .unwrap();
        after.set_transition_graph(1, 450, preset).unwrap();
        after
    }

    #[test]
    fn transition_curve_ab_checks_only_one_curve_and_exact_review_time() {
        let before = parameter_fixture(
            PathBuf::from("/unopened/a.mp4"),
            PathBuf::from("/unopened/b.mp4"),
            60,
        );
        let after = animation_draft(&before, &[(0, 0.0), (500, 0.24), (1000, 0.24)]);
        let replacement = animation_draft(&after, &[(0, 0.10), (400, 0.0), (1000, 0.15)]);
        for (a, b) in [
            (&before, &after),
            (&after, &replacement),
            (&replacement, &before),
        ] {
            for (at, ordinal) in [(0, 41), (371, 51), (500, 55), (1000, 67)] {
                let (reconstructed, settings, frame) = transition_curve_comparison(
                    a,
                    b,
                    1,
                    REVEAL_NODE,
                    PublishedField::RevealFeather,
                    at,
                )
                .unwrap();
                assert_eq!(&reconstructed, b);
                assert_eq!((settings.fps, frame), (60, ordinal));
            }
        }
        let mut changed_audio = after.clone();
        changed_audio.base.clips[0].volume = 0.5;
        let mut changed_length = after.clone();
        changed_length
            .set_transition_graph(1, 455, after.transition_graph(1).unwrap().clone())
            .unwrap();
        let mut changed_base = after.clone();
        let mut preset = after.transition_graph(1).unwrap().clone();
        preset
            .set_published_value(REVEAL_NODE, PublishedField::RevealFeather, 0.08)
            .unwrap();
        changed_base.set_transition_graph(1, 450, preset).unwrap();

        for input in [&before, &changed_base, &changed_audio, &changed_length] {
            assert!(transition_curve_comparison(
                &before,
                input,
                1,
                REVEAL_NODE,
                PublishedField::RevealFeather,
                501,
            )
            .is_err());
        }
        assert!(transition_curve_comparison(
            &before,
            &after,
            1,
            REVEAL_NODE,
            PublishedField::RevealFeather,
            1001,
        )
        .is_err());
        assert!(transition_curve_comparison(
            &before,
            &after,
            1,
            REVEAL_NODE,
            PublishedField::ConstantValue,
            500,
        )
        .is_err());
    }

    fn twin_curve_fixture(a: &Path, b: &Path) -> Result<(Timeline, Timeline, u64)> {
        use crate::foundation::graph::{PublishedCurveKey, TransitionPreset};
        use crate::motion_dna::MotionSourceClock;
        use crate::motion_transition::{MotionTransitionSide, SourceStamp};

        let mut before = Timeline::default();
        (before.base.width, before.base.height, before.base.fps) = (96, 64, 24);
        let source = |path: &Path| Media {
            path: path.to_path_buf(),
            duration_ms: 2_000,
            has_audio: false,
        };
        let seam = before.append_video(source(a))?;
        before.append_video(source(b))?;
        let mut preset = TransitionPreset::keyframed_mix();
        before.set_transition_graph(seam, 750, preset.clone())?;
        let pair = review_pair(&before, seam)?;
        let side = |clip: &Clip, seek_ms, vx| -> Result<_> {
            Ok(MotionTransitionSide {
                clip_id: clip.id,
                in_ms: clip.in_ms,
                out_ms: clip.out_ms,
                seek_ms,
                window_ms: pair.overlap_ms,
                fit_width: 270,
                fit_height: 180,
                vx,
                vy: 0.0,
                confidence: 0.9,
                residual: 0.001,
                observed: MotionSourceClock {
                    time_base_num: 1,
                    time_base_den: 24_000,
                    first_pts: 0,
                    ticks: (0..9).map(|i| i * 2_000).collect(),
                },
                stamp: SourceStamp::read(&clip.media.path)?,
            })
        };
        let motion = MotionTransition {
            fps: 24,
            overlap_ms: 750,
            a: side(pair.a, 1_250, 0.3)?,
            b: side(pair.b, 0, -0.3)?,
            strength: 0.8,
            phase_x: 0.04,
            phase_y: 0.0,
        };
        before.set_motion_transition(seam, Some(motion))?;
        preset.set_published_animation(
            NodeId(3),
            PublishedField::ConstantValue,
            Some(vec![
                PublishedCurveKey {
                    at_permille: 0,
                    value: 0.0,
                },
                PublishedCurveKey {
                    at_permille: 333,
                    value: 0.86,
                },
                PublishedCurveKey {
                    at_permille: 1_000,
                    value: 1.0,
                },
            ]),
        )?;
        let mut after = before.clone();
        after.set_transition_graph(seam, 750, preset)?;
        Ok((before, after, seam))
    }

    #[test]
    fn paired_mix_curve_seals_exact_draft_binding_and_same_originals() -> Result<()> {
        use crate::motion_transition::SourceStamp;
        use std::{io::Write, sync::atomic::Ordering};
        let dir = tempfile::tempdir()?;
        let a = dir.path().join("source-a.mp4");
        let b = dir.path().join("source-b.mp4");
        fs::write(&a, b"small local A original for model-only proof")?;
        fs::write(&b, b"small local B original for model-only proof")?;
        let (before, after, seam) = twin_curve_fixture(&a, &b)?;
        let field = PublishedField::ConstantValue;
        let (rebuilt, settings, ordinal) =
            transition_curve_comparison(&before, &after, seam, NodeId(3), field, 333)?;
        assert_eq!(rebuilt, after);
        assert_eq!((settings.fps, ordinal), (24, 36));

        let mut forged = after.clone();
        forged.motion_transitions.get_mut(&seam).unwrap().phase_y = -0.0;
        assert_eq!(after, forged); // structural float equality misses this edit
        assert!(
            transition_curve_comparison(&before, &forged, seam, NodeId(3), field, 333).is_err()
        );
        let cancel = AtomicBool::new(false);
        let review = TwinMixReview::capture(&before, &after, seam, &settings, &cancel)?
            .context("expected active Twin Drift")?;
        review.check_stamps(&cancel)?;
        cancel.store(true, Ordering::Relaxed);
        assert!(review.revalidate(&cancel).is_err());
        cancel.store(false, Ordering::Relaxed);

        // The sampled stamp intentionally survives a portable byte-copy.
        // It must not excuse replacement during this already held review.
        let original = fs::read(&a)?;
        let mut copy = tempfile::NamedTempFile::new_in(dir.path())?;
        copy.write_all(&original)?;
        copy.as_file().set_modified(fs::metadata(&a)?.modified()?)?;
        copy.persist(&a)?;
        assert_eq!(SourceStamp::read(&a)?, review.motion.a.stamp);
        assert!(review.revalidate(&cancel).is_err());
        assert!(TwinMixReview::capture(&before, &after, seam, &settings, &cancel)?.is_some());
        fs::write(&b, b"changed source")?;
        assert!(TwinMixReview::capture(&before, &after, seam, &settings, &cancel).is_err());

        let dormant = |mut t: Timeline| {
            t.motion_transitions.get_mut(&seam).unwrap().strength = 0.0;
            t
        };
        assert!(TwinMixReview::capture(
            &dormant(before),
            &dormant(after),
            seam,
            &settings,
            &cancel,
        )?
        .is_none());
        Ok(())
    }

    #[test]
    fn paired_mix_review_never_loses_or_adds_drift_when_reducing_raster() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let a = dir.path().join("only-fit-a.mp4");
        let b = dir.path().join("only-fit-b.mp4");
        fs::write(&a, b"fit-model a")?;
        fs::write(&b, b"fit-model b")?;
        let (before, after, seam) = twin_curve_fixture(&a, &b)?;
        let configure = |cut: &Timeline, raster, widths: [u32; 2]| {
            let mut cut = cut.clone();
            (cut.base.width, cut.base.height) = raster;
            let motion = cut.motion_transitions.get_mut(&seam).unwrap();
            (motion.a.fit_width, motion.b.fit_width) = (widths[0], widths[1]);
            (motion.a.vx, motion.b.vx) = (0.75, 0.75);
            (motion.phase_x, motion.phase_y) = (0.0, 0.0);
            cut
        };
        let cancel = AtomicBool::new(false);
        for (raster, reduced, widths, expected) in [
            ((2560, 860), (480, 162), [69, 71], (true, false)),
            ((640, 240), (480, 180), [69, 70], (false, true)),
        ] {
            let baseline = configure(&before, raster, widths);
            let draft = configure(&after, raster, widths);
            let settings = review_settings(&baseline)?;
            let motion = baseline.motion_transition(seam).unwrap();
            motion.validate()?;
            assert_eq!((settings.width, settings.height), reduced);
            let (_, overlap) = compose::motion_transition_overlap_frames(&baseline, seam).unwrap();
            let active =
                |(w, h)| compose::motion_transition_has_drift_at_raster(motion, overlap, w, h);
            assert_eq!((active(raster), active(reduced)), expected);
            // Same pure gate shared by Measure→Review and curve editing.
            assert!(
                twin_mix_drift_reviewable(motion, overlap, &baseline, &settings, &cancel).is_err()
            );
            let error = TwinMixReview::capture(&baseline, &draft, seam, &settings, &cancel)
                .err()
                .context("geometric mismatch should refuse A/B")?;
            assert!(error.to_string().contains("растр A/B"));
        }
        let baseline = configure(&before, (640, 240), [69, 90]);
        let draft = configure(&after, (640, 240), [69, 90]);
        let settings = review_settings(&baseline)?;
        cancel.store(true, Ordering::Relaxed);
        let error = TwinMixReview::capture(&baseline, &draft, seam, &settings, &cancel)
            .err()
            .context("expected canceled comparison")?;
        assert!(error.to_string().contains("отменено"));
        cancel.store(false, Ordering::Relaxed);
        assert!(TwinMixReview::capture(&baseline, &draft, seam, &settings, &cancel)?.is_some());

        // A nonzero author strength can still produce genuine zero in both
        // rasters. Retain the old plain path; don't open a drift witness.
        let baseline = configure(&before, (2560, 860), [69, 69]);
        let draft = configure(&after, (2560, 860), [69, 69]);
        let settings = review_settings(&baseline)?;
        fs::remove_file(a)?;
        fs::remove_file(b)?;
        assert!(TwinMixReview::capture(&baseline, &draft, seam, &settings, &cancel)?.is_none());
        Ok(())
    }

    #[test]
    fn paired_mix_curve_ab_uses_both_actual_preserved_drift_bakes() -> Result<()> {
        let tools = MediaTools::discover().context("FFmpeg/FFprobe for paired Mix review")?;
        let dir = tempfile::tempdir()?;
        let a = dir.path().join("a.mp4");
        let b = dir.path().join("b.mp4");
        for (path, luma) in [(&a, 44), (&b, 184)] {
            let input =
                format!("nullsrc=s=96x64:r=24:d=2,geq=lum='{luma}+2*mod(X+N,8)':cb=128:cr=128");
            let rendered = crate::media::command(tools.ffmpeg())
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-filter_threads",
                    "1",
                    "-f",
                    "lavfi",
                    "-i",
                    &input,
                    "-c:v",
                    "libx264",
                    "-threads",
                    "1",
                    "-pix_fmt",
                    "yuv420p",
                ])
                .arg(path)
                .output()?;
            ensure!(
                rendered.status.success(),
                "{}",
                String::from_utf8_lossy(&rendered.stderr)
            );
        }
        let (before, after, seam) = twin_curve_fixture(&a, &b)?;
        let snapshots = [before.clone(), after.clone()];
        let cancel = AtomicBool::new(false);
        let still = render_transition_curve_ab(
            &tools,
            &before,
            &after,
            seam,
            NodeId(3),
            PublishedField::ConstantValue,
            333,
            &cancel,
        )?;
        assert_eq!(
            (still.width, still.height, still.fps, still.frame),
            (96, 64, 24, 36)
        );
        assert_eq!(still.before.len(), 96 * 64 * 4);
        assert_eq!(still.after.len(), still.before.len());
        let i = (32 * 96 + 48) * 4;
        assert!(i16::from(still.after[i]) - i16::from(still.before[i]) > 32);
        assert_eq!([before.clone(), after.clone()], snapshots);
        let mut mix_only = after.clone();
        mix_only.set_motion_transition(seam, None)?;
        let motion_ab = render_motion_transition_ab(&tools, &mix_only, &after, seam, &cancel)?;
        assert_eq!(
            (
                motion_ab.width,
                motion_ab.height,
                motion_ab.fps,
                motion_ab.frame
            ),
            (96, 64, 24, 35)
        );
        assert_eq!(motion_ab.before.len(), still.before.len());
        assert_eq!(motion_ab.after.len(), motion_ab.before.len());
        let render = |stop| {
            render_transition_curve_ab(
                &tools,
                &before,
                &after,
                seam,
                NodeId(3),
                PublishedField::ConstantValue,
                333,
                stop,
            )
        };
        let canceled = AtomicBool::new(true);
        assert!(render(&canceled)
            .unwrap_err()
            .to_string()
            .contains("отменено"));
        fs::write(&b, b"now stale before the next review")?;
        assert!(render(&cancel).is_err());
        Ok(())
    }

    #[test]
    fn transition_curve_ab_uses_a_real_requested_frame_at_both_sides() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe for curve review");
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.mp4");
        let b = dir.path().join("b.mp4");
        for (path, luma) in [(&a, 40), (&b, 196)] {
            let source = format!(
                "nullsrc=s=96x64:r=60:d=2,geq=lum='{luma}+2*floor(N/20)+mod(X,7)':cb=128:cr=128"
            );
            let render = crate::media::command(tools.ffmpeg())
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-filter_threads",
                    "1",
                    "-f",
                    "lavfi",
                    "-i",
                    &source,
                    "-c:v",
                    "libx264",
                    "-threads",
                    "1",
                    "-pix_fmt",
                    "yuv420p",
                ])
                .arg(path)
                .output()
                .unwrap();
            assert!(
                render.status.success(),
                "{}",
                String::from_utf8_lossy(&render.stderr)
            );
        }

        let source_bytes = [fs::read(&a).unwrap(), fs::read(&b).unwrap()];
        let before = parameter_fixture(a.clone(), b.clone(), 60);
        let after = animation_draft(&before, &[(0, 0.0), (500, 0.24), (1000, 0.24)]);
        let snapshots = [before.clone(), after.clone()];
        let still = render_transition_curve_ab(
            &tools,
            &before,
            &after,
            1,
            REVEAL_NODE,
            PublishedField::RevealFeather,
            500,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(
            (still.width, still.height, still.fps, still.frame),
            (96, 64, 60, 55)
        );
        assert_eq!(still.before.len(), 96 * 64 * 4);
        assert_eq!(still.after.len(), still.before.len());
        // At local 14/27, the hard saved edge is already B at x=47.
        // The draft is genuinely softer; the region at x=84 remains A.
        let edge = (32 * 96 + 47) * 4;
        let out = (32 * 96 + 84) * 4;
        assert!(
            i16::from(still.before[edge]) - i16::from(still.after[edge]) > 40
                && i16::from(still.after[edge]) - i16::from(still.after[out]) > 30,
            "expected altered real edge, got {}→{}, outside {}→{}",
            still.before[edge],
            still.after[edge],
            still.before[out],
            still.after[out],
        );
        assert!(still.before[out].abs_diff(still.after[out]) <= 5);
        assert_eq!([before.clone(), after.clone()], snapshots);
        assert_eq!([fs::read(&a).unwrap(), fs::read(&b).unwrap()], source_bytes);
        let cancelled = render_transition_curve_ab(
            &tools,
            &before,
            &after,
            1,
            REVEAL_NODE,
            PublishedField::RevealFeather,
            500,
            &AtomicBool::new(true),
        )
        .unwrap_err();
        assert!(cancelled.to_string().contains("отменено"));
    }

    fn catalog_pulse(id: u64, peak_sample: u64) -> ImpactPulse {
        ImpactPulse {
            id,
            peak_sample,
            attack_samples: 0,
            hold_samples: 0,
            decay_samples: 1,
            intensity: 1.0,
            flash: 1.0,
            duck: 0.0,
        }
    }

    fn catalog_after(
        before: &Timeline,
        pulse: ImpactPulse,
        chroma: Option<crate::impact_v2::ImpactChroma>,
    ) -> Timeline {
        let mut after = before.clone();
        let mut all = before.impact_pulses.clone();
        all.push(pulse);
        let mut chromas = before.impact_chroma.clone();
        if let Some(chroma) = chroma {
            chromas.insert(pulse.id, chroma);
        }
        after.set_impact_state(all, chromas).unwrap();
        after
    }

    fn catalog_native(t: &mut Timeline, source_in: u64, frames: u64) {
        use crate::native_v1::{NativeClip, NativeV1};
        let native = NativeV1 {
            fps: t.base.fps,
            clips: vec![NativeClip {
                id: t.base.clips[0].id,
                gap: 0,
                source_in,
                source_out: source_in + frames,
            }],
        };
        native.apply_projection(t).unwrap();
        t.native_v1 = Some(native);
        t.validate().unwrap();
    }

    #[test]
    fn catalog_covers_actual_last_ordinal_and_stagger_without_guessing_ms() {
        use crate::impact_v2::{ImpactChroma, ImpactChromaDirection};
        let cancel = AtomicBool::new(false);
        for (fps, frames) in [(24, 2), (60, 2), (120, 1)] {
            let mut before = timeline(1_000);
            before.base.fps = fps;
            catalog_native(&mut before, 7, frames);
            // All chosen authoring shadows round down; the previous
            // Impact A/B floor would have hidden the last real frame.
            assert!(before.duration_ms() * u64::from(fps) / 1000 < frames);
            let end = (frames - 1) * u64::from(IMPACT_SAMPLE_RATE / fps);
            let after = catalog_after(&before, catalog_pulse(1, end), None);
            let (candidate, settings, frame) = catalog_comparison(&before, &after, 1, &cancel)
                .unwrap()
                .unwrap();
            assert_eq!((settings.fps, frame), (fps, frames - 1));
            assert_eq!(candidate, after);

            let mut before = timeline(1_000);
            before.base.fps = fps;
            let step = u64::from(IMPACT_SAMPLE_RATE / fps);
            let peak = step * 8;
            for (offset, expected) in [(-2 * step as i32, 6), (3 * step as i32, 11)] {
                let pulse = ImpactPulse {
                    flash: 0.0,
                    ..catalog_pulse(2, peak)
                };
                let after = catalog_after(
                    &before,
                    pulse,
                    Some(ImpactChroma {
                        amount: 7,
                        direction: ImpactChromaDirection::Right,
                        offset_samples: offset,
                    }),
                );
                let (_, _, frame) = catalog_comparison(&before, &after, 2, &cancel)
                    .unwrap()
                    .unwrap();
                assert_eq!(frame, expected);
            }
        }
    }

    #[test]
    fn catalog_compares_signed_chroma_and_rejects_unseen_or_shadowed_effects() {
        use crate::impact_v2::{ImpactChroma, ImpactChromaDirection};
        let mut before = timeline(1_000);
        let cancel = AtomicBool::new(false);
        let mut base = catalog_pulse(1, 400);
        base.flash = 0.0;
        base.hold_samples = 2_000;
        let right = ImpactChroma {
            amount: 6,
            direction: ImpactChromaDirection::Right,
            offset_samples: 0,
        };
        before = catalog_after(&before, base, Some(right));
        let pulse = ImpactPulse {
            flash: 0.0,
            ..catalog_pulse(2, 800)
        };
        let after = catalog_after(
            &before,
            pulse,
            Some(ImpactChroma {
                direction: ImpactChromaDirection::Left,
                ..right
            }),
        );
        // Equal opposite ramps resolve right, exactly as normal rendering.
        assert!(catalog_comparison(&before, &after, 2, &cancel)
            .unwrap_err()
            .to_string()
            .contains("нет видимого"));
        let after = catalog_after(
            &before,
            pulse,
            Some(ImpactChroma {
                amount: 7,
                direction: ImpactChromaDirection::Left,
                ..right
            }),
        );
        assert_eq!(
            catalog_comparison(&before, &after, 2, &cancel)
                .unwrap()
                .unwrap()
                .2,
            2
        );

        // The authored maximum is >=1 but both adjacent frames have
        // magnitude below 1, so no integer shift on any output frame.
        let before = timeline(1_000);
        let between = ImpactPulse {
            flash: 0.0,
            attack_samples: 210,
            decay_samples: 210,
            ..catalog_pulse(3, 600)
        };
        let after = catalog_after(&before, between, Some(right));
        assert!(catalog_comparison(&before, &after, 3, &cancel)
            .unwrap_err()
            .to_string()
            .contains("нет видимого"));
    }

    #[test]
    fn catalog_scores_existing_flash_at_shifted_exact_frames_and_retains_its_manual_offset() {
        use crate::impact_flash_offset::ImpactFlashOffset;

        let cancel = AtomicBool::new(false);
        let with_flash_offset = |mut t: Timeline, pulse: ImpactPulse, offset: i32| {
            t.set_impact_state_with_offsets(
                vec![pulse],
                BTreeMap::new(),
                BTreeMap::new(),
                BTreeMap::from([(pulse.id, ImpactFlashOffset::new(offset).unwrap())]),
            )
            .unwrap();
            t
        };

        let mut base = timeline(1_000);
        base.base.fps = 120;
        // Old current Flash now fully shadows the otherwise visible new
        // pulse at frame #1, although its authored marker is at #2.
        let before = with_flash_offset(base.clone(), catalog_pulse(1, 800), -400);
        let after = catalog_after(&before, catalog_pulse(2, 400), None);
        assert_eq!(before.impact_flash_offsets, after.impact_flash_offsets);
        assert!(catalog_comparison(&before, &after, 2, &cancel)
            .unwrap_err()
            .to_string()
            .contains("нет видимого"));

        // An existing 0.5 decay at #1 would mask an equally strong new
        // Flash, but it actually moved to #2 and no longer obscures #1.
        let prior = ImpactPulse {
            decay_samples: 2,
            ..catalog_pulse(1, 399)
        };
        let before = with_flash_offset(base, prior, 401);
        let new = ImpactPulse {
            flash: 0.5,
            ..catalog_pulse(2, 400)
        };
        let after = catalog_after(&before, new, None);
        let (candidate, _, first) = catalog_comparison(&before, &after, 2, &cancel)
            .unwrap()
            .unwrap();
        assert_eq!(first, 1);
        assert_eq!(candidate, after);
        assert_eq!(candidate.impact_flash_offsets, before.impact_flash_offsets);

        // Neither the catalogue nor the earlier ordinary Impact review
        // author/rewrite a surviving marker's manual Flash offset.
        let mut forbidden = after;
        forbidden.impact_flash_offsets.clear();
        assert!(catalog_comparison(&before, &forbidden, 2, &cancel).is_err());
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe for Impact review");
        assert!(
            render_impact_ab(&tools, &before, &forbidden, new.peak_sample, &cancel)
                .unwrap_err()
                .to_string()
                .contains("только изменения Impact")
        );
    }

    #[test]
    fn catalog_guards_detached_scope_and_audio_only_before_source_access() {
        let mut before = timeline(1_000);
        before.base.clips[0].volume = 0.0;
        let pulse = ImpactPulse {
            flash: 0.0,
            duck: 0.5,
            ..catalog_pulse(1, 1_000)
        };
        let after = catalog_after(&before, pulse, None);
        // An audio-only candidate is admitted without opening this fake source path.
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe for Impact review");
        let cancel = AtomicBool::new(false);
        assert!(
            render_impact_catalog_ab(&tools, &before, &after, 1, &cancel)
                .unwrap()
                .is_none()
        );
        assert!(
            render_impact_catalog_ab(&tools, &before, &after, 1, &AtomicBool::new(true))
                .unwrap_err()
                .to_string()
                .contains("отменено")
        );
        assert!(catalog_comparison(&before, &after, 2, &cancel).is_err());

        let mut changed = after.clone();
        changed.base.clips[0].volume = 0.5;
        assert!(catalog_comparison(&before, &changed, 1, &cancel).is_err());
        changed.base.clips[0].volume = -0.0;
        assert_eq!(after, changed);
        assert!(catalog_comparison(&before, &changed, 1, &cancel).is_err());
        let mut two = after.clone();
        two.impact_pulses.push(catalog_pulse(2, 2_000));
        assert!(catalog_comparison(&before, &two, 1, &cancel).is_err());
        assert!(catalog_comparison(
            &before,
            &catalog_after(&before, catalog_pulse(1, 48_000), None),
            1,
            &cancel
        )
        .is_err());

        // An old pulse or its Chroma payload is not part of this edit.
        let old = catalog_after(&before, catalog_pulse(9, 4_000), None);
        let mut new = catalog_after(&old, pulse, None);
        new.impact_pulses
            .iter_mut()
            .find(|p| p.id == 9)
            .unwrap()
            .flash = 0.5;
        assert!(catalog_comparison(&old, &new, 1, &cancel).is_err());
    }

    #[test]
    fn catalog_ab_renders_real_native_last_flash_or_staggered_chroma() {
        use crate::impact_v2::{ImpactChroma, ImpactChromaDirection};
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe for Impact review");
        let dir = tempfile::tempdir().unwrap();
        for fps in [24, 60, 120] {
            let path = dir.path().join(format!("exact-{fps}.mp4"));
            let source =
                format!("nullsrc=s=96x64:r={fps}:d=1,geq=lum=100:cb='if(lt(X,W/2),197,57)':cr=128");
            let encoded = crate::media::command(tools.ffmpeg())
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-filter_threads",
                    "1",
                    "-f",
                    "lavfi",
                    "-i",
                    &source,
                    "-c:v",
                    "libx264",
                    "-threads",
                    "1",
                    "-pix_fmt",
                    "yuv420p",
                    "-video_track_timescale",
                    "120000",
                ])
                .arg(&path)
                .output()
                .unwrap();
            assert!(
                encoded.status.success(),
                "{}",
                String::from_utf8_lossy(&encoded.stderr)
            );
            let before_bytes = fs::read(&path).unwrap();
            let mut before = timeline(1_000);
            before.base.width = 96;
            before.base.height = 64;
            before.base.fps = fps;
            before.base.clips[0].media = tools.probe(&path).unwrap();
            let step = u64::from(IMPACT_SAMPLE_RATE / fps);
            let (pulse, chroma, frame) = if fps == 120 {
                catalog_native(&mut before, 7, 1);
                (catalog_pulse(10, 0), None, 0)
            } else {
                catalog_native(&mut before, 7, 2);
                let (peak, offset, frame) = if fps == 24 {
                    (step, -(step as i32), 0)
                } else {
                    (0, step as i32, 1)
                };
                (
                    ImpactPulse {
                        flash: 0.0,
                        ..catalog_pulse(10, peak)
                    },
                    Some(ImpactChroma {
                        amount: 8,
                        direction: ImpactChromaDirection::Right,
                        offset_samples: offset,
                    }),
                    frame,
                )
            };
            let after = catalog_after(&before, pulse, chroma);
            let shown =
                render_impact_catalog_ab(&tools, &before, &after, 10, &AtomicBool::new(false))
                    .unwrap()
                    .unwrap();
            assert_eq!(
                (shown.width, shown.height, shown.fps, shown.frame),
                (96, 64, fps, frame)
            );
            assert_eq!(shown.before.len(), 96 * 64 * 4);
            assert_eq!(shown.after.len(), shown.before.len());
            let sample = (32 * 96 + 52) * 4;
            if chroma.is_some() {
                assert!(
                    shown.after[sample + 2].saturating_sub(shown.before[sample + 2]) > 60,
                    "Chroma blue {} -> {}",
                    shown.before[sample + 2],
                    shown.after[sample + 2]
                );
            } else {
                assert!(
                    shown.after[sample].saturating_sub(shown.before[sample]) > 30,
                    "Flash red {} -> {}",
                    shown.before[sample],
                    shown.after[sample]
                );
            }
            assert_eq!(fs::read(&path).unwrap(), before_bytes);
            assert!(before.impact_pulses.is_empty());
        }
    }

    #[test]
    fn oversized_review_refuses_before_io() {
        assert!(comparison_settings(&timeline(30_001), 10_000).is_err());
        let mut t = timeline(2_000);
        t.base.fps = 48;
        assert!(comparison_settings(&t, 10_000).is_err());
        let original = t.base.clips[0].clone();
        t.base.clips.extend(std::iter::repeat_n(original, 40));
        assert!(comparison_settings(&t, 10_000).is_err());
    }
}
