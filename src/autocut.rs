//! Deterministic, nondestructive beat-cut planning on the authored 48 kHz clock.
//!
//! The first and last grid beats bound the candidate. Internal cut starts are
//! every Nth beat from the first, minus explicitly excluded interior cuts.
//! Source order is strict round-robin: every selected V1 clip is used within
//! its existing trim, and successive picks of that clip never reuse time.
//! No effects or other lanes are copied; embedded video sound stays muted.

use crate::autocut_grid::AutoCutGrid;
use crate::foundation::clock::FrameRate;
use crate::model::{Clip, Project};
use crate::rhythm::{BeatMarker, RHYTHM_SAMPLE_RATE};
use crate::timeline::{AudioClip, Timeline, TrackKind};
use anyhow::{ensure, Context, Result};
use std::collections::HashSet;

pub const MAX_AUTOCUT_DECISIONS: usize = 18;
pub const MAX_AUTOCUT_DURATION_MS: u64 = 45_000;
pub const MIN_AUTOCUT_CLIP_MS: u64 = 250;
pub const MAX_AUTOCUT_CLIP_MS: u64 = 3_000;

const RATE: u64 = RHYTHM_SAMPLE_RATE as u64;
const SAMPLES_PER_MS: u64 = RATE / 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoCutOptions {
    pub every_beats: u8,
    pub min_clip_ms: u64,
}

impl Default for AutoCutOptions {
    fn default() -> Self {
        Self {
            every_beats: 2,
            min_clip_ms: 400,
        }
    }
}

impl AutoCutOptions {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=4).contains(&self.every_beats),
            "Шаг авточерновика должен быть от 1 до 4 долей"
        );
        ensure!(
            (MIN_AUTOCUT_CLIP_MS..=MAX_AUTOCUT_CLIP_MS).contains(&self.min_clip_ms),
            "Минимум для склейки должен быть {MIN_AUTOCUT_CLIP_MS}–{MAX_AUTOCUT_CLIP_MS} мс"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoCutDecision {
    pub source_id: u64,
    pub source_in_ms: u64,
    pub source_out_ms: u64,
    pub start_ms: u64,
    pub end_ms: u64,
    /// Original project audio-clock position of the requested start beat.
    pub beat_sample: u64,
    /// Actual native frame index relative to draft start.
    pub frame: u64,
    /// Projected cut sample minus requested beat on the original (48 kHz)
    /// clock, accounting for the rounded soundtrack anchor. Positive is late.
    pub error_samples: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AutoCutPlan {
    pub timeline: Timeline,
    pub decisions: Vec<AutoCutDecision>,
}

#[derive(Debug, Clone, Copy)]
struct Edge {
    beat: u64,
    frame: u64,
    ms: u64,
}

fn rounded(num: u128, den: u64) -> u64 {
    // All callers have prevalidated the 45-second draft span, or divide
    // an existing u64 sample position by 48. The result always fits u64.
    ((num + u128::from(den / 2)) / u128::from(den)) as u64
}

fn quantize_edge(beat: u64, head: u64, clock: FrameRate) -> Result<Edge> {
    let phase = clock.phase_at_audio_sample(beat - head, RHYTHM_SAMPLE_RATE)?;
    // Nearest native frame; an exact half-frame tie goes to the later frame.
    let frame = phase.frame().get()
        + u64::from(phase.fraction_numerator() * 2 >= phase.fraction_denominator());
    let ms = rounded(u128::from(frame) * 1_000, u64::from(clock.numerator()));
    // The ordinary composer uses round(ms * FPS / 1000). Since the validated
    // integer FPS is ≤240, this nearest-ms representation maps back exactly.
    debug_assert_eq!(
        rounded(u128::from(ms) * u128::from(clock.numerator()), 1_000),
        frame
    );
    Ok(Edge { beat, frame, ms })
}

fn source_soundtrack<'a>(t: &'a Timeline, grid: &AutoCutGrid) -> Result<&'a AudioClip> {
    let clip = t
        .audio
        .iter()
        .find(|c| c.id == grid.audio_id)
        .context("Выбранная звуковая дорожка исчезла из проекта")?;
    ensure!(
        t.is_track_enabled(TrackKind::Audio, clip.track),
        "Включите дорожку с выбранным звуком"
    );
    ensure!(
        clip.gain.is_finite() && clip.gain > 0.0,
        "Громкость выбранного звука должна быть выше нуля"
    );
    ensure!(
        !t.detached_audio.contains_key(&clip.id),
        "Выберите самостоятельный звук на A-дорожке, не отделённый звук V1"
    );
    Ok(clip)
}

fn sources<'a>(t: &'a Timeline, ids: &[u64]) -> Result<Vec<&'a Clip>> {
    ensure!(
        (2..=MAX_AUTOCUT_DECISIONS).contains(&ids.len()),
        "Выберите от 2 до {MAX_AUTOCUT_DECISIONS} клипов V1"
    );
    let mut seen = HashSet::with_capacity(ids.len());
    let seams: HashSet<_> = t.transitions.iter().map(|seam| seam.after_id).collect();
    ids.iter()
        .map(|&id| {
            ensure!(seen.insert(id), "Клип V1 №{id} выбран повторно");
            let index = t
                .base
                .clips
                .iter()
                .position(|c| c.id == id)
                .with_context(|| format!("Клип V1 №{id} не найден"))?;
            let clip = &t.base.clips[index];
            ensure!(
                t.primary_retime(id).is_identity() && t.speed_curve(id).is_none(),
                "Клип V1 №{id}: авточерновик использует только видео с обычной скоростью 1×"
            );
            ensure!(
                !seams.contains(&id)
                    && !index
                        .checked_sub(1)
                        .is_some_and(|left| seams.contains(&t.base.clips[left].id)),
                "Клип V1 №{id} участвует в переходе; выберите другой источник"
            );
            ensure!(
                t.linked_audio_for_video(id).is_none(),
                "Клип V1 №{id} имеет отделённый звук; выберите другой источник"
            );
            Ok(clip)
        })
        .collect()
}

fn chosen_boundaries(grid: &AutoCutGrid, exclusions: &[u64], stride: usize) -> Result<Vec<u64>> {
    let last = grid.samples.len() - 1; // AutoCutGrid is validated by the caller.
    ensure!(
        exclusions.len() <= last - 1,
        "Слишком много исключённых границ"
    );
    let mut excluded = HashSet::<u64>::with_capacity(exclusions.len());
    for &sample in exclusions {
        ensure!(excluded.insert(sample), "Граница исключена дважды");
        let index = grid
            .samples
            .binary_search(&sample)
            .map_err(|_| anyhow::anyhow!("Исключённой границы нет в выбранной сетке"))?;
        ensure!(
            index != 0 && index != last && index % stride == 0,
            "Можно исключить только внутреннюю склейку текущего шага"
        );
    }
    let mut result = Vec::with_capacity((last / stride).saturating_add(2));
    result.push(grid.samples[0]);
    for i in (stride..last).step_by(stride) {
        let sample = grid.samples[i];
        if !excluded.contains(&sample) {
            result.push(sample);
        }
    }
    result.push(grid.samples[last]);
    ensure!(
        (2..=MAX_AUTOCUT_DECISIONS).contains(&(result.len() - 1)),
        "Нужно 2–{MAX_AUTOCUT_DECISIONS} отрезков. Измените шаг или длину выбранного фрагмента."
    );
    Ok(result)
}

/// Produce an independent, ordinary editable timeline. The input is never
/// changed or written. Media availability/probing is a preview responsibility.
///
/// Source sound starts at its nearest millisecond (≤24 samples of rounding).
/// Picture boundaries are first snapped on the exact native frame grid; only
/// their editable cumulative millisecond representation is rounded afterward.
pub fn plan_autocut(
    t: &Timeline,
    grid: &AutoCutGrid,
    video_ids: &[u64],
    excluded_samples: &[u64],
    options: AutoCutOptions,
) -> Result<AutoCutPlan> {
    ensure!(
        t.native_v1.is_none(),
        "Автомонтаж пока не переносит точные кадровые интервалы V1; используйте совместимую ветку"
    );
    ensure!(
        t.track_locks.is_empty(),
        "Автомонтаж пока не переносит блокировки дорожек; используйте совместимую незаблокированную ветку"
    );
    options.validate()?;
    grid.validate()?;
    t.validate()
        .context("Исходный таймлайн не прошёл проверку")?;
    let audio = source_soundtrack(t, grid)?;
    let chosen = sources(t, video_ids)?;
    let cuts = chosen_boundaries(grid, excluded_samples, usize::from(options.every_beats))?;
    ensure!(
        cuts.len() > chosen.len(),
        "Не хватает отрезков для всех выбранных клипов V1. Уменьшите число источников или шаг."
    );

    let head = cuts[0];
    let tail = *cuts.last().expect("nonempty validated grid");
    ensure!(
        tail - head <= MAX_AUTOCUT_DURATION_MS * SAMPLES_PER_MS,
        "Авточерновик ограничен 45 секундами"
    );
    let source_start = audio
        .start_ms
        .checked_mul(SAMPLES_PER_MS)
        .context("Начало выбранного звука вне поддерживаемой шкалы")?;
    let source_end = audio
        .end_ms()
        .checked_mul(SAMPLES_PER_MS)
        .context("Конец выбранного звука вне поддерживаемой шкалы")?;
    ensure!(
        source_start <= head && tail < source_end,
        "Сетка выходит за пределы выбранного звука"
    );
    let anchor_ms = rounded(u128::from(head), SAMPLES_PER_MS);
    let anchor_sample = anchor_ms
        .checked_mul(SAMPLES_PER_MS)
        .context("Начало авточерновика вне шкалы звука")?;
    let audio_in_ms = audio
        .in_ms
        .checked_add(anchor_ms - audio.start_ms)
        .context("Начало авточерновика вне шкалы источника")?;
    let fps = u64::from(t.base.fps);
    let clock = FrameRate::new(t.base.fps, 1)?;
    let edges: Vec<_> = cuts
        .iter()
        .map(|&beat| quantize_edge(beat, head, clock))
        .collect::<Result<_>>()?;
    let length = edges.last().expect("validated cut edges").ms;
    let audio_out_ms = audio_in_ms
        .checked_add(length)
        .context("Конец авточерновика вне шкалы звука")?;
    ensure!(
        audio_out_ms <= audio.out_ms,
        "Округлённый последний кадр выходит за обрезку выбранного звука. Выберите более ранний конец."
    );

    let mut timeline = Timeline {
        base: Project {
            width: t.base.width,
            height: t.base.height,
            fps: t.base.fps,
            clips: Vec::with_capacity(edges.len() - 1),
        },
        ..Timeline::default()
    };
    let mut cursors: Vec<_> = chosen.iter().map(|clip| clip.in_ms).collect();
    let mut decisions = Vec::with_capacity(edges.len() - 1);
    for (index, cut) in edges.windows(2).enumerate() {
        let [first, last] = [cut[0], cut[1]];
        ensure!(
            last.frame > first.frame
                && (last.frame - first.frame) * 1_000 >= options.min_clip_ms * fps,
            "Отрезок №{} короче {} мс на сетке {} кадр/с. Увеличьте шаг или исключите соседнюю склейку.",
            index + 1,
            options.min_clip_ms,
            fps
        );
        let duration = last.ms - first.ms;
        let pick = index % chosen.len();
        let clip = chosen[pick];
        let source_in_ms = cursors[pick];
        let source_out_ms = source_in_ms.checked_add(duration).filter(|&end| end <= clip.out_ms)
            .with_context(|| format!(
                "Клип V1 №{}: для отрезка №{} нужно ещё {} мс, доступно {} мс. Переставьте или выберите более длинный источник.",
                clip.id, index + 1, duration, clip.out_ms - source_in_ms
            ))?;
        let frame_sample = rounded(u128::from(first.frame) * u128::from(RATE), fps);
        let error_samples = i64::try_from(
            i128::from(anchor_sample) + i128::from(frame_sample) - i128::from(first.beat),
        )
        .context("Ошибка синхронизации вне представимого диапазона")?;
        timeline.base.clips.push(Clip {
            id: u64::try_from(index)? + 1,
            media: clip.media.clone(),
            in_ms: source_in_ms,
            out_ms: source_out_ms,
            blur_frames: 0,
            volume: 0.0,
        });
        cursors[pick] = source_out_ms;
        decisions.push(AutoCutDecision {
            source_id: clip.id,
            source_in_ms,
            source_out_ms,
            start_ms: first.ms,
            end_ms: last.ms,
            beat_sample: first.beat,
            frame: first.frame,
            error_samples,
        });
    }
    let audio_id = timeline.fresh_id()?;
    timeline.audio.push(AudioClip {
        id: audio_id,
        path: audio.path.clone(),
        source_duration_ms: audio.source_duration_ms,
        in_ms: audio_in_ms,
        out_ms: audio_out_ms,
        start_ms: 0,
        gain: audio.gain,
        track: 0,
    });
    // Keep beat guides even where the user removed a picture cut. Rebase to
    // the actual rounded soundtrack for future editing, not to the picture's
    // approximate millisecond edges. The first beat can move just outside
    // the audio anchor (≤24 samples); pin that single guide to frame zero.
    let end_sample = length * SAMPLES_PER_MS;
    let marks = grid
        .samples
        .iter()
        .map(|&beat| beat.saturating_sub(anchor_sample))
        .take_while(|&sample| sample <= end_sample)
        .enumerate()
        .map(|(i, sample)| BeatMarker {
            id: i as u64 + 1,
            sample,
        })
        .collect();
    timeline.set_beat_markers(marks)?;
    timeline.validate().context("Черновик не прошёл проверку")?;
    Ok(AutoCutPlan {
        timeline,
        decisions,
    })
}
