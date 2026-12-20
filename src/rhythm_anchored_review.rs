//! Read-only review of a finite, user-authored Rhythm series. A review
//! retains metadata identity, not decoded samples or detection evidence.

use crate::{
    compose::canonical_program_frames,
    media::is_local,
    media_source_witness::MediaSourceWitness,
    rhythm::{BeatMarker, MAX_RHYTHM_ANALYSIS_MS, RHYTHM_SAMPLE_RATE},
    rhythm_anchored_series::{plan_anchored_rhythm_series, AnchoredRhythmPlan},
    timeline::{AudioClip, Timeline, Track, TrackKind},
    track_locks::Lane,
};
use anyhow::{ensure, Context, Result};
use std::ops::Range;

const A1: u8 = 0;
const SAMPLES_PER_MS: u64 = RHYTHM_SAMPLE_RATE as u64 / 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnchoredRhythmSelection {
    pub clip_id: u64,
    pub offset_ms: u64,
    pub duration_ms: u64,
    /// Absolute Program samples at 48 kHz, not offsets in the audio file.
    pub first: u64,
    pub second: u64,
    pub count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Clock {
    selection_in: u64,
    selection_out: u64,
    authored_out: u64,
    program_out: u64,
    fps: u32,
}

impl Clock {
    fn bounds(self) -> Range<u64> {
        self.selection_in
            ..self
                .selection_out
                .min(self.authored_out)
                .min(self.program_out)
    }
}

/// One detached candidate. Its live source receipt is neither serialized
/// nor a replacement for the editor's project, revision and modal guards.
#[derive(Debug)]
pub struct AnchoredRhythmReview {
    request: AnchoredRhythmSelection,
    clip: AudioClip,
    lane: Track,
    clock: Clock,
    installed: Vec<BeatMarker>,
    plan: AnchoredRhythmPlan,
    source: MediaSourceWitness,
}

impl AnchoredRhythmReview {
    pub fn plan(&self) -> &AnchoredRhythmPlan {
        &self.plan
    }

    pub fn request(&self) -> AnchoredRhythmSelection {
        self.request
    }

    pub fn revalidate(&self, timeline: &Timeline, request: AnchoredRhythmSelection) -> Result<()> {
        ensure!(
            request == self.request,
            "Клип, участок или параметры ручной сетки изменились. Проверьте сетку заново."
        );
        ensure!(
            timeline.beat_markers == self.installed,
            "Маркеры проекта изменились. Проверьте сетку заново."
        );
        let (clip, lane) = selected_a1(timeline, request.clip_id)?;
        ensure!(
            clip == &self.clip
                && clip.path.as_os_str() == self.clip.path.as_os_str()
                && clip.gain.to_bits() == self.clip.gain.to_bits()
                && lane == &self.lane,
            "Исходник, обрезка, положение или дорожка A1 изменились. Проверьте сетку заново."
        );
        let clock = checked_clock(timeline, clip, request)?;
        ensure!(
            clock == self.clock,
            "Кадровый такт или длительность Program изменились. Проверьте сетку заново."
        );
        check_sample_mapping(timeline, request, clock, &self.plan.samples)?;
        self.source
            .revalidate_at(&clip.path)
            .context("Оригинал A1 изменился или недоступен. Маркеры не изменились.")
    }

    /// The caller sets the editor's Undo boundary. This method has no
    /// persistent writes, and an all-reused plan does not invoke the setter.
    pub fn apply(
        &self,
        timeline: &mut Timeline,
        request: AnchoredRhythmSelection,
    ) -> Result<usize> {
        self.revalidate(timeline, request)?;
        if self.plan.added == 0 {
            return Ok(0);
        }
        timeline.set_beat_markers(self.plan.next.clone())?;
        Ok(self.plan.added)
    }
}

/// Check the bounded series and its exact mapping before touching the one
/// original. Review opens only a metadata witness and never decodes audio.
pub fn prepare_anchored_rhythm_review(
    timeline: &Timeline,
    request: AnchoredRhythmSelection,
) -> Result<AnchoredRhythmReview> {
    let (clip, lane) = selected_a1(timeline, request.clip_id)?;
    let clock = checked_clock(timeline, clip, request)?;
    let plan = plan_anchored_rhythm_series(
        clock.bounds(),
        request.first,
        request.second,
        request.count,
        &timeline.beat_markers,
    )?;
    check_sample_mapping(timeline, request, clock, &plan.samples)?;
    let source = MediaSourceWitness::capture(&clip.path)
        .context("Для ручной сетки нужен доступный локальный оригинал A1 без подмены или ссылки")?;
    Ok(AnchoredRhythmReview {
        request,
        clip: clip.clone(),
        lane: lane.clone(),
        clock,
        installed: timeline.beat_markers.clone(),
        plan,
        source,
    })
}

fn selected_a1(timeline: &Timeline, id: u64) -> Result<(&AudioClip, &Track)> {
    ensure!(
        !timeline.track_locks.is_edit_locked(Lane::Audio(A1)),
        "Снимите блокировку редактирования A1 перед проверкой ручной сетки."
    );
    let mut matching = timeline.audio.iter().filter(|clip| clip.id == id);
    let clip = matching
        .next()
        .filter(|clip| id != 0 && clip.track == A1)
        .context("Выберите размещённый независимый аудиоклип на A1.")?;
    ensure!(
        matching.next().is_none() && !timeline.detached_audio.contains_key(&id),
        "Ручной сетке нужен один независимый оригинал A1, не отделённый или связанный звук V1."
    );
    let lane = timeline
        .tracks(TrackKind::Audio)
        .iter()
        .find(|track| track.id == A1)
        .context("Дорожка A1 не найдена.")?;
    ensure!(
        clip.path.is_absolute() && is_local(&clip.path),
        "Ручной сетке нужен прямой локальный оригинал A1."
    );
    Ok((clip, lane))
}

fn checked_clock(
    timeline: &Timeline,
    clip: &AudioClip,
    request: AnchoredRhythmSelection,
) -> Result<Clock> {
    ensure!(
        (1..=MAX_RHYTHM_ANALYSIS_MS).contains(&request.duration_ms),
        "Длительность участка ручной сетки: от 1 мс до {} с.",
        MAX_RHYTHM_ANALYSIS_MS / 1_000
    );
    let offset_out = request
        .offset_ms
        .checked_add(request.duration_ms)
        .context("Слишком большой участок ручной сетки.")?;
    ensure!(
        clip.in_ms < clip.out_ms
            && clip.out_ms <= clip.source_duration_ms
            && offset_out <= clip.out_ms - clip.in_ms,
        "Участок ручной сетки должен полностью находиться в обрезке клипа A1."
    );
    // Both positions are on Program. Source IN was checked for containment,
    // but must not be added here a second time.
    let at = |offset: u64| -> Result<u64> {
        clip.start_ms
            .checked_add(offset)
            .context("Позиция участка не помещается на таймлайне.")
            .and_then(to_samples)
    };
    let selection_in = at(request.offset_ms)?;
    let selection_out = at(offset_out)?;

    // The existing scheduler expects valid transition/Native geometry.
    // Validate without copying the Timeline (no files are opened here).
    timeline
        .validate()
        .context("Недопустимый таймлайн для ручной сетки.")?;
    let authored_out = to_samples(timeline.duration_ms())?;
    let fps = timeline.base.fps;
    let frames = canonical_program_frames(timeline)?;
    let rate = u128::from(fps);
    // Compose rounds cumulative frame-to-audio positions to nearest, ties
    // up; validated Native rates divide 48000, so the same expression is
    // exact there. Widen before multiplying and do not round through ms.
    let program_out =
        u64::try_from((u128::from(frames) * u128::from(RHYTHM_SAMPLE_RATE) + rate / 2) / rate)
            .context("Конец Program не помещается в звуковой такт 48 кГц.")?;
    let clock = Clock {
        selection_in,
        selection_out,
        authored_out,
        program_out,
        fps,
    };
    ensure!(
        !clock.bounds().is_empty(),
        "Выбранный участок не содержит отсчётов до конца Program."
    );
    Ok(clock)
}

fn to_samples(ms: u64) -> Result<u64> {
    ms.checked_mul(SAMPLES_PER_MS)
        .context("Позиция не помещается в звуковой такт 48 кГц.")
}

fn check_sample_mapping(
    timeline: &Timeline,
    request: AnchoredRhythmSelection,
    clock: Clock,
    samples: &[u64],
) -> Result<()> {
    for &sample in samples {
        ensure!(
            clock.bounds().contains(&sample)
                && timeline.map_rhythm_sample(
                    request.clip_id,
                    request.offset_ms,
                    sample - clock.selection_in,
                )? == sample,
            "Метка выходит из участка или не совпадает с тактом клипа и Program."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Media;
    use std::{fs, path::Path};

    const SOURCE_ID: u64 = 7;

    fn fixture(original: &Path) -> Result<(Timeline, AnchoredRhythmSelection)> {
        let mut cut = Timeline::default();
        cut.base.fps = 24;
        cut.append_video(Media {
            path: original.with_file_name("other-picture.mp4"),
            duration_ms: 2_000,
            has_audio: true,
        })?;
        cut.audio.push(AudioClip {
            id: SOURCE_ID,
            path: original.to_owned(),
            source_duration_ms: 6_000,
            in_ms: 137,
            out_ms: 3_137,
            start_ms: 401,
            gain: 0.75,
            track: 0,
        });
        cut.audio.push(AudioClip {
            id: 8,
            path: original.with_file_name("other-audio.wav"),
            source_duration_ms: 2_000,
            in_ms: 0,
            out_ms: 2_000,
            start_ms: 0,
            gain: 0.25,
            track: 1,
        });
        cut.validate()?;
        Ok((
            cut,
            AnchoredRhythmSelection {
                clip_id: SOURCE_ID,
                offset_ms: 33,
                duration_ms: 1_903,
                first: 21_103,
                second: 40_440,
                count: 5,
            },
        ))
    }

    #[test]
    fn exact_program_positions_apply_once_and_only_the_existing_markers_change() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("original.wav");
        // Metadata witness only: syntax or contents of this file are not
        // certified by the manual tool. Real audio belongs to integration QA.
        fs::write(&source, b"local original receipt only")?;
        let (mut cut, request) = fixture(&source)?;
        let before_markers = vec![
            BeatMarker {
                id: 11,
                sample: 21_102,
            },
            BeatMarker {
                id: 70,
                sample: 40_440,
            },
            BeatMarker {
                id: 44,
                sample: 98_452,
            },
        ];
        cut.set_beat_markers(before_markers.clone())?;
        let project = dir.path().join("manual.kadrs");
        cut.save(&project)?;
        let original_project = fs::read(&project)?;
        let original_cut = serde_json::to_vec(&cut)?;
        let review = prepare_anchored_rhythm_review(&cut, request)?;
        assert_eq!(review.request(), request);
        assert_eq!(
            review.plan().samples,
            [21_103, 40_440, 59_777, 79_114, 98_451]
        );
        assert_eq!((review.plan().added, review.plan().reused), (4, 1));
        assert_eq!(review.plan().period, 19_337);
        assert_eq!(serde_json::to_vec(&cut)?, original_cut);
        assert_eq!(review.apply(&mut cut, request)?, 4);
        for marker in &before_markers {
            assert!(cut.beat_markers.contains(marker));
        }
        assert_eq!(
            cut.beat_markers
                .iter()
                .filter(|m| !before_markers.contains(m))
                .map(|m| m.id)
                .collect::<Vec<_>>(),
            [71, 72, 73, 74]
        );
        let expected = cut.beat_markers.clone();
        let mut unchanged = cut.clone();
        unchanged.set_beat_markers(before_markers)?;
        assert_eq!(serde_json::to_vec(&unchanged)?, original_cut);
        assert_eq!(fs::read(&project)?, original_project);
        assert_eq!(fs::read(&source)?, b"local original receipt only");

        // A second Apply is stale. Fresh review sees all exact matches
        // and does not sort, rewrite or publish anything.
        assert!(review.apply(&mut cut, request).is_err());
        assert_eq!(cut.beat_markers, expected);
        let all_reused = prepare_anchored_rhythm_review(&cut, request)?;
        assert_eq!((all_reused.plan().added, all_reused.plan().reused), (0, 5));
        assert_eq!(all_reused.apply(&mut cut, request)?, 0);
        assert_eq!(cut.beat_markers, expected);
        Ok(())
    }

    #[test]
    fn refuses_wrong_owner_bad_trim_off_series_and_exact_render_out() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("original.wav"); // Missing until all pure checks pass.
        let (mut cut, request) = fixture(&source)?;
        assert!(prepare_anchored_rhythm_review(&cut, request).is_err());
        assert!(prepare_anchored_rhythm_review(
            &cut,
            AnchoredRhythmSelection {
                clip_id: 8,
                ..request
            }
        )
        .unwrap_err()
        .to_string()
        .contains("независимый аудиоклип"));
        assert!(prepare_anchored_rhythm_review(
            &cut,
            AnchoredRhythmSelection {
                offset_ms: u64::MAX,
                ..request
            }
        )
        .unwrap_err()
        .to_string()
        .contains("Слишком большой участок"));
        assert!(prepare_anchored_rhythm_review(
            &cut,
            AnchoredRhythmSelection {
                duration_ms: 2_968,
                ..request
            }
        )
        .unwrap_err()
        .to_string()
        .contains("обрезке"));
        let mut long_cut = cut.clone();
        long_cut.audio[0].source_duration_ms = MAX_RHYTHM_ANALYSIS_MS + 1;
        long_cut.audio[0].in_ms = 0;
        long_cut.audio[0].out_ms = MAX_RHYTHM_ANALYSIS_MS + 1;
        let oversized = AnchoredRhythmSelection {
            offset_ms: 0,
            duration_ms: MAX_RHYTHM_ANALYSIS_MS + 1,
            ..request
        };
        assert!(prepare_anchored_rhythm_review(&long_cut, oversized)
            .unwrap_err()
            .to_string()
            .contains("120 с"));
        cut.set_beat_markers(vec![BeatMarker {
            id: 1,
            sample: 59_778,
        }])?;
        let before = serde_json::to_vec(&cut)?;
        let conflict = prepare_anchored_rhythm_review(&cut, request).unwrap_err();
        assert!(!format!("{conflict:#}").contains("локальный оригинал"));
        assert_eq!(serde_json::to_vec(&cut)?, before);

        cut.audio.clear();
        let video = cut.base.clips[0].id;
        let detached = cut.detach_source_audio(video, 1, A1)?;
        assert!(prepare_anchored_rhythm_review(
            &cut,
            AnchoredRhythmSelection {
                clip_id: detached,
                ..request
            }
        )
        .unwrap_err()
        .to_string()
        .contains("отделённый"));

        let (mut cut, request) = fixture(&source)?;
        // Authored duration 2501 ms ends at sample 120048, but nearest
        // legacy 24p gives exactly 60 frames / 120000 actual samples.
        cut.audio[0].start_ms = 0;
        cut.audio[0].out_ms = 2_638;
        let tail = AnchoredRhythmSelection {
            offset_ms: 0,
            duration_ms: 2_501,
            first: 71_999,
            second: 95_999,
            count: 3,
            ..request
        };
        fs::write(&source, b"existing")?;
        let review = prepare_anchored_rhythm_review(&cut, tail)?;
        assert_eq!(review.plan().samples.last(), Some(&119_999));
        let out = AnchoredRhythmSelection {
            first: 72_000,
            second: 96_000,
            ..tail
        };
        assert!(prepare_anchored_rhythm_review(&cut, out).is_err());
        let narrowed = AnchoredRhythmSelection {
            duration_ms: 2_499,
            ..tail
        };
        assert!(prepare_anchored_rhythm_review(&cut, narrowed).is_err());
        Ok(())
    }

    #[test]
    fn stale_request_track_cut_markers_exact_path_and_local_file_refuse_atomically() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("original.wav");
        let lexical = dir.path().join(".").join("original.wav");
        fs::write(&source, b"one input")?;
        let (mut cut, request) = fixture(&lexical)?;
        // Mute and SYNC are not edit locks. This operation adds manual
        // metadata, not proof that the original is playing or was heard.
        cut.set_track_enabled(TrackKind::Audio, A1, false)?;
        cut.set_sync_lock(A1, true)?;
        let review = prepare_anchored_rhythm_review(&cut, request)?;
        assert_eq!(review.plan().added, 5);
        let original = serde_json::to_vec(&cut)?;
        let invalid = AnchoredRhythmSelection {
            offset_ms: 34,
            ..request
        };
        assert!(review.apply(&mut cut, invalid).is_err());
        assert_eq!(serde_json::to_vec(&cut)?, original);

        let mut stale_cut = cut.clone();
        stale_cut.audio[0].path = source.clone();
        assert_eq!(stale_cut, cut); // PathBuf tolerates the alternate spelling.
        assert_ne!(stale_cut.audio[0].path.as_os_str(), lexical.as_os_str());
        assert!(review.apply(&mut stale_cut, request).is_err());

        stale_cut = cut.clone();
        stale_cut.set_edit_lock(Lane::Audio(A1), true)?;
        assert!(prepare_anchored_rhythm_review(&stale_cut, request).is_err());
        assert!(review.apply(&mut stale_cut, request).is_err());
        stale_cut = cut.clone();
        stale_cut.audio[0].in_ms += 1;
        assert!(review.apply(&mut stale_cut, request).is_err());
        stale_cut = cut.clone();
        stale_cut.base.fps = 60;
        assert!(review.apply(&mut stale_cut, request).is_err());
        stale_cut = cut.clone();
        stale_cut.set_beat_markers(vec![BeatMarker { id: 1, sample: 123 }])?;
        assert!(review.apply(&mut stale_cut, request).is_err());

        let mut silent = cut.clone();
        silent.audio[0].gain = 0.0;
        let review_silent = prepare_anchored_rhythm_review(&silent, request)?;
        silent.audio[0].gain = -0.0;
        assert!(review_silent.apply(&mut silent, request).is_err());

        let old = dir.path().join("original-moved.wav");
        fs::rename(&source, old)?;
        assert!(review.apply(&mut cut, request).is_err());
        fs::write(&source, b"one input")?; // Same path and bytes; different inode.
        assert!(review.apply(&mut cut, request).is_err());
        assert_eq!(serde_json::to_vec(&cut)?, original);
        let refreshed = prepare_anchored_rhythm_review(&cut, request)?;
        assert_eq!(refreshed.apply(&mut cut, request)?, 5);
        Ok(())
    }
}
