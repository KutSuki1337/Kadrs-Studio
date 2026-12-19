//! Live selected originals and a real physical Program still for one
//! Branches Impact X sibling review. This is not a historical media digest
//! or simultaneous filesystem lock; BranchStore separately binds snapshots.

use crate::{
    branches_impact_x::{ImpactXChoice, ImpactXReview},
    compose::{canonical_program_frames, impact_x_plan},
    impact_preview::{render_impact_x_sibling_stills, ImpactAbFrame},
    impact_x_render::strongest_difference_frame,
    impact_x_source::{self, Witness},
    media::MediaTools,
    media_relink_source::{measure_relink_source, RelinkWitness},
    timeline::Timeline,
};
use anyhow::{ensure, Context, Result};
use std::{
    fs,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

const MAX_VIDEO_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug)]
enum AudioOriginal {
    SameFileAsVideo,
    Separate(RelinkWitness),
}

#[derive(Debug)]
enum Comparison {
    KeepOnly,
    SameSchedule,
    Rendered(ImpactAbFrame),
}

#[derive(Debug)]
pub struct ImpactXSourceWitness {
    review: ImpactXReview,
    original: RelinkWitness,
    audio: Option<AudioOriginal>,
    video: Witness,
    comparison: Comparison,
}

impl ImpactXSourceWitness {
    /// Actual, ordinary-renderer pixels at the exact same physical ordinal;
    /// absent for conflicts, no-op/Keep, and identical quantized schedules.
    pub fn frame(&self) -> Option<&ImpactAbFrame> {
        match &self.comparison {
            Comparison::Rendered(frame) => Some(frame),
            _ => None,
        }
    }

    /// The authored values are different, but produce the same physical
    /// displacement on every frame at the authored raster. Keep is still
    /// available with this live receipt, but Take is never authorized.
    pub fn same_quantized_schedule(&self) -> bool {
        matches!(self.comparison, Comparison::SameSchedule)
    }

    /// Cheap late check of the exact review and held named sources. Never
    /// rereads content, follows links, or claims to prove historical files.
    pub fn revalidate(&self, review: &ImpactXReview) -> Result<()> {
        ensure!(
            &self.review == review
                && same_path(self.original.path(), review.source_path())
                && audio_path(&self.original, &self.audio).map(Path::as_os_str)
                    == review.audio_path().map(Path::as_os_str),
            "Проверка оригиналов относится к другому сравнению смещения X"
        );
        self.video
            .revalidate()
            .context("Физический оригинал V1 изменился после сравнения смещения X")?;
        revalidate_files(&self.original, &self.audio)
    }
}

/// Read only the original V1 and optional plain A1, as reviewed. V1 is an
/// exact native Impact X original (64 MiB/8s) and each separately named A1
/// original uses the existing 256 MiB/20s whole-file witness. Sibling
/// differences are tested on the existing renderer's even-pixel schedule.
pub fn verify_impact_x_source(
    tools: &MediaTools,
    review: &ImpactXReview,
    current: &Timeline,
    cancel: &AtomicBool,
) -> Result<ImpactXSourceWitness> {
    check_cancel(cancel)?;
    ensure!(
        review
            .stage(current, ImpactXChoice::KeepCurrent)
            .context("Текущий таймлайн не совпадает с просмотренной веткой смещения X")?
            .is_none(),
        "Проверка текущей ветки не должна создавать изменения"
    );
    let [clip] = current.base.clips.as_slice() else {
        anyhow::bail!("Проверка смещения X требует один оригинал V1");
    };
    let path = review.source_path();
    ensure!(
        path.is_absolute()
            && same_path(&clip.media.path, path)
            && clip.id == review.clip_id()
            && current.base.fps == review.fps(),
        "Проверка смещения X относится к другому исходному клипу V1"
    );
    let a1 = match (review.audio_path(), current.audio.as_slice()) {
        (None, []) => None,
        (Some(path), [a1]) if path.is_absolute() && same_path(&a1.path, path) => Some(a1),
        _ => anyhow::bail!("Проверка смещения X относится к другому оригиналу A1"),
    };

    let frames = canonical_program_frames(current)?;
    let (take, comparison) = if review.can_take() {
        let candidate = review
            .stage(current, ImpactXChoice::TakeIncoming)?
            .context("Нет входящего изменения смещения X для сравнения")?;
        ensure!(
            canonical_program_frames(&candidate)? == frames,
            "При сравнении веток изменились границы Program"
        );
        let before = impact_x_plan(current, frames)?;
        let after = impact_x_plan(&candidate, frames)?;
        match strongest_difference_frame(before.as_ref(), after.as_ref(), frames)? {
            Some(ordinal) => (Some((candidate, ordinal)), Comparison::KeepOnly),
            None => (None, Comparison::SameSchedule),
        }
    } else {
        (None, Comparison::KeepOnly)
    };

    check_cancel(cancel)?;
    let metadata = fs::symlink_metadata(path).context("Недоступен исходный файл V1")?;
    ensure!(
        metadata.is_file() && (1..=MAX_VIDEO_BYTES).contains(&metadata.len()),
        "Для веток смещения X нужен локальный оригинал V1 не более 64 МиБ, без ссылок"
    );
    let original = measure_relink_source(path, cancel)
        .context("Не удалось проверить целиком оригинал V1; ссылки не поддерживаются")?;
    ensure!(
        original.fingerprint().bytes <= MAX_VIDEO_BYTES && same_path(original.path(), path),
        "Проверенный оригинал V1 смещения X превышает предел или поменял путь"
    );
    check_cancel(cancel)?;

    original.revalidate()?;
    let audio = a1
        .map(|a1| {
            if same_path(&a1.path, path) {
                return Ok(AudioOriginal::SameFileAsVideo);
            }
            let held = measure_relink_source(&a1.path, cancel).context(
                "Не удалось проверить целиком локальный оригинал A1 (до 256 МиБ, без ссылок)",
            )?;
            ensure!(
                same_path(held.path(), &a1.path),
                "Проверенный оригинал A1 поменял путь"
            );
            Ok(AudioOriginal::Separate(held))
        })
        .transpose()?;
    check_cancel(cancel)?;
    revalidate_files(&original, &audio)?;
    let audio_stream = a1
        .map(|a1| {
            let (audio_path, index, ms) = tools
                .audio_index_cancelable(&a1.path, cancel)
                .context("Не удалось подтвердить выбранный звуковой поток оригинала A1")?;
            ensure!(
                same_path(&audio_path, &a1.path) && ms == a1.source_duration_ms && a1.out_ms <= ms,
                "Длительность или путь выбранного потока A1 изменились"
            );
            Ok(index)
        })
        .transpose()?;
    check_cancel(cancel)?;
    revalidate_files(&original, &audio)?;
    let video = impact_x_source::prove(tools, current, frames, cancel)
        .context("Исходник V1 не соответствует физическому профилю смещения X")?;
    check_cancel(cancel)?;
    if matches!(&audio, Some(AudioOriginal::SameFileAsVideo)) {
        ensure!(
            video.streams().1 == audio_stream,
            "Изменился выбранный поток A1 и V1"
        );
    }
    ensure!(
        same_path(video.path(), original.path()),
        "Кадровая проверка и проверка целого файла V1 выбрали разные оригиналы"
    );
    let mut witness = ImpactXSourceWitness {
        review: review.clone(),
        original,
        audio,
        video,
        comparison,
    };
    witness.revalidate(review)?;
    if let Some((candidate, ordinal)) = take {
        let frame = render_impact_x_sibling_stills(
            tools,
            current,
            &candidate,
            ordinal,
            frames,
            cancel,
            || witness.revalidate(review),
        )
        .context("Не удалось сравнить физический кадр веток смещения X")?;
        witness.comparison = Comparison::Rendered(frame);
    }
    witness.revalidate(review)?;
    check_cancel(cancel)?;
    Ok(witness)
}

fn audio_path<'a>(
    original: &'a RelinkWitness,
    audio: &'a Option<AudioOriginal>,
) -> Option<&'a Path> {
    match audio {
        None => None,
        Some(AudioOriginal::SameFileAsVideo) => Some(original.path()),
        Some(AudioOriginal::Separate(held)) => Some(held.path()),
    }
}

fn revalidate_files(original: &RelinkWitness, audio: &Option<AudioOriginal>) -> Result<()> {
    original
        .revalidate()
        .context("Локальный оригинал V1 изменился после проверки смещения X")?;
    if let Some(AudioOriginal::Separate(a1)) = audio {
        a1.revalidate()
            .context("Локальный оригинал A1 изменился после проверки смещения X")?;
    }
    Ok(())
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.as_os_str() == b.as_os_str()
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Проверка веток смещения X отменена"
    );
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::{
        catalog_assets::sha256_hex, impact::ImpactPulse,
        impact_x_displacement::ImpactXDisplacement, impact_x_render::Plan, media::command,
        timeline::AudioClip,
    };

    const OWNER: u64 = 77;

    fn ffmpeg(tools: &MediaTools) -> std::process::Command {
        let mut c = command(tools.ffmpeg());
        c.args(["-v", "error", "-nostdin", "-filter_threads", "1"]);
        c
    }

    fn run(c: &mut std::process::Command) -> Result<()> {
        let out = c.output()?;
        ensure!(
            out.status.success(),
            "{c:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    }

    fn pulse() -> ImpactPulse {
        ImpactPulse {
            id: OWNER,
            peak_sample: 12_000,
            attack_samples: 4_000,
            hold_samples: 4_000,
            decay_samples: 4_000,
            intensity: 1.0,
            flash: 0.0,
            duck: 0.0,
        }
    }

    fn fixture(tools: &MediaTools, dir: &Path) -> Result<Timeline> {
        let video = dir.join("Оригинал для веток X.mp4");
        let a1 = dir.join("Отдельный исходник A1.wav");
        run(ffmpeg(tools)
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=96x64:rate=24:duration=1",
                "-vf",
                "setsar=1",
                "-c:v",
                "libx264",
                "-qp",
                "0",
                "-preset",
                "ultrafast",
                "-threads:v",
                "1",
                "-bf",
                "0",
                "-pix_fmt",
                "yuv420p",
                "-x264-params",
                "colorprim=bt709:transfer=bt709:colormatrix=bt709:fullrange=off",
                "-movflags",
                "+write_colr",
                "-video_track_timescale",
                "120000",
            ])
            .arg(&video))?;
        run(ffmpeg(tools)
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=617:sample_rate=48000:duration=1",
                "-ac",
                "2",
                "-c:a",
                "pcm_s16le",
            ])
            .arg(&a1))?;
        let mut t = Timeline::default();
        (t.base.width, t.base.height, t.base.fps) = (96, 64, 24);
        t.append_video(tools.probe(&video)?)?;
        let (path, source_duration_ms) = tools.probe_audio(&a1)?;
        t.audio.push(AudioClip {
            id: t.fresh_id()?,
            path,
            source_duration_ms,
            in_ms: 125,
            out_ms: 750,
            start_ms: 250,
            gain: 0.85,
            track: 0,
        });
        t.set_impact_pulses(vec![pulse()])?;
        t.set_impact_x_displacement(Some(ImpactXDisplacement::new(OWNER, 62)?))?;
        Ok(t)
    }

    fn changed(t: &Timeline, to: i16) -> Result<Timeline> {
        let mut new = t.clone();
        new.set_impact_x_displacement(Some(ImpactXDisplacement::new(OWNER, to)?))?;
        Ok(new)
    }

    #[test]
    fn exact_runs_choose_earliest_difference_even_off_the_individual_peaks() -> Result<()> {
        let p = ImpactPulse {
            peak_sample: 18_000,
            attack_samples: 18_000,
            ..pulse()
        };
        let before = Plan::new(ImpactXDisplacement::new(OWNER, 90)?, p, 64, 64, 24, 24)?;
        let after = Plan::new(ImpactXDisplacement::new(OWNER, 80)?, p, 64, 64, 24, 24)?;
        // Both peaks quantize to 6px. At 5/9 of the attack, 3.2 -> 4
        // while 2.844… -> 2. No earlier physical frame differs.
        assert_eq!(
            strongest_difference_frame(before.as_ref(), after.as_ref(), 24)?,
            Some(5)
        );
        assert_eq!(
            strongest_difference_frame(after.as_ref(), before.as_ref(), 24)?,
            Some(5)
        );
        assert_eq!(
            strongest_difference_frame(after.as_ref(), after.as_ref(), 24)?,
            None
        );
        assert!(strongest_difference_frame(before.as_ref(), after.as_ref(), 25).is_err());
        Ok(())
    }

    #[test]
    fn actual_program_stills_and_both_live_files_are_sealed_for_exact_review() -> Result<()> {
        let tools = MediaTools::discover()?;
        let temp = tempfile::tempdir()?;
        let t = fixture(&tools, temp.path())?;
        let clip = t.base.clips[0].id;
        let incoming = changed(&t, -83)?;
        let comparison = ImpactXReview::new(&t, &t, &incoming, clip)?;
        let cancel = AtomicBool::new(false);
        let witness = verify_impact_x_source(&tools, &comparison, &t, &cancel)?;
        let f = witness.frame().context("missing physical A/B")?;
        assert_eq!((f.width, f.height, f.fps, f.frame), (96, 64, 24, 6));
        assert_eq!(f.before.len(), 96 * 64 * 4);
        assert_eq!(f.after.len(), f.before.len());
        assert_ne!(f.before, f.after);
        assert!(!witness.same_quantized_schedule());
        assert_eq!(
            witness.original.fingerprint().sha256,
            sha256_hex(&fs::read(comparison.source_path())?)
        );
        let Some(AudioOriginal::Separate(a1)) = &witness.audio else {
            anyhow::bail!("missing separate A1 receipt");
        };
        let audio_path = comparison.audio_path().context("missing A1 path")?;
        assert_eq!(a1.fingerprint().sha256, sha256_hex(&fs::read(audio_path)?));
        witness.revalidate(&comparison.clone())?;

        let same_target_other_review = ImpactXReview::new(&t, &t, &changed(&t, -82)?, clip)?;
        assert!(witness.revalidate(&same_target_other_review).is_err());
        let replacement = temp.path().join("equal bytes different inode.wav");
        fs::copy(audio_path, &replacement)?;
        fs::rename(replacement, audio_path)?;
        assert!(witness.revalidate(&comparison).is_err());
        Ok(())
    }

    #[test]
    fn identical_lattice_and_conflicting_models_keep_a_live_receipt_without_fake_stills(
    ) -> Result<()> {
        let tools = MediaTools::discover()?;
        let temp = tempfile::tempdir()?;
        let t = fixture(&tools, temp.path())?;
        let clip = t.base.clips[0].id;
        let incoming = changed(&t, 61)?;
        let cancel = AtomicBool::new(false);
        // Both +61 and +62 permille are 0, 2 or 6 pixels at every
        // physically sampled weight (0, 1/2 or 1) of this exact pulse.
        let same = ImpactXReview::new(&t, &t, &incoming, clip)?;
        assert!(same.can_take());
        let w = verify_impact_x_source(&tools, &same, &t, &cancel)?;
        assert!(w.frame().is_none() && w.same_quantized_schedule());
        w.revalidate(&same)?;

        let current = changed(&t, 82)?;
        let conflict = ImpactXReview::new(&t, &current, &incoming, clip)?;
        assert!(!conflict.can_take());
        let w = verify_impact_x_source(&tools, &conflict, &current, &cancel)?;
        assert!(w.frame().is_none() && !w.same_quantized_schedule());
        w.revalidate(&conflict)?;

        let changed_path = temp.path().join("current original moved.mp4");
        fs::rename(conflict.source_path(), &changed_path)?;
        assert!(w.revalidate(&conflict).is_err());
        let stale = verify_impact_x_source(&tools, &conflict, &t, &cancel).unwrap_err();
        assert!(format!("{stale:#}").contains("Текущий таймлайн не совпадает"));
        let pre_cancelled = AtomicBool::new(true);
        assert!(format!(
            "{:#}",
            verify_impact_x_source(&tools, &conflict, &current, &pre_cancelled).unwrap_err()
        )
        .contains("отменена"));
        // A symlink pointing at the very same old bytes also does not
        // authorize a fresh source receipt.
        std::os::unix::fs::symlink(&changed_path, conflict.source_path())?;
        assert!(verify_impact_x_source(&tools, &conflict, &current, &cancel).is_err());
        Ok(())
    }
}
