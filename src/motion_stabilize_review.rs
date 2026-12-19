//! No editor mutation here: a detached same-original stabilization review.
//! Both displayed images are physical ordinals from the shipped compositor.

use crate::{
    compose::canonical_program_frames,
    impact_catalog_draft::catalog_snapshot_digest,
    impact_preview::{render_stabilize_stills, ImpactAbFrame},
    media::MediaTools,
    media_relink_source::{measure_relink_source, RelinkWitness},
    motion_stabilize::{validate_scope, StabilizeBinding},
    motion_stabilize_source::{analyze_stabilize, StabilizeSourceWitness},
    timeline::Timeline,
    track_locks::{authorize_edit, Lane},
};
use anyhow::{ensure, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};

pub struct StabilizeReview {
    pub binding: StabilizeBinding,
    /// A: original. B: corrected. Same authored raster and zero-based ordinal.
    pub frame: ImpactAbFrame,
    reviewed_edit: String,
    // The public fields are for display. Recheck the exact approved data
    // before consuming a review, even if a caller modified those fields.
    measured: StabilizeBinding,
    video: StabilizeSourceWitness,
    audio: Option<RelinkWitness>,
}

impl StabilizeReview {
    /// Cheap original identity check; doesn't measure or encode again. The
    /// caller also binds the result to its exact edit/selection/request.
    pub fn revalidate(&self) -> Result<()> {
        ensure!(
            self.binding == self.measured,
            "Параметры стабилизации изменились после сравнения; проверьте снова"
        );
        revalidate_sources(&self.video, self.audio.as_ref())
    }

    /// Bind an Apply to the exact authored timeline, not just to the same
    /// filename or a coincidentally reused clip ID. Path spelling and all
    /// relevant serialized parameters participate in the comparison.
    pub fn revalidate_for(&self, current: &Timeline) -> Result<()> {
        ensure!(
            catalog_snapshot_digest(current)? == self.reviewed_edit,
            "Монтаж изменился после сравнения стабилизации; проверьте снова"
        );
        ensure!(
            !current.track_locks.is_edit_locked(Lane::V1),
            "Снимите блокировку V1 перед применением стабилизации"
        );
        self.revalidate()
    }
}

/// Review a fresh, confidence-gated correction of the selected whole V1.
/// The exact same production filters, clock and audio configuration are
/// used for A and B apart from the candidate stabilization channel.
pub fn prepare_motion_stabilize_review(
    tools: &MediaTools,
    before: &Timeline,
    strength_permille: u16,
    max_crop_permille: u16,
    cancel: &AtomicBool,
) -> Result<StabilizeReview> {
    check_cancel(cancel)?;
    ensure!(
        !before.track_locks.is_edit_locked(Lane::V1),
        "Снимите блокировку V1 перед проверкой стабилизации"
    );
    let edit = catalog_snapshot_digest(before)?;
    before.validate()?;
    let frames = validate_scope(before)?;
    ensure!(
        canonical_program_frames(before)? == frames,
        "Границы Program не совпадают с исходным кадровым диапазоном"
    );
    let audio = before
        .audio
        .first()
        .filter(|a| a.path.as_os_str() != before.base.clips[0].media.path.as_os_str())
        .map(|a| -> Result<_> {
            let original = measure_relink_source(&a.path, cancel)
                .context("Не удалось подтвердить отдельный оригинал звука A1")?;
            let (path, _, duration) = tools.audio_index_cancelable(&a.path, cancel)?;
            ensure!(
                path.as_os_str() == a.path.as_os_str()
                    && original.path().as_os_str() == a.path.as_os_str()
                    && duration == a.source_duration_ms
                    && a.out_ms <= duration,
                "Исходный поток или длительность A1 не совпали с монтажом"
            );
            original.revalidate()?;
            Ok(original)
        })
        .transpose()?;
    let analysis = analyze_stabilize(tools, before, strength_permille, max_crop_permille, cancel)
        .context("Не удалось получить надёжное движение фона того же оригинала")?;
    let binding = analysis.binding;
    let witness = analysis.witness;
    let plan = binding.plan()?;
    ensure!(
        u64::try_from(plan.offsets.len())? == frames && plan.strongest_frame < frames,
        "Стабилизация не покрывает все исходные кадры Program"
    );
    ensure!(
        before.motion_stabilize.as_ref() != Some(&binding),
        "Эти параметры стабилизации уже применены"
    );

    let mut original = before.clone();
    original.set_motion_stabilize(None)?;
    let mut candidate = before.clone();
    candidate.set_motion_stabilize(Some(binding.clone()))?;
    candidate.validate()?;
    authorize_edit(before, &candidate)?;
    ensure!(
        canonical_program_frames(&original)? == frames
            && canonical_program_frames(&candidate)? == frames,
        "При подготовке сравнения изменились границы Program"
    );
    let check = || revalidate_sources(&witness, audio.as_ref());
    check()?;
    let frame = render_stabilize_stills(
        tools,
        &original,
        &candidate,
        plan.strongest_frame,
        frames,
        cancel,
        check,
    )
    .context("Не удалось сравнить исходный и стабилизированный кадр Program")?;
    let measured = binding.clone();
    let result = StabilizeReview {
        binding,
        frame,
        reviewed_edit: edit,
        measured,
        video: witness,
        audio,
    };
    result.revalidate_for(before)?;
    check_cancel(cancel)?;
    Ok(result)
}

fn revalidate_sources(
    video: &StabilizeSourceWitness,
    separate_audio: Option<&RelinkWitness>,
) -> Result<()> {
    video
        .revalidate()
        .context("Оригинал V1 изменился после проверки стабилизации")?;
    if let Some(audio) = separate_audio {
        audio
            .revalidate()
            .context("Отдельный исходник A1 изменился после проверки стабилизации")?;
    }
    Ok(())
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Acquire),
        "Проверка стабилизации отменена"
    );
    Ok(())
}
