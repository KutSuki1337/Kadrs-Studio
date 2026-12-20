//! Detached physical Program-frame inspection of two confirmed saved
//! siblings. This workflow has no mutation or publication operation.

use crate::{
    branches::{BranchStore, PreparedBranchVisualPair, Revision, RevisionId},
    compose::canonical_program_frames,
    foundation::clock::FrameRate,
    impact_catalog_draft::catalog_snapshot_digest,
    impact_preview::{render_branch_visual_stills, ImpactAbFrame},
    media::{is_local, MediaTools},
    media_relink_source::{measure_relink_source_limited, RelinkWitness},
    precision_probe::authenticate_sdr_lut,
    timeline::Timeline,
};
use anyhow::{bail, ensure, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_ORIGINAL_MS: u64 = 6_000;
const MAX_ORIGINAL_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct FrameScope {
    fps: u32,
    raster: (u32, u32),
    original_frames: u64,
    frames: u64,
}

/// Holds only read/inspection evidence and the two finished stills.
/// No merge, Restore, or safety snapshot capability is exposed.
pub struct BranchVisualFrame {
    frame: ImpactAbFrame,
    pair: PreparedBranchVisualPair,
    original: RelinkWitness,
}

impl BranchVisualFrame {
    pub fn frame(&self) -> &ImpactAbFrame {
        &self.frame
    }

    pub fn revisions(&self) -> [&Revision; 2] {
        self.pair.revisions()
    }

    /// Check the exact named store and four held files plus media identity;
    /// no re-read of snapshot/media bytes, probe or render happens here.
    pub fn revalidate_identity(&self, store: &BranchStore) -> Result<()> {
        self.pair.revalidate_identity(store)?;
        self.original
            .revalidate()
            .context("Оригинал двух ревизий изменился после сравнения")
    }
}

pub fn prepare_branch_visual_frame(
    tools: &MediaTools,
    store: &BranchStore,
    left: RevisionId,
    right: RevisionId,
    frame: u64,
    cancel: &AtomicBool,
) -> Result<BranchVisualFrame> {
    check_cancel(cancel)?;
    let pair = store.prepare_visual_pair(left, right)?;
    check_cancel(cancel)?;
    let [before, after] = pair.timelines();
    let scope = check_scope(before, after, frame)?;
    let media = &before.base.clips[0].media;
    pair.revalidate_identity(store)?;
    let original = measure_relink_source_limited(&media.path, cancel, MAX_ORIGINAL_BYTES)
        .context("Нужен общий локальный оригинал MP4/MOV не больше 64 МиБ без ссылок")?;
    ensure!(
        original.path().as_os_str() == media.path.as_os_str(),
        "Ревизии должны указывать на один прямой канонический путь оригинала"
    );
    let check = || -> Result<()> {
        check_cancel(cancel)?;
        pair.revalidate_identity(store)?;
        original
            .revalidate()
            .context("Общий оригинал двух ревизий изменился")
    };
    check()?;
    let proof = authenticate_sdr_lut(tools, media, FrameRate::new(scope.fps, 1)?, cancel)
        .context("Нужен исходный H.264 8-bit TV/BT.709 с точным CFR и SAR 1:1")?;
    ensure!(
        proof.path().as_os_str() == original.path().as_os_str()
            && proof
                .decoded_timing()
                .is_some_and(|(count, _, _)| count == scope.original_frames)
            && proof.decoded_raster() == Some(scope.raster)
            && proof.streams().1.is_some() == media.has_audio
            && proof.streams() == tools.stream_indices(original.path())?,
        "Физические кадры, растр или потоки исходника расходятся с сохранёнными ревизиями"
    );
    proof.revalidate_media(media)?;
    check()?;
    let picture =
        render_branch_visual_stills(tools, before, after, frame, scope.frames, cancel, &check)
            .context("Не удалось сравнить реальные кадры сохранённых ревизий")?;
    let bytes = 4 * (scope.raster.0 * scope.raster.1) as usize;
    ensure!(
        (picture.width, picture.height) == scope.raster
            && picture.fps == scope.fps
            && picture.frame == frame
            && picture.before.len() == bytes
            && picture.after.len() == bytes,
        "Изображения ревизий не совпали с общим растром и физическим кадром Program"
    );
    check()?;
    pair.revalidate_exact(store)?;
    check()?;
    Ok(BranchVisualFrame {
        frame: picture,
        pair,
        original,
    })
}

fn check_scope(before: &Timeline, after: &Timeline, frame: u64) -> Result<FrameScope> {
    let (a, a_shape) = check_snapshot(before)?;
    let (b, b_shape) = check_snapshot(after)?;
    ensure!(
        a_shape == b_shape
            && a.base.clips[0].media.path.as_os_str() == b.base.clips[0].media.path.as_os_str()
            && a == b
            && catalog_snapshot_digest(&a)? == catalog_snapshot_digest(&b)?,
        "В сохранённых ревизиях могут отличаться только цветокоррекция общего клипа V1"
    );
    ensure!(
        frame < a_shape.frames,
        "Кадр {frame} вне общего Program: допустимы номера 0–{}",
        a_shape.frames - 1
    );
    Ok(a_shape)
}

fn check_snapshot(cut: &Timeline) -> Result<(Timeline, FrameScope)> {
    let [clip] = cut.base.clips.as_slice() else {
        bail!("Нужен ровно один обычный клип V1 в каждой сохранённой ревизии");
    };
    let (w, h) = (cut.base.width, cut.base.height);
    let fps = cut.base.fps;
    ensure!(
        matches!(fps, 24 | 60 | 120)
            && (80..=640).contains(&w)
            && (80..=360).contains(&h)
            && w % 2 == 0
            && h % 2 == 0,
        "Нужен чётный общий растр 80×80–640×360 при 24, 60 или 120 кадрах/с"
    );
    ensure!(
        clip.blur_frames == 0
            && cut.color_grades.len() <= 1
            && cut.color_grades.keys().all(|&id| id == clip.id),
        "Поддерживается только обычный клип V1 и его собственная цветокоррекция"
    );
    // Validate against the explicit default shape, not an incomplete block
    // list: hidden, disabled and newly added unrelated payloads also refuse.
    let mut ordinary = Timeline {
        base: cut.base.clone(),
        color_grades: cut.color_grades.clone(),
        ..Timeline::default()
    };
    ensure!(
        &ordinary == cut && catalog_snapshot_digest(&ordinary)? == catalog_snapshot_digest(cut)?,
        "Уберите дополнительные дорожки, слои, блокировки и эффекты из сравниваемых ревизий"
    );
    cut.validate()?;
    ensure!(
        clip.media.path.is_absolute()
            && is_local(&clip.media.path)
            && clip.media.path.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("mov")
            })
            && (1..=MAX_ORIGINAL_MS).contains(&clip.media.duration_ms),
        "Нужен исходный локальный MP4/MOV не длиннее 6 секунд"
    );
    let rate = u64::from(fps);
    // Media keeps a ceil-ms duration shadow; unlike the IN/OUT trim it
    // need not be exactly on a whole-millisecond frame boundary.
    let source_frames = clip.media.duration_ms * rate / 1_000;
    ensure!(
        (1..=720).contains(&source_frames)
            && (source_frames * 1_000).div_ceil(rate) == clip.media.duration_ms,
        "Границы исходника не согласуются с физическим кадровым тактом"
    );
    let start = exact_frame(clip.in_ms, rate)?;
    let end = exact_frame(clip.out_ms, rate)?;
    ensure!(
        start < end && end <= source_frames,
        "Обрезка V1 должна занимать целые кадры внутри общего оригинала"
    );
    let frames = end - start;
    ensure!(
        exact_frame(cut.duration_ms(), rate)? == frames && canonical_program_frames(cut)? == frames,
        "Обрезка V1 и общая длительность Program расходятся"
    );
    ordinary.color_grades.clear();
    Ok((
        ordinary,
        FrameScope {
            fps,
            raster: (w, h),
            original_frames: source_frames,
            frames,
        },
    ))
}

fn exact_frame(ms: u64, rate: u64) -> Result<u64> {
    let numerator = u128::from(ms) * u128::from(rate);
    ensure!(
        numerator % 1_000 == 0,
        "Обрезка не совпадает с целой границей физического кадра"
    );
    u64::try_from(numerator / 1_000).context("Номер кадра вышел за пределы")
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Сравнение кадров ревизий отменено"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{grade::ColorGrade, model::Media, track_locks::Lane};

    fn trim(fps: u32) -> Result<Timeline> {
        let mut cut = Timeline::default();
        (cut.base.width, cut.base.height, cut.base.fps) = (160, 96, fps);
        cut.append_video(Media {
            path: std::env::temp_dir().join("unopened-branch-visual.mp4"),
            duration_ms: 2_000,
            has_audio: true,
        })?;
        cut.base.clips[0].in_ms = 250;
        cut.base.clips[0].out_ms = 1750;
        cut.validate()?;
        Ok(cut)
    }

    #[test]
    fn exact_program_windows_at_all_supported_rates_keep_grades_and_original_trim() -> Result<()> {
        for (fps, frames) in [(24, 36), (60, 90), (120, 180)] {
            let mut left = trim(fps)?;
            let mut right = left.clone();
            let id = left.base.clips[0].id;
            left.set_color_grade(
                id,
                ColorGrade {
                    brightness: -0.10,
                    ..ColorGrade::default()
                },
            )?;
            right.set_color_grade(
                id,
                ColorGrade {
                    brightness: 0.15,
                    ..ColorGrade::default()
                },
            )?;
            let a = catalog_snapshot_digest(&left)?;
            let b = catalog_snapshot_digest(&right)?;
            assert_ne!(left.color_grade(id), right.color_grade(id));
            for frame in [0, frames - 1] {
                assert_eq!(
                    check_scope(&left, &right, frame)?,
                    FrameScope {
                        fps,
                        raster: (160, 96),
                        original_frames: 2 * u64::from(fps),
                        frames,
                    }
                );
                assert!(check_scope(&right, &left, frame).is_ok());
            }
            assert!(check_scope(&left, &right, frames).is_err());
            assert!(check_scope(&left, &right, u64::MAX).is_err());
            assert!(check_scope(&left, &left, 0).is_ok()); // Distinct IDs may store identical cuts.
            assert_eq!(catalog_snapshot_digest(&left)?, a);
            assert_eq!(catalog_snapshot_digest(&right)?, b);
        }
        let mut shadow = trim(24)?;
        shadow.base.clips[0].media.duration_ms = 2_042; // ceil(49/24 s)
        assert_eq!(check_scope(&shadow, &shadow, 0)?.original_frames, 49);
        shadow.base.clips[0].media.duration_ms = 2_043;
        assert!(check_scope(&shadow, &shadow, 0).is_err());
        Ok(())
    }

    #[test]
    fn rejects_other_authored_state_timing_profile_and_raw_original_changes() -> Result<()> {
        let left = trim(24)?;
        let mut other = left.clone();
        other.base.clips[0].in_ms = 251;
        assert!(check_scope(&other, &other, 0).is_err());
        other = left.clone();
        other.base.clips[0].out_ms = 1751;
        assert!(check_scope(&other, &other, 0).is_err());
        assert!(check_scope(&left, &trim(60)?, 0).is_err());
        assert!(check_scope(&trim(30)?, &trim(30)?, 0).is_err());
        other = left.clone();
        other.base.width = 161;
        assert!(check_scope(&other, &other, 0).is_err());
        other = left.clone();
        other.base.clips[0].media.duration_ms = MAX_ORIGINAL_MS + 1;
        assert!(check_scope(&other, &other, 0).is_err());
        other = left.clone();
        other.base.clips[0].media.path = other.base.clips[0].media.path.with_extension("mkv");
        assert!(check_scope(&other, &other, 0).is_err());

        other = left.clone();
        other.new_scene_3d("Even unplaced resources refuse".into())?;
        assert!(check_scope(&left, &other, 0).is_err());
        assert!(check_scope(&other, &other, 0).is_err());
        other = left.clone();
        other.captions_visible = !other.captions_visible;
        assert!(check_scope(&other, &other, 0).is_err());
        other = left.clone();
        other.set_edit_lock(Lane::V1, true)?;
        assert!(check_scope(&other, &other, 0).is_err());
        other = left.clone();
        other.color_grades.insert(u64::MAX, ColorGrade::default());
        assert!(check_scope(&other, &other, 0).is_err());

        other = left.clone();
        other.base.clips[0].volume = 0.5;
        assert!(check_scope(&other, &left, 0).is_err());
        other = left.clone();
        other.base.clips[0].media.path = std::env::temp_dir().join("./unopened-branch-visual.mp4");
        assert_eq!(other, left); // PathBuf itself tolerates the alternate spelling.
        assert_ne!(
            other.base.clips[0].media.path.as_os_str(),
            left.base.clips[0].media.path.as_os_str()
        );
        assert!(check_scope(&left, &other, 0).is_err());

        let mut quiet = left;
        quiet.base.clips[0].volume = 0.0;
        other = quiet.clone();
        other.base.clips[0].volume = -0.0;
        assert_eq!(quiet, other); // The exact canonical receipt must still refuse it.
        assert!(check_scope(&quiet, &other, 0).is_err());
        Ok(())
    }

    #[test]
    fn initial_cancellation_gate_is_explicit() {
        assert!(check_cancel(&AtomicBool::new(true)).is_err());
        assert!(check_cancel(&AtomicBool::new(false)).is_ok());
    }
}
