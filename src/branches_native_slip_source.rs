//! Live source proof for a single supported Native Slip review.
//!
//! The file witness is deliberately not persisted. It certifies the
//! currently selected original on the existing physical CFR path, not
//! the past contents of a file referenced by an archived branch.

use crate::{
    branches_native_slip::NativeSlipReview,
    foundation::clock::FrameRate,
    media::MediaTools,
    precision_probe::{authenticate_cached, VerifiedCfrSource},
};
use anyhow::{ensure, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug)]
pub struct NativeSlipSourceWitness {
    original: VerifiedCfrSource,
    review_digests: [String; 3],
    clip_id: u64,
    required_end: u64,
}

impl NativeSlipSourceWitness {
    /// Check both the exact saved review context and the same live
    /// file just before a candidate/safety snapshot can be published.
    /// This is a metadata/file-identity check, not another decode.
    pub fn revalidate(&self, review: &NativeSlipReview) -> Result<()> {
        ensure!(
            self.clip_id == review.clip_id()
                && self.required_end == review.max_source_out()
                && self.original.integer_fps() == review.fps()
                && review
                    .source_proof_binding()
                    .into_iter()
                    .zip(&self.review_digests)
                    .all(|(expected, saved)| expected == saved.as_str()),
            "Проверка исходника относится к другому сравнению Native Slip"
        );
        self.original
            .revalidate_media(review.media())
            .context("Исходник Native Slip изменился после проверки")
    }
}

/// Verify actual zero-origin local MP4/MOV CFR and the exact selected
/// embedded streams. All three Source OUTs must fit the same proved
/// count of physical decoded pictures. A separate soundtrack is not read
/// or changed by this selected V1 source check.
pub fn verify_native_branch_slip_source(
    tools: &MediaTools,
    review: &NativeSlipReview,
    cancel: &AtomicBool,
) -> Result<NativeSlipSourceWitness> {
    check_cancel(cancel)?;
    let fps = review.fps();
    ensure!(
        matches!(fps, 24 | 60 | 120),
        "Для проверки исходника Native Slip нужно 24, 60 или 120 FPS"
    );
    let selected = review.media();
    ensure!(
        !selected.has_audio,
        "Native Slip между ветками требует V1 без выбранного встроенного звука"
    );
    let original = authenticate_cached(tools, selected, FrameRate::new(fps, 1)?, cancel)
        .context("Не подтверждён физический исходник Native Slip без встроенного звука")?;
    let (decoded, step_ticks, time_base) = original
        .decoded_timing()
        .context("Нет подтверждённого кадрового такта исходника Native Slip")?;
    let (width, height) = original
        .decoded_raster()
        .context("Нет подтверждённого растра исходника Native Slip")?;
    ensure!(
        original.streams().1.is_none(),
        "У проверенного исходника Native Slip есть выбранный встроенный звук"
    );
    ensure!(
        width > 0
            && height > 0
            && step_ticks > 0
            && u128::from(step_ticks) * u128::from(time_base.numerator()) * u128::from(fps)
                == u128::from(time_base.denominator()),
        "Фактический растр или кадровый такт исходника Native Slip не совпадает с проектом"
    );
    let required_end = review.max_source_out();
    ensure!(
        (1..=decoded).contains(&required_end),
        "Граница Source OUT Native Slip выходит за пределы физически декодированных кадров"
    );
    let witness = NativeSlipSourceWitness {
        original,
        review_digests: review.source_proof_binding().map(str::to_owned),
        clip_id: review.clip_id(),
        required_end,
    };
    witness.revalidate(review)?;
    check_cancel(cancel)?;
    Ok(witness)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Проверка исходника Native Slip отменена"
    );
    Ok(())
}
