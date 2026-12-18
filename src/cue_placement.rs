//! Exact, read-only plans for opt-in cue-draft observations on legacy V1.
//! A plan does not write a marker, change an edit, or authorize Apply.

use crate::{
    compose::legacy_authoring_frame_span,
    cue_draft::{SourceSeal, MAX_DRAFT_ROWS},
    cue_draft_source::verify_draft_source,
    event_markers::{compare_time, supports_fps, EventMarker, MAX_EVENT_MARKERS},
    killfeed_source::{SourceWitness, Stamp, MAX_FRAMES},
    media::{checked_output_with_cancel, command, local_file, MediaTools},
    model::Media,
    timeline::Timeline,
    track_locks::Lane,
};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

const MAX_UNSEEKED_IN_MS: u64 = 2_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacementPlan {
    media: Media,
    target: u64,
    fps: u32,
    in_frame: u32,
    out_frame: u32,
    start_frame: u64,
    end_frame: u64,
    markers: Vec<EventMarker>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedPlacement {
    pub markers: Vec<EventMarker>,
    pub witness: SourceWitness,
}

impl PlacementPlan {
    /// Pure preflight and common-grid mapping. The caller must pass the
    /// explicitly selected V1 clip and compare a fresh plan before Apply.
    /// No source bytes are opened on the GUI thread.
    pub fn new(
        cut: &Timeline,
        target: u64,
        media: &Media,
        seal: &SourceSeal,
        stamps: &[Stamp],
    ) -> Result<Self> {
        seal.validate()?;
        ensure!(
            (1..=MAX_DRAFT_ROWS).contains(&stamps.len()),
            "Выберите от 1 до {MAX_DRAFT_ROWS} строк черновика для размещения"
        );
        let fps = cut.base.fps;
        ensure!(
            supports_fps(fps),
            "Для размещения нужен авторский Program 24/30/60/120 кадр/с"
        );
        ensure!(
            cut.native_v1.is_none(),
            "Размещение из черновика пока не поддерживает точный Native V1"
        );
        ensure!(
            !cut.track_locks.is_edit_locked(Lane::V1),
            "Снимите блокировку V1 перед размещением наблюдений"
        );
        cut.validate()?;

        let index = cut
            .base
            .clips
            .iter()
            .position(|clip| clip.id == target)
            .context("Явно выберите нужный клип V1")?;
        let clip = &cut.base.clips[index];
        ensure!(
            &clip.media == media,
            "Выбранный клип V1 не совпадает с исходником черновика по пути и метаданным"
        );
        ensure!(
            cut.primary_retime(target).is_identity() && cut.speed_curve(target).is_none(),
            "Поддерживается только обычное воспроизведение V1 вперёд 1× без кривой"
        );
        let left = index.checked_sub(1).map(|i| cut.base.clips[i].id);
        ensure!(
            !cut.transitions.iter().any(|seam| {
                seam.after_id == target || left.is_some_and(|id| seam.after_id == id)
            }),
            "Размещение из черновика не поддерживает переход на границе выбранного клипа"
        );
        ensure!(
            clip.blur_frames < 2
                && cut.motion_blur(target).is_none()
                && cut.temporal_strokes_for(target).is_empty(),
            "Перед размещением отключите след кадров, векторное размытие и временную кисть выбранного клипа"
        );
        ensure!(
            clip.in_ms <= MAX_UNSEEKED_IN_MS,
            "IN выбранного клипа должен быть не дальше 2 секунд от начала оригинала"
        );

        let in_frame = exact_frame(clip.in_ms, fps).context("Неграневый IN клипа")?;
        let out_frame = exact_frame(clip.out_ms, fps).context("Неграневый OUT клипа")?;
        ensure!(
            in_frame < out_frame && out_frame < u64::from(MAX_FRAMES),
            "Недостаточно места в проверяемом префиксе: нужен и первый исходный кадр после OUT, если он существует"
        );
        let model = cut.video_spans()[index];
        let start_frame =
            exact_frame(model.start_ms, fps).context("Неграневый старт клипа в Program")?;
        let end_frame =
            exact_frame(model.end_ms, fps).context("Неграневый конец клипа в Program")?;
        ensure!(
            end_frame.checked_sub(start_frame) == out_frame.checked_sub(in_frame)
                && legacy_authoring_frame_span(cut, index) == Some((start_frame, end_frame)),
            "Фактические границы клипа в Program расходятся с точной монтажной сеткой; проверьте предыдущие зазоры и клипы"
        );
        let current = cut.event_markers();
        ensure!(
            current.len().saturating_add(stamps.len()) <= MAX_EVENT_MARKERS,
            "Превышен лимит {MAX_EVENT_MARKERS} меток наблюдений"
        );

        let mut selected = stamps.to_vec();
        selected.sort_unstable_by_key(|stamp| stamp.ordinal);
        ensure!(
            selected
                .windows(2)
                .all(|pair| pair[0].ordinal < pair[1].ordinal),
            "Одна исходная метка выбрана несколько раз"
        );
        let markers = selected
            .into_iter()
            .map(|stamp| {
                let ordinal = u64::from(stamp.ordinal);
                ensure!(
                    (in_frame..out_frame).contains(&ordinal),
                    "Исходный кадр {ordinal} вне полуоткрытой обрезки [IN, OUT)"
                );
                let frame = start_frame
                    .checked_add(ordinal - in_frame)
                    .context("Переполнение координаты кадра Program")?;
                let marker = EventMarker {
                    frame,
                    fps,
                    source: seal.clone(),
                    stamp,
                };
                marker.validate()?;
                ensure!(
                    !current
                        .iter()
                        .any(|prior| { compare_time(prior.frame, prior.fps, frame, fps).is_eq() }),
                    "В точном времени кадра Program {frame} уже есть метка наблюдения"
                );
                Ok(marker)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            media: media.clone(),
            target,
            fps,
            in_frame: u32::try_from(in_frame)?,
            out_frame: u32::try_from(out_frame)?,
            start_frame,
            end_frame,
            markers,
        })
    }

    /// Check the full original bytes before scanning the physical prefix.
    /// A positive result is still read-only and carries the current file
    /// witness that the GUI must revalidate before a separate Apply.
    pub fn verify(&self, tools: &MediaTools, cancel: &AtomicBool) -> Result<VerifiedPlacement> {
        check_cancel(cancel)?;
        let original = verify_draft_source(
            tools,
            &self.media,
            Some(&self.markers[0].source),
            self.out_frame + 1,
            cancel,
        )?;
        let facts = &original.stamps;
        ensure!(
            (self.out_frame as usize..=self.out_frame as usize + 1).contains(&facts.len()),
            "Не хватает физических исходных кадров до OUT"
        );
        let clock = (facts[0].num, facts[0].den);
        for (index, &stamp) in facts.iter().enumerate() {
            check_cancel(cancel)?;
            ensure!(
                stamp.ordinal as usize == index
                    && (stamp.num, stamp.den) == clock
                    && stamp.num != 0
                    && stamp.den != 0
                    && stamp.pts >= 0
                    && (stamp.pts as u128) * u128::from(stamp.num) * u128::from(self.fps)
                        == index as u128 * u128::from(stamp.den),
                "Не доказана постоянная частота {} кадр/с на всём исходном префиксе; несовпадение на кадре {index}",
                self.fps
            );
        }
        for marker in &self.markers {
            let ordinal = marker.stamp.ordinal;
            ensure!(
                (self.in_frame..self.out_frame).contains(&ordinal)
                    && self.start_frame.checked_add(u64::from(ordinal - self.in_frame))
                        == Some(marker.frame)
                    && marker.frame < self.end_frame
                    && facts.get(ordinal as usize) == Some(&marker.stamp),
                "Сохранённая метка исходника не совпала с физическим кадром {ordinal} для клипа V1 №{}",
                self.target
            );
        }

        // The observer preserves input PTS with -copyts, while the
        // legacy Program opens with -ss 0 and normal input normalization.
        // A nonzero container origin would shift the selected video even
        // if its own first PTS is zero. Refuse alternate video streams.
        original.witness.revalidate(&self.media)?;
        verify_legacy_input_origin(tools, &self.media, cancel)?;
        original.witness.revalidate(&self.media)?;
        check_cancel(cancel)?;
        Ok(VerifiedPlacement {
            markers: self.markers.clone(),
            witness: original.witness,
        })
    }
}

/// Whole common frame/millisecond boundary, never rounded.
fn exact_frame(ms: u64, fps: u32) -> Result<u64> {
    let ticks = u128::from(ms) * u128::from(fps);
    ensure!(
        ticks % 1_000 == 0,
        "Граница {ms} мс не лежит на точной сетке {fps} кадр/с"
    );
    Ok(u64::try_from(ticks / 1_000)?)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Проверка размещения наблюдений отменена"
    );
    Ok(())
}

fn verify_legacy_input_origin(
    tools: &MediaTools,
    media: &Media,
    cancel: &AtomicBool,
) -> Result<()> {
    check_cancel(cancel)?;
    let (path, _) = local_file(&media.path)?;
    let mut ffprobe = command(tools.ffprobe());
    ffprobe
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            "mov",
            "-enable_drefs",
            "0",
            "-use_absolute_path",
            "0",
            "-ignore_editlist",
            "0",
            "-advanced_editlist",
            "1",
            "-max_alloc",
            "33554432",
            "-max_streams",
            "16",
            "-max_pixels",
            "2088960",
            "-threads",
            "1",
            "-show_entries",
            "format=start_time:stream=codec_type",
            "-of",
            "json",
            "-i",
        ])
        .arg(path);
    let bytes = checked_output_with_cancel(
        ffprobe,
        "Проверка нуля исходной шкалы Program",
        64 * 1024,
        Duration::from_secs(8),
        Some(cancel),
    )?;
    let header: Value = serde_json::from_slice(&bytes)?;
    verify_legacy_header(&header)
}

fn verify_legacy_header(header: &Value) -> Result<()> {
    ensure!(
        header["format"]["start_time"].as_str() == Some("0.000000"),
        "Контейнер исходника должен иметь нулевое начало для точного Program"
    );
    ensure!(
        header["streams"].as_array().is_some_and(|streams| {
            streams
                .iter()
                .filter(|s| s["codec_type"].as_str() == Some("video"))
                .count()
                == 1
        }),
        "Для точного размещения нужен исходник ровно с одним видеопотоком"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{killfeed_source, timeline::TransitionKind};
    use std::{fs, path::Path};

    fn media_at(path: &str, duration_ms: u64) -> Media {
        Media {
            path: path.into(),
            duration_ms,
            has_audio: false,
        }
    }

    fn exact_stamp(index: u32, fps: u32) -> Stamp {
        Stamp {
            ordinal: index,
            pts: i64::from(index) * 1000,
            num: 1,
            den: fps * 1000,
        }
    }

    fn fake_seal() -> SourceSeal {
        SourceSeal {
            bytes: 42,
            sha256: "1".repeat(64),
        }
    }

    #[test]
    fn exact_authored_mapping_all_clocks_duplicate_time_and_model_staleness() -> Result<()> {
        for fps in [24_u32, 30, 60, 120] {
            let mut cut = Timeline::default();
            cut.base.fps = fps;
            let source = media_at("/local/selected.mp4", 3500);
            let before = cut.append_video(media_at("/local/earlier.mp4", 500))?;
            let target = cut.append_video(source.clone())?;
            cut.set_gap_before(target, 500)?;
            cut.trim_video(1, 500, 1500)?;
            let n0 = fps / 2;
            let n1 = fps * 3 / 2 - 1;
            let selected = [exact_stamp(n1, fps), exact_stamp(n0, fps)];
            let planned = PlacementPlan::new(&cut, target, &source, &fake_seal(), &selected)?;
            assert_eq!(planned.markers.len(), 2);
            assert_eq!(planned.markers[0].frame, u64::from(fps));
            assert_eq!(planned.markers[1].frame, u64::from(fps * 2 - 1));
            assert_eq!(planned.markers[0].stamp.ordinal, n0);
            assert_eq!(
                planned,
                PlacementPlan::new(
                    &cut,
                    target,
                    &source,
                    &fake_seal(),
                    &[selected[1], selected[0]]
                )?
            );
            for bad in [
                vec![],
                vec![selected[0], selected[0]],
                vec![exact_stamp(n0 - 1, fps)],
                vec![exact_stamp(n1 + 1, fps)],
            ] {
                assert!(PlacementPlan::new(&cut, target, &source, &fake_seal(), &bad).is_err());
            }
            assert!(PlacementPlan::new(&cut, before, &source, &fake_seal(), &selected).is_err());
            let wrong_path = media_at("/local/same-name-other-directory.mp4", 3500);
            assert!(
                PlacementPlan::new(&cut, target, &wrong_path, &fake_seal(), &selected).is_err()
            );

            let mut changed = cut.clone();
            changed.set_gap_before(target, 1000)?;
            assert_ne!(
                planned,
                PlacementPlan::new(&changed, target, &source, &fake_seal(), &selected)?
            );
            let mut alias = cut.clone();
            let different_fps = if fps == 24 { 60 } else { 24 };
            alias.insert_event_markers(&[EventMarker {
                frame: u64::from(different_fps),
                fps: different_fps,
                source: fake_seal(),
                stamp: exact_stamp(0, different_fps),
            }])?;
            assert!(PlacementPlan::new(&alias, target, &source, &fake_seal(), &selected).is_err());

            let mut locked = cut.clone();
            locked.set_edit_lock(Lane::V1, true)?;
            assert!(PlacementPlan::new(&locked, target, &source, &fake_seal(), &selected).is_err());
            let mut transition = cut.clone();
            transition.set_gap_before(target, 0)?;
            transition.set_transition(before, Some((TransitionKind::Dissolve, 100)))?;
            assert!(
                PlacementPlan::new(&transition, target, &source, &fake_seal(), &selected).is_err()
            );
            let mut non_grid = cut.clone();
            non_grid.trim_video(1, 501, 1500)?;
            assert!(
                PlacementPlan::new(&non_grid, target, &source, &fake_seal(), &selected).is_err()
            );
            let mut seek = cut.clone();
            seek.trim_video(1, 2500, 3500)?;
            assert!(PlacementPlan::new(
                &seek,
                target,
                &source,
                &fake_seal(),
                &[exact_stamp(fps * 3, fps)]
            )
            .is_err());
        }
        Ok(())
    }

    #[test]
    fn exact_ms_can_be_wrong_after_an_earlier_quantized_clip() -> Result<()> {
        let mut cut = Timeline::default();
        cut.base.fps = 24;
        cut.append_video(media_at("/local/one-ms.mp4", 1))?;
        let source = media_at("/local/common-grid.mp4", 1000);
        let target = cut.append_video(source.clone())?;
        cut.set_gap_before(target, 124)?;
        assert_eq!(cut.video_spans()[1].start_ms, 125);
        assert_eq!(exact_frame(125, 24)?, 3);
        assert_eq!(legacy_authoring_frame_span(&cut, 1).unwrap().0, 4);
        assert!(
            PlacementPlan::new(&cut, target, &source, &fake_seal(), &[exact_stamp(0, 24)])
                .unwrap_err()
                .to_string()
                .contains("Фактические границы")
        );
        Ok(())
    }

    #[test]
    fn physical_prefix_requires_first_outside_frame_and_exact_saved_stamp() -> Result<()> {
        let tools = MediaTools::discover()?;
        let cancelled = AtomicBool::new(false);
        let dir = tempfile::tempdir()?;
        for shifted_after_out in [false, true] {
            let path = dir.path().join(if shifted_after_out {
                "late-gap.mp4"
            } else {
                "regular.mp4"
            });
            make_fixture(&tools, &path, shifted_after_out)?;
            let media = tools.probe(&path)?;
            let fact = verify_draft_source(&tools, &media, None, 25, &cancelled)?;
            let mut cut = Timeline::default();
            cut.base.fps = 24;
            let target = cut.append_video(media.clone())?;
            cut.trim_video(0, 0, 1000)?;
            let first = fact.stamps[0];
            let exact = PlacementPlan::new(&cut, target, &media, &fact.seal, &[first])?;
            if shifted_after_out {
                assert_eq!(
                    fact.stamps[23].pts * 24,
                    i64::from(fact.stamps[23].den) * 23
                );
                assert_ne!(
                    fact.stamps[24].pts * 24,
                    i64::from(fact.stamps[24].den) * 24
                );
                assert!(exact
                    .verify(&tools, &cancelled)
                    .unwrap_err()
                    .to_string()
                    .contains("кадре 24"));
                continue;
            }

            let result = exact.verify(&tools, &cancelled)?;
            assert_eq!(result.markers[0].frame, 0);
            assert_eq!(result.markers[0].stamp, first);
            result.witness.revalidate(&media)?;
            let alias = Stamp {
                pts: first.pts * 2,
                den: first.den * 2,
                ..first
            };
            let altered_timebase = PlacementPlan::new(&cut, target, &media, &fact.seal, &[alias])?;
            assert!(altered_timebase
                .verify(&tools, &cancelled)
                .unwrap_err()
                .to_string()
                .contains("Сохранённая метка"));
            cut.trim_video(0, 0, 2000)?;
            let final_frame = killfeed_source::inspect_frame(&tools, &media, 47, &cancelled)?.stamp;
            let at_true_eof = PlacementPlan::new(&cut, target, &media, &fact.seal, &[final_frame])?;
            assert_eq!(at_true_eof.verify(&tools, &cancelled)?.markers[0].frame, 47);
            assert!(at_true_eof.verify(&tools, &AtomicBool::new(true)).is_err());

            // Original bytes, not its resolved name or the saved model,
            // govern verification and the returned short-lived witness.
            fs::write(&path, b"changed")?;
            assert!(result.witness.revalidate(&media).is_err());
            assert!(at_true_eof.verify(&tools, &cancelled).is_err());
        }
        Ok(())
    }

    fn make_fixture(tools: &MediaTools, path: &Path, shift_after_out: bool) -> Result<()> {
        let mut ffmpeg = command(tools.ffmpeg());
        ffmpeg.args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=96x54:r=24",
        ]);
        if shift_after_out {
            ffmpeg.args(["-vf", "settb=expr=1/24000,setpts='N*1000+500*gte(N,24)'"]);
        }
        let status = ffmpeg
            .args([
                "-frames:v",
                "48",
                "-fps_mode",
                "passthrough",
                "-enc_time_base",
                "filter",
                "-c:v",
                "libx264",
                "-threads:v",
                "1",
                "-pix_fmt",
                "yuv420p",
                "-video_track_timescale",
                "24000",
            ])
            .arg(path)
            .output()?;
        ensure!(
            status.status.success(),
            "Fixture encode failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
        Ok(())
    }

    #[test]
    fn legacy_header_denies_nonzero_container_origin_and_ambiguous_video() {
        let safe = serde_json::json!({
            "format":{"start_time":"0.000000"},
            "streams":[{"codec_type":"audio"},{"codec_type":"video"}],
        });
        verify_legacy_header(&safe).unwrap();
        let mut wrong = safe.clone();
        wrong["format"]["start_time"] = serde_json::json!("-0.000001");
        assert!(verify_legacy_header(&wrong).is_err());
        let mut ambiguous = safe;
        ambiguous["streams"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"codec_type":"video"}));
        assert!(verify_legacy_header(&ambiguous).is_err());
    }
}
