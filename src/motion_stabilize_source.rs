//! Strict live-original measurement and recheck for Motion DNA Stabilize V1.
//! The existing whole-file witness proves live identity and bytes, and the
//! existing selected-CFR proof verifies the real original image clock.

use crate::{
    foundation::clock::FrameRate,
    media::MediaTools,
    media_relink_identity::RelinkFingerprint,
    media_relink_source::{measure_relink_source_limited, RelinkWitness},
    model::Media,
    motion_dna_similarity_fit::fit_stabilize_perimeter_pair,
    motion_stabilize::{validate_scope, StabilizeBinding, MAX_STABILIZE_SOURCE_BYTES},
    motion_stabilize_decode::{self, Raster, Source},
    precision_probe::{authenticate_stabilize, VerifiedCfrSource},
    timeline::Timeline,
};
use anyhow::{ensure, Context, Result};
use std::{
    fs,
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Debug)]
pub struct StabilizeSourceWitness {
    whole: RelinkWitness,
    cfr: VerifiedCfrSource,
}

impl StabilizeSourceWitness {
    /// Metadata-only late check. It is not a permanent file lease.
    pub fn revalidate(&self) -> Result<()> {
        self.whole
            .revalidate()
            .context("Оригинал стабилизации изменился после проверки файла")?;
        self.cfr
            .revalidate()
            .context("Физический видеопоток стабилизации изменился после проверки")
    }

    pub fn revalidate_media(&self, media: &Media) -> Result<()> {
        self.whole
            .revalidate()
            .context("Оригинал стабилизации изменился после проверки файла")?;
        self.cfr
            .revalidate_media(media)
            .context("Композитор выбрал другой оригинал стабилизации")
    }

    pub fn streams(&self) -> (u32, Option<u32>) {
        self.cfr.streams()
    }
}

#[derive(Debug)]
pub struct StabilizeAnalysis {
    pub binding: StabilizeBinding,
    pub witness: StabilizeSourceWitness,
}

/// Measure each actual source image against the first physical luma
/// plane, with no interpolation or inherited 12 Hz samples.
pub fn analyze_stabilize(
    tools: &MediaTools,
    current: &Timeline,
    strength_permille: u16,
    max_crop_permille: u16,
    cancel: &AtomicBool,
) -> Result<StabilizeAnalysis> {
    check_cancel(cancel)?;
    ensure!(
        (1..=1000).contains(&strength_permille) && (20..=200).contains(&max_crop_permille),
        "Проверьте силу 1–1000 ‰ и предел обрезки 20–200 ‰ стабилизации"
    );
    let frames = validate_scope(current)?;
    let (width, height, fps) = (current.base.width, current.base.height, current.base.fps);
    let raster = Raster::contain(width, height)?;
    let witness = prove(tools, current, frames, None, cancel)?;
    let (count, step_ticks, time_base) = witness
        .cfr
        .decoded_timing()
        .context("Нет доказанного физического такта стабилизации")?;
    let count = usize::try_from(count)?;
    let mut vectors_q4 = Vec::with_capacity(count);
    vectors_q4.push([0, 0]);
    let mut min_confidence_permille = 1000;
    witness.revalidate()?;
    motion_stabilize_decode::scan(
        tools,
        Source {
            path: witness.cfr.path(),
            stream: witness.streams().0,
            fps,
            frames: count,
            step_ticks,
            time_base,
        },
        raster,
        cancel,
        |n, first, picture, stop| {
            let context = || {
                format!(
                    "Физический кадр №{n}: стабилизация не подтвердила фон относительно кадра №0"
                )
            };
            let ([x, y], confidence) =
                fit_stabilize_perimeter_pair(raster.width, raster.height, first, picture, stop)
                    .with_context(context)?;
            vectors_q4.push([
                quarter_pixels(x, width, raster.width).with_context(context)?,
                quarter_pixels(y, height, raster.height).with_context(context)?,
            ]);
            // Report the observed worst pair conservatively, never round
            // an under-threshold confidence up into acceptance.
            let measured = (f64::from(confidence) * 1000.0).floor() as u16;
            min_confidence_permille = min_confidence_permille.min(measured);
            Ok(())
        },
    )?;
    check_cancel(cancel)?;
    witness.revalidate_media(&current.base.clips[0].media)?;
    let binding = StabilizeBinding::new(
        current.base.clips[0].id,
        fps,
        width,
        height,
        witness.whole.fingerprint().clone(),
        vectors_q4,
        min_confidence_permille,
        strength_permille,
        max_crop_permille,
    )?;
    check_cancel(cancel)?;
    Ok(StabilizeAnalysis { binding, witness })
}

/// Reopen the current named original, compare the exact whole-file SHA/size
/// with the installed binding, and re-prove the selected media profile.
/// No motion estimator or analysis stream runs for this call.
pub fn verify_stabilize_source(
    tools: &MediaTools,
    timeline: &Timeline,
    binding: &StabilizeBinding,
    cancel: &AtomicBool,
) -> Result<StabilizeSourceWitness> {
    check_cancel(cancel)?;
    let frames = validate_scope(timeline)?;
    binding.validate()?;
    ensure!(
        binding.clip_id == timeline.base.clips[0].id
            && binding.fps == timeline.base.fps
            && binding.width == timeline.base.width
            && binding.height == timeline.base.height
            && binding.vectors_q4.len() as u64 == frames,
        "Клипы, геометрия или кадровый такт изменились после анализа стабилизации"
    );
    prove(tools, timeline, frames, Some(&binding.source), cancel)
}

fn prove(
    tools: &MediaTools,
    timeline: &Timeline,
    frames: u64,
    expected: Option<&RelinkFingerprint>,
    cancel: &AtomicBool,
) -> Result<StabilizeSourceWitness> {
    check_cancel(cancel)?;
    let media = &timeline.base.clips[0].media;
    let metadata = fs::symlink_metadata(&media.path).context("Оригинал стабилизации недоступен")?;
    ensure!(
        metadata.is_file() && (1..=MAX_STABILIZE_SOURCE_BYTES).contains(&metadata.len()),
        "Стабилизация требует обычный локальный MP4/MOV не более 64 МиБ, без ссылок"
    );
    let whole = measure_relink_source_limited(&media.path, cancel, MAX_STABILIZE_SOURCE_BYTES)
        .context("Не удалось проверить целиком оригинал стабилизации")?;
    ensure!(
        whole.path().as_os_str() == media.path.as_os_str()
            && whole.fingerprint().bytes <= MAX_STABILIZE_SOURCE_BYTES,
        "Стабилизация требует прямой канонический путь к оригиналу не более 64 МиБ"
    );
    if let Some(expected) = expected {
        ensure!(
            whole.fingerprint() == expected,
            "Содержимое оригинала не совпало с измеренной стабилизацией; требуется новый анализ"
        );
    }
    whole.revalidate()?;
    check_cancel(cancel)?;
    let fps = timeline.base.fps;
    let cfr = authenticate_stabilize(tools, media, FrameRate::new(fps, 1)?, cancel)
        .context("Не подтверждён точный H.2648 TV/BT.709 исходник стабилизации")?;
    ensure!(
        cfr.path().as_os_str() == whole.path().as_os_str()
            && cfr.integer_fps() == fps
            && cfr
                .decoded_timing()
                .is_some_and(|(count, _, _)| count == frames),
        "Выбранный оригинал или физическое число кадров не совпали с Program"
    );
    ensure!(
        cfr.decoded_raster() == Some((timeline.base.width, timeline.base.height)),
        "Реальный растр оригинала стабилизации должен точно совпадать с холстом Program"
    );
    let witness = StabilizeSourceWitness { whole, cfr };
    witness.revalidate_media(media)?;
    check_cancel(cancel)?;
    Ok(witness)
}

fn quarter_pixels(analysis: f64, original: u32, raster: u32) -> Result<i16> {
    let q4 = (analysis * f64::from(original) * 4.0 / f64::from(raster)).round();
    ensure!(
        q4.is_finite() && q4.abs() <= 4.0 * f64::from(original) && q4.abs() <= f64::from(i16::MAX),
        "Измеренное смещение вышло за границы растра стабилизации"
    );
    Ok(q4 as i16)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Анализ происхождения кадров стабилизации отменён"
    );
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::media::command;

    #[test]
    fn quarter_pixels_are_signed_ties_away_and_converted_per_actual_axis() -> Result<()> {
        assert_eq!(quarter_pixels(0.125, 320, 320)?, 1);
        assert_eq!(quarter_pixels(-0.125, 320, 320)?, -1);
        assert_eq!(quarter_pixels(1.5625, 720, 180)?, 25);
        assert!(quarter_pixels(f64::NAN, 720, 180).is_err());
        assert!(quarter_pixels(320.5, 320, 320).is_err());
        Ok(())
    }

    #[test]
    fn exact_portrait_has_its_own_symmetric_proof_without_widening_sdr_lut() -> Result<()> {
        let tools = MediaTools::discover()?;
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("portrait native original.mp4");
        let o = command(tools.ffmpeg())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=gray:s=720x1280:r=24:d=0.5",
                "-vf",
                "setsar=1",
                "-c:v",
                "libx264",
                "-threads:v",
                "1",
                "-qp",
                "0",
                "-bf",
                "0",
                "-pix_fmt",
                "yuv420p",
                "-x264-params",
                "colorprim=bt709:transfer=bt709:colormatrix=bt709:fullrange=off",
                "-video_track_timescale",
                "120000",
                "-movflags",
                "+write_colr",
            ])
            .arg(&source)
            .output()?;
        ensure!(
            o.status.success(),
            "portrait fixture: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        let m = tools.probe(&source)?;
        let cancel = AtomicBool::new(false);
        let rate = FrameRate::new(24, 1)?;
        let actual = authenticate_stabilize(&tools, &m, rate, &cancel)?;
        assert_eq!(actual.decoded_raster(), Some((720, 1280)));
        assert_eq!(
            actual
                .decoded_timing()
                .map(|(count, step, _)| (count, step)),
            Some((12, 5000))
        );
        let legacy =
            crate::precision_probe::authenticate_sdr_lut(&tools, &m, rate, &cancel).unwrap_err();
        assert!(format!("{legacy:#}").contains("1920×1080"), "{legacy:#}");
        actual.revalidate_media(&m)?;
        Ok(())
    }

    #[test]
    fn runtime_verifies_flat_physical_source_without_rematching_and_relocation_reproves(
    ) -> Result<()> {
        let tools = MediaTools::discover()?;
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("flat native source.mp4");
        let output = command(tools.ffmpeg())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=gray:s=96x80:r=24:d=0.5",
                "-vf",
                "setsar=1",
                "-c:v",
                "libx264",
                "-threads:v",
                "1",
                "-qp",
                "0",
                "-bf",
                "0",
                "-pix_fmt",
                "yuv420p",
                "-x264-params",
                "colorprim=bt709:transfer=bt709:colormatrix=bt709:fullrange=off",
                "-video_track_timescale",
                "120000",
                "-movflags",
                "+write_colr",
            ])
            .arg(&source)
            .output()?;
        ensure!(
            output.status.success(),
            "fixture: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut t = Timeline::default();
        (t.base.width, t.base.height, t.base.fps) = (96, 80, 24);
        let id = t.append_video(tools.probe(&source)?)?;
        let enable = AtomicBool::new(false);
        let refused = analyze_stabilize(&tools, &t, 1000, 120, &enable).unwrap_err();
        assert!(
            format!("{refused:#}").contains("Физический кадр №1")
                && format!("{refused:#}").contains("Не совпали независимые участки"),
            "{refused:#}"
        );
        assert!(analyze_stabilize(&tools, &t, 1000, 120, &AtomicBool::new(true)).is_err());

        // Runtime authenticates a persisted receipt; it does not try to
        // reproduce the model's offsets from pixels. The controlled API
        // fixture deliberately supplies a valid typed nonzero plan.
        let measured = measure_relink_source_limited(&source, &enable, MAX_STABILIZE_SOURCE_BYTES)?;
        let mut vectors = vec![[8, 0]; 12];
        vectors[0] = [0, 0];
        let binding = StabilizeBinding::new(
            id,
            24,
            96,
            80,
            measured.fingerprint().clone(),
            vectors,
            700,
            1000,
            120,
        )?;
        let old = verify_stabilize_source(&tools, &t, &binding, &enable)?;
        assert_eq!(old.streams(), (0, None));
        old.revalidate_media(&t.base.clips[0].media)?;
        let relocated = temp.path().join("relocated same original.mp4");
        fs::copy(&source, &relocated)?;
        fs::remove_file(&source)?;
        assert!(old.revalidate().is_err());
        t.base.clips[0].media = tools.probe(&relocated)?;
        let current = verify_stabilize_source(&tools, &t, &binding, &enable)?;
        current.revalidate()?;
        // Harmless appended bytes preserve the playable video and duration
        // but must invalidate the persisted whole-byte content fingerprint.
        use std::{fs::OpenOptions, io::Write};
        OpenOptions::new()
            .append(true)
            .open(&relocated)?
            .write_all(b"changed")?;
        assert!(current.revalidate().is_err());
        let err = verify_stabilize_source(&tools, &t, &binding, &enable).unwrap_err();
        assert!(
            format!("{err:#}").contains("Содержимое оригинала не совпало"),
            "{err:#}"
        );
        Ok(())
    }
}
