//! Held original for a detached sibling comparison of one Frame Echo end key.
//!
//! This proves one current named file, not what a saved revision historically
//! contained. The exact current timeline is guarded before opening any media.

use crate::{
    branches_echo_end::{EchoEndChoice, EchoEndReview},
    compose::{verify_temporal_frame_echo_clip, TemporalReverseWitness},
    media::MediaTools,
    media_relink_source::{measure_relink_source, RelinkWitness},
    timeline::Timeline,
};
use anyhow::{ensure, Context, Result};
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Debug)]
pub struct EchoEndSourceWitness {
    review: EchoEndReview,
    original: RelinkWitness,
    echo: TemporalReverseWitness,
}

impl EchoEndSourceWitness {
    /// Validate the detached review and both held live file proofs before
    /// commit/publication. No media bytes are read again, and this is not a
    /// filesystem lock. BranchStore separately binds the live Current and
    /// the named immutable revision files.
    pub fn revalidate(&self, review: &EchoEndReview) -> Result<()> {
        let selected = review.source_path().as_os_str();
        ensure!(
            &self.review == review
                && self.review.source_path().as_os_str() == selected
                && self.original.path().as_os_str() == selected,
            "Проверка исходника относится к другому сравнению конца эха кадров"
        );
        self.echo
            .revalidate()
            .context("Физический исходник эха кадров изменился после проверки")?;
        self.original
            .revalidate()
            .context("Локальный оригинал эха кадров изменился после проверки")
    }
}

/// Check the exact live Current, the full selected V1 file, and the same
/// active Echo source profile/path used by the renderer. The existing
/// whole-file witness admits direct local originals up to 256 MiB (no
/// aliases or, on Unix, multiple hard links). No A1, alternate locator,
/// project file, historical source content, or output is read or changed.
pub fn verify_echo_end_source(
    tools: &MediaTools,
    review: &EchoEndReview,
    current: &Timeline,
    cancel: &AtomicBool,
) -> Result<EchoEndSourceWitness> {
    verify_with(
        tools,
        review,
        current,
        cancel,
        measure_relink_source,
        verify_temporal_frame_echo_clip,
    )
}

fn verify_with(
    tools: &MediaTools,
    review: &EchoEndReview,
    current: &Timeline,
    cancel: &AtomicBool,
    measure: impl FnOnce(&Path, &AtomicBool) -> Result<RelinkWitness>,
    verify_echo: impl FnOnce(&MediaTools, &Timeline, u64, &AtomicBool) -> Result<TemporalReverseWitness>,
) -> Result<EchoEndSourceWitness> {
    check_cancel(cancel)?;
    ensure!(
        review
            .stage(current, EchoEndChoice::KeepCurrent)
            .context("Текущий таймлайн не совпадает с просмотренной веткой конца эха")?
            .is_none(),
        "Проверка текущей ветки не должна создавать изменения"
    );
    let path = review.source_path();
    ensure!(
        path.is_absolute()
            && matches!(current.base.clips.as_slice(), [clip]
                if clip.id == review.clip_id()
                    && clip.media.path.as_os_str() == path.as_os_str()),
        "Проверка конца эха требует ровно один исходный клип V1 по точному пути"
    );
    check_cancel(cancel)?;
    let original = measure(path, cancel)
        .context("Не подтверждён локальный оригинал эха кадров (не более 256 МиБ, без ссылок)")?;
    check_cancel(cancel)?;
    ensure!(
        original.path().as_os_str() == path.as_os_str(),
        "Путь оригинала эха должен совпадать с проверенным каноническим путём"
    );
    original
        .revalidate()
        .context("Оригинал эха изменился перед проверкой кадров")?;
    check_cancel(cancel)?;
    let echo = verify_echo(tools, current, review.clip_id(), cancel)
        .context("Не подтверждён оригинал и кадровый диапазон активного эха")?;
    check_cancel(cancel)?;
    let witness = EchoEndSourceWitness {
        review: review.clone(),
        original,
        echo,
    };
    witness.revalidate(review)?;
    check_cancel(cancel)?;
    Ok(witness)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Проверка исходника конца эха кадров отменена"
    );
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::{
        catalog_assets::sha256_hex,
        media::command,
        temporal_brush::{
            frame_echo_frame_shadow_with_ramp, BrushPoint, TemporalMode, TemporalStroke,
        },
    };
    use std::fs;

    fn fixture(tools: &MediaTools, path: &Path) -> (Timeline, u64) {
        let output = command(tools.ffmpeg())
            .args([
                "-v",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=96x54:rate=24:duration=1.5",
                "-vf",
                "setsar=1",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-threads:v",
                "1",
                "-x264-params",
                "colorprim=bt709:transfer=bt709:colormatrix=bt709:fullrange=off",
                "-video_track_timescale",
                "120000",
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+write_colr",
            ])
            .arg(path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut current = Timeline::default();
        (current.base.width, current.base.height, current.base.fps) = (96, 54, 24);
        let clip_id = current.append_video(tools.probe(path).unwrap()).unwrap();
        current.trim_video(0, 250, 1_250).unwrap();
        let (start_ms, end_ms) =
            frame_echo_frame_shadow_with_ramp(24, 7, 18, 1, 150, Some(1000)).unwrap();
        current
            .set_temporal_strokes(
                clip_id,
                vec![TemporalStroke {
                    id: 1,
                    start_ms,
                    end_ms,
                    mode: TemporalMode::FrameEcho {
                        fps: 24,
                        start_frame: 7,
                        end_frame: 18,
                        delay_frames: 1,
                        mix_permille: 150,
                        mix_end_permille: Some(1000),
                    },
                    points: vec![BrushPoint { x: 0.5, y: 0.5 }],
                    radius: 0.22,
                    feather: 0.35,
                    strength: 0.8,
                }],
            )
            .unwrap();
        (current, clip_id)
    }

    fn review(current: &Timeline, clip_id: u64, new_end: u16) -> EchoEndReview {
        let mut incoming = current.clone();
        let mut stroke = current.temporal_strokes_for(clip_id)[0].clone();
        let TemporalMode::FrameEcho {
            mix_end_permille, ..
        } = &mut stroke.mode
        else {
            panic!("expected authored ramp");
        };
        *mix_end_permille = Some(new_end);
        incoming
            .set_temporal_strokes(clip_id, vec![stroke])
            .unwrap();
        EchoEndReview::new(current, current, &incoming, clip_id).unwrap()
    }

    #[test]
    fn real_echo_source_witness_binds_review_and_rejects_replaced_identical_bytes() {
        let tools = MediaTools::discover().unwrap();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("Оригинал для эха.mp4");
        let (current, clip_id) = fixture(&tools, &path);
        let comparison = review(&current, clip_id, 300);
        let run = AtomicBool::new(false);
        let witness = verify_echo_end_source(&tools, &comparison, &current, &run).unwrap();
        let original_bytes = fs::read(&path).unwrap();
        assert_eq!(
            witness.original.fingerprint().sha256,
            sha256_hex(&original_bytes)
        );
        witness.revalidate(&comparison.clone()).unwrap();
        assert!(witness.revalidate(&review(&current, clip_id, 400)).is_err());

        let replacement = root.path().join("Побайтная копия.mp4");
        fs::write(&replacement, &original_bytes).unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), original_bytes);
        assert!(witness.revalidate(&comparison).is_err());
    }

    #[test]
    fn stale_current_and_cancellation_stop_before_the_next_media_step() {
        let tools = MediaTools::discover().unwrap();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("Echo.mp4");
        let (current, clip_id) = fixture(&tools, &path);
        let comparison = review(&current, clip_id, 300);
        let mut stale = current.clone();
        stale.base.width += 2;
        let run = AtomicBool::new(false);
        assert!(verify_with(
            &tools,
            &comparison,
            &stale,
            &run,
            |_, _| panic!("stale Current must not open the original"),
            |_, _, _, _| panic!("stale Current must not decode"),
        )
        .is_err());
        assert!(verify_with(
            &tools,
            &comparison,
            &current,
            &AtomicBool::new(true),
            |_, _| panic!("pre-canceled proof must not open the original"),
            |_, _, _, _| panic!("pre-canceled proof must not decode"),
        )
        .is_err());
        assert!(verify_with(
            &tools,
            &comparison,
            &current,
            &run,
            |path, stop| {
                let held = measure_relink_source(path, stop)?;
                run.store(true, Ordering::Relaxed);
                Ok(held)
            },
            |_, _, _, _| panic!("canceled hash result must not start a decode"),
        )
        .is_err());

        run.store(false, Ordering::Relaxed);
        assert!(verify_with(
            &tools,
            &comparison,
            &current,
            &run,
            |path, stop| {
                let held = measure_relink_source(path, stop)?;
                let replacement = root.path().join("Replaced.mp4");
                fs::copy(path, &replacement)?;
                fs::rename(replacement, path)?;
                Ok(held)
            },
            |_, _, _, _| panic!("a replaced name must not start a decode under the old review"),
        )
        .is_err());
    }
}
