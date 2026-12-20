//! Read-only inspection of the production Temporal Brush alpha plane.
//! Coordinates and ordinals refer to the normalized, authored Program grid,
//! not to a newly decoded image or a timestamp inferred from the source.

use crate::{
    compose::{canonical_program_frames, legacy_authoring_frame_span},
    foundation::clock::FrameRate,
    media::{is_local, MediaTools},
    media_relink_source::{measure_relink_source_limited, RelinkWitness},
    model::Clip,
    precision_probe::authenticate_sdr_lut,
    temporal_brush::TemporalMode,
    temporal_brush_render::{freeze_frame_coverage, plan_with_effects, BrushEffects},
    timeline::Timeline,
};
use anyhow::{bail, ensure, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_ORIGINAL_MS: u64 = 6_000;
const MAX_ORIGINAL_BYTES: u64 = 64 * 1024 * 1024;
// With the legacy compositor's two-second pre-roll, this keeps input seek
// at zero; both millisecond trim edges are then exact at the authored rate.
const MAX_TRIM_IN_MS: u64 = 2_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Scope {
    fps: u32,
    width: u32,
    height: u32,
    program_start: u64,
    program_frames: u64,
    original_frames: u64,
}

/// A single normalized Program frame and its row-major 8-bit mask.
/// The donor describes coverage, not whether the output picture changed.
pub struct FreezeCoverageFrame {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub clip_id: u64,
    pub stroke_id: u64,
    pub program_frame: u64,
    pub program_frames: u64,
    pub current_local: u64,
    /// The actual half-open plan window in normalized clip-local frames.
    pub active_local: Option<(u64, u64)>,
    /// Present only on an active request with nonzero mask coverage.
    pub donor_local: Option<u64>,
    pub weighted_pixels: u32,
    pub alpha: Vec<u8>,
}

/// A finished map and held original identity; no authority to edit or write.
pub struct VerifiedFreezeCoverage {
    frame: FreezeCoverageFrame,
    original: RelinkWitness,
}

impl std::fmt::Debug for VerifiedFreezeCoverage {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.debug_struct("VerifiedFreezeCoverage")
            .field("clip_id", &self.frame.clip_id)
            .field("stroke_id", &self.frame.stroke_id)
            .field("program_frame", &self.frame.program_frame)
            .finish_non_exhaustive()
    }
}

impl VerifiedFreezeCoverage {
    pub fn frame(&self) -> &FreezeCoverageFrame {
        &self.frame
    }

    /// Check the held original's current name, identity and metadata without
    /// hashing again or asking FFprobe to read frames.
    pub fn revalidate_source(&self) -> Result<()> {
        self.original
            .revalidate()
            .context("Оригинал изменился после проверки маски Freeze")
    }
}

/// Synchronous authoring shape and exact Program-frame preflight. Run this
/// before cloning a UI snapshot. It opens no files and performs no probing
/// or rasterization; successful media qualification still requires preparation.
pub fn validate_temporal_freeze_coverage_scope(
    timeline: &Timeline,
    clip_id: u64,
    stroke_id: u64,
    program_frame: u64,
) -> Result<()> {
    check_scope(timeline, clip_id, stroke_id, program_frame).map(|_| ())
}

pub fn prepare_temporal_freeze_coverage(
    tools: &MediaTools,
    timeline: &Timeline,
    clip_id: u64,
    stroke_id: u64,
    program_frame: u64,
    cancel: &AtomicBool,
) -> Result<VerifiedFreezeCoverage> {
    check_cancel(cancel)?;
    let (clip, scope) = check_scope(timeline, clip_id, stroke_id, program_frame)?;
    let media = &clip.media;
    let original = measure_relink_source_limited(&media.path, cancel, MAX_ORIGINAL_BYTES)
        .context("Для маски Freeze нужен прямой локальный оригинал MP4/MOV не больше 64 МиБ")?;
    ensure!(
        original.path().as_os_str() == media.path.as_os_str(),
        "Маска Freeze требует канонический путь к оригиналу без ссылок"
    );
    let check_original = || -> Result<()> {
        check_cancel(cancel)?;
        original
            .revalidate()
            .context("Оригинал изменился при проверке маски Freeze")
    };
    check_original()?;
    let proof = authenticate_sdr_lut(tools, media, FrameRate::new(scope.fps, 1)?, cancel)
        .context("Нужен оригинал H.264 8-bit TV/BT.709 с точным CFR и SAR 1:1")?;
    check_original()?;
    ensure!(
        proof.path().as_os_str() == original.path().as_os_str()
            && proof
                .decoded_timing()
                .is_some_and(|(count, _, _)| count == scope.original_frames)
            && proof.decoded_raster() == Some((scope.width, scope.height))
            && proof.streams().1.is_some() == media.has_audio,
        "Кадры, растр или звук оригинала не совпали с настройками Program и сохранённым клипом"
    );
    // This is the ordinary composer's selected-stream lookup. Match both
    // stream IDs, not the guess that container video/audio always start at 0/1.
    ensure!(
        proof.streams() == tools.stream_indices(original.path())?,
        "Маска Freeze и композитор выбрали разные потоки оригинала"
    );
    proof.revalidate_media(media)?;
    check_original()?;

    let frame = raster_frame(timeline, clip, stroke_id, program_frame, scope, cancel)?;
    check_original()?;
    Ok(VerifiedFreezeCoverage { frame, original })
}

fn check_scope(
    cut: &Timeline,
    clip_id: u64,
    stroke_id: u64,
    program_frame: u64,
) -> Result<(&Clip, Scope)> {
    let [clip] = cut.base.clips.as_slice() else {
        bail!("Нужен ровно один обычный клип V1 для проверки маски Freeze");
    };
    ensure!(clip.id == clip_id, "Выбран другой клип V1");
    let [stroke] = cut.temporal_strokes_for(clip_id) else {
        bail!("Нужен один уже применённый мазок Temporal Brush на выбранном клипе V1");
    };
    ensure!(
        stroke.id == stroke_id && matches!(stroke.mode, TemporalMode::Freeze { .. }),
        "Выберите уже применённый обычный мазок Freeze"
    );
    ensure!(
        cut.temporal_strokes.len() == 1 && clip.blur_frames == 0,
        "Карта маски доступна только для одного мазка Freeze без других эффектов"
    );
    stroke.validate()?;
    let (width, height, fps) = (cut.base.width, cut.base.height, cut.base.fps);
    ensure!(
        matches!(fps, 24 | 60 | 120)
            && (80..=640).contains(&width)
            && (80..=360).contains(&height)
            && width % 2 == 0
            && height % 2 == 0,
        "Нужен чётный исходный растр Program от 80×80 до 640×360 при 24, 60 или 120 кадрах/с"
    );
    ensure!(
        clip.media.path.is_absolute()
            && is_local(&clip.media.path)
            && clip.media.path.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("mov")
            })
            && (1..=MAX_ORIGINAL_MS).contains(&clip.media.duration_ms),
        "Нужен локальный оригинал MP4/MOV не длиннее 6 секунд"
    );

    // A positive allowlist of state, not just a list of known effects.
    // The only copied data is the one base clip and the already validated
    // <=64-point stroke. Source hash/sidecars and unknown extra state never
    // get copied here. All fields outside the allowlist must be defaults.
    let ordinary = Timeline {
        base: cut.base.clone(),
        temporal_strokes: cut.temporal_strokes.clone(),
        ..Timeline::default()
    };
    ensure!(
        &ordinary == cut,
        "Карта Freeze не поддерживает Native V1, другие дорожки, слои, блокировки или эффекты"
    );
    cut.validate()?;

    let rate = u64::from(fps);
    // A full original can have a ceil-ms duration shadow. Its actual
    // decoded frame count is checked later; trim positions must be exact.
    let original_frames = clip.media.duration_ms * rate / 1_000;
    ensure!(
        original_frames != 0 && (original_frames * 1_000).div_ceil(rate) == clip.media.duration_ms,
        "Длительность оригинала не согласуется с точным кадровым тактом"
    );
    ensure!(
        clip.in_ms <= MAX_TRIM_IN_MS,
        "Для карты Freeze точка IN не должна превышать 2 секунды от начала оригинала"
    );
    let source_in = exact_frame(clip.in_ms, rate)?;
    let source_out = exact_frame(clip.out_ms, rate)?;
    ensure!(
        source_in < source_out && source_out <= original_frames,
        "Обрезка V1 должна занимать целые кадры внутри оригинала"
    );
    let (program_start, program_end) =
        legacy_authoring_frame_span(cut, 0).context("Обычный кадровый план V1 отсутствует")?;
    let program_frames = canonical_program_frames(cut)?;
    ensure!(
        program_start == 0
            && program_end == source_out - source_in
            && program_end == program_frames,
        "Обрезка V1 и реальный кадровый план Program расходятся"
    );
    ensure!(
        program_frame < program_frames,
        "Кадр {program_frame} вне Program: допустимы номера 0–{}",
        program_frames - 1
    );
    Ok((
        clip,
        Scope {
            fps,
            width,
            height,
            program_start,
            program_frames,
            original_frames,
        },
    ))
}

/// Do not rederive picked frames or U8 weights from points in this module.
fn raster_frame(
    cut: &Timeline,
    clip: &Clip,
    stroke_id: u64,
    program_frame: u64,
    scope: Scope,
    cancel: &AtomicBool,
) -> Result<FreezeCoverageFrame> {
    check_cancel(cancel)?;
    let local = program_frame - scope.program_start;
    let clip_frames = scope.program_frames - scope.program_start;
    let strokes = cut.active_temporal_strokes(clip);
    let plan = plan_with_effects(
        scope.width,
        scope.height,
        scope.fps,
        clip_frames,
        &strokes,
        BrushEffects {
            program_start: scope.program_start,
            ..BrushEffects::default()
        },
        cancel,
    )
    .context("Не удалось построить реальный план маски Freeze")?;
    let coverage = freeze_frame_coverage(
        plan.as_ref(),
        scope.width,
        scope.height,
        clip_frames,
        local,
        cancel,
    )?;
    check_cancel(cancel)?;
    Ok(FreezeCoverageFrame {
        width: scope.width,
        height: scope.height,
        fps: scope.fps,
        clip_id: clip.id,
        stroke_id,
        program_frame,
        program_frames: scope.program_frames,
        current_local: local,
        active_local: coverage.active_local,
        donor_local: coverage.donor_local,
        weighted_pixels: coverage.weighted_pixels,
        alpha: coverage.alpha,
    })
}

fn exact_frame(ms: u64, rate: u64) -> Result<u64> {
    let numerator = u128::from(ms) * u128::from(rate);
    ensure!(
        numerator % 1_000 == 0,
        "Точки IN и OUT должны лежать на целых кадровых границах оригинала"
    );
    u64::try_from(numerator / 1_000).context("Номер кадра вышел за пределы")
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Проверка маски Freeze отменена"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::Media,
        temporal_brush::{BrushPoint, TemporalStroke},
        track_locks::Lane,
    };

    const STROKE: u64 = 7;

    fn fixture(fps: u32) -> Result<(Timeline, u64)> {
        let mut cut = Timeline::default();
        (cut.base.width, cut.base.height, cut.base.fps) = (160, 96, fps);
        let id = cut.append_video(Media {
            path: std::env::temp_dir().join("unopened-temporal-freeze.mp4"),
            duration_ms: 2_000,
            has_audio: true,
        })?;
        cut.base.clips[0].in_ms = 250;
        cut.base.clips[0].out_ms = 1750;
        cut.set_temporal_strokes(
            id,
            vec![TemporalStroke {
                id: STROKE,
                start_ms: 501,
                end_ms: 1001,
                mode: TemporalMode::Freeze { anchor_ms: 490 },
                points: vec![BrushPoint { x: 0.5, y: 0.5 }],
                radius: 0.1,
                feather: 0.5,
                strength: 0.75,
            }],
        )?;
        Ok((cut, id))
    }

    fn from_model(
        cut: &Timeline,
        clip_id: u64,
        program_frame: u64,
        cancel: &AtomicBool,
    ) -> Result<FreezeCoverageFrame> {
        let (clip, scope) = check_scope(cut, clip_id, STROKE, program_frame)?;
        raster_frame(cut, clip, STROKE, program_frame, scope, cancel)
    }

    #[test]
    fn exact_program_half_open_local_windows_and_source_millisecond_anchor() -> Result<()> {
        let run = AtomicBool::new(false);
        for (fps, total, start, end, donor) in [
            (24, 36, 7, 19, 5),
            (60, 90, 16, 46, 14),
            (120, 180, 31, 91, 28),
        ] {
            let (cut, id) = fixture(fps)?;
            let original = serde_json::to_vec(&cut)?;
            for frame in [0, start - 1, start, end - 1, end, total - 1] {
                let map = from_model(&cut, id, frame, &run)?;
                let active = (start..end).contains(&frame);
                assert_eq!((map.clip_id, map.stroke_id), (id, STROKE));
                assert_eq!((map.program_frames, map.current_local), (total, frame));
                assert_eq!(map.active_local, Some((start, end)));
                assert_eq!(map.donor_local, active.then_some(donor));
                assert_eq!(map.alpha.len(), 160 * 96);
                assert_eq!(map.alpha[47 * 160 + 79], if active { 191 } else { 0 });
                assert_eq!(map.alpha[0], 0);
                assert_eq!(
                    map.weighted_pixels as usize,
                    map.alpha.iter().filter(|&&alpha| alpha > 0).count()
                );
                assert_eq!(map.weighted_pixels != 0, active);
            }
            assert!(check_scope(&cut, id, STROKE, total).is_err());
            assert!(check_scope(&cut, id, STROKE, u64::MAX).is_err());
            assert_eq!(serde_json::to_vec(&cut)?, original);
        }
        Ok(())
    }

    #[test]
    fn zero_clipped_quantized_and_same_local_frames_are_distinguished() -> Result<()> {
        let run = AtomicBool::new(false);
        let (mut cut, id) = fixture(24)?;
        let mark = cut.temporal_strokes_for(id)[0].clone();
        for (s, expected_window) in [
            (
                TemporalStroke {
                    strength: 0.0,
                    ..mark.clone()
                },
                None,
            ),
            (
                TemporalStroke {
                    start_ms: 10,
                    end_ms: 30,
                    ..mark.clone()
                },
                None,
            ),
            (
                TemporalStroke {
                    strength: 0.001,
                    ..mark.clone()
                },
                Some((7, 19)),
            ),
            (
                TemporalStroke {
                    start_ms: 501,
                    end_ms: 502,
                    ..mark.clone()
                },
                None,
            ),
        ] {
            cut.set_temporal_strokes(id, vec![s])?;
            let map = from_model(&cut, id, 7, &run)?;
            assert_eq!(map.active_local, expected_window);
            assert_eq!(map.donor_local, None);
            assert_eq!(map.weighted_pixels, 0);
            assert!(map.alpha.iter().all(|&a| a == 0));
        }

        cut.set_temporal_strokes(
            id,
            vec![TemporalStroke {
                start_ms: 100,
                mode: TemporalMode::Freeze { anchor_ms: 150 },
                ..mark.clone()
            }],
        )?;
        let map = from_model(&cut, id, 0, &run)?;
        assert_eq!(map.active_local, Some((0, 19)));
        assert_eq!((map.current_local, map.donor_local), (0, Some(0)));
        assert_ne!(map.weighted_pixels, 0); // Coverage is not an output pixel difference.

        cut.set_temporal_strokes(
            id,
            vec![TemporalStroke {
                mode: TemporalMode::Freeze { anchor_ms: 2_000 },
                ..mark
            }],
        )?;
        assert_eq!(from_model(&cut, id, 7, &run)?.donor_local, Some(35));
        assert!(from_model(&cut, id, 7, &AtomicBool::new(true)).is_err());
        Ok(())
    }

    #[test]
    fn refuses_wrong_owner_draft_shape_and_nonexact_geometry_before_media() -> Result<()> {
        let (cut, id) = fixture(24)?;
        assert!(check_scope(&cut, id, STROKE, 7).is_ok());
        assert!(check_scope(&cut, id + 1, STROKE, 7).is_err());
        assert!(check_scope(&cut, id, STROKE + 1, 7).is_err());

        let mut other = cut.clone();
        let mark = other.temporal_strokes_for(id)[0].clone();
        other.set_temporal_strokes(
            id,
            vec![TemporalStroke {
                mode: TemporalMode::Delay { delay_ms: 11 },
                ..mark.clone()
            }],
        )?;
        assert!(check_scope(&other, id, STROKE, 7).is_err());
        other.set_temporal_strokes(id, vec![mark.clone(), TemporalStroke { id: 8, ..mark }])?;
        assert!(check_scope(&other, id, STROKE, 7).is_err());
        other = cut.clone();
        other.temporal_strokes.insert(12345, Vec::new());
        assert!(check_scope(&other, id, STROKE, 7).is_err());

        other = cut.clone();
        other.base.clips[0].out_ms = 1751;
        assert!(check_scope(&other, id, STROKE, 7).is_err());
        other = cut.clone();
        other.base.clips[0].media.duration_ms = 2042; // The actual proof must see 49 frames.
        assert_eq!(check_scope(&other, id, STROKE, 7)?.1.original_frames, 49);
        other.base.clips[0].media.duration_ms = 2043;
        assert!(check_scope(&other, id, STROKE, 7).is_err());
        other = cut.clone();
        other.base.clips[0].media.duration_ms = 4000;
        other.base.clips[0].in_ms = 2125; // Exact at 24, but seeks after zero.
        other.base.clips[0].out_ms = 3000;
        assert!(check_scope(&other, id, STROKE, 7).is_err());
        other = cut.clone();
        other.base.width = 161;
        assert!(check_scope(&other, id, STROKE, 7).is_err());
        other = cut.clone();
        other.base.fps = 30;
        assert!(check_scope(&other, id, STROKE, 7).is_err());

        other = cut.clone();
        other.set_edit_lock(Lane::V1, true)?;
        assert!(check_scope(&other, id, STROKE, 7).is_err());
        other = cut.clone();
        other.new_scene_3d("Even unplaced resources refuse".into())?;
        assert!(check_scope(&other, id, STROKE, 7).is_err());
        other = cut.clone();
        other.base.clips[0].blur_frames = 2;
        assert!(check_scope(&other, id, STROKE, 7).is_err());
        other = cut;
        other.captions_visible = !other.captions_visible;
        assert!(check_scope(&other, id, STROKE, 7).is_err());
        Ok(())
    }
}
