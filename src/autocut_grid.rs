//! Beat input for a *proposed* AutoCut draft. A grid is either an explicit
//! selection of existing authored project markers, or a confident result
//! from the real, trimmed original audio. Neither path edits the project,
//! extrapolates new beats, or silently falls back to the other path.

use crate::{
    media::MediaTools,
    media_source_witness::MediaSourceWitness,
    rhythm::{
        analyze_rhythm, MAX_BEAT_MARKER_SAMPLE, MAX_RHYTHM_BPM, MIN_RHYTHM_BPM, RHYTHM_SAMPLE_RATE,
    },
    rhythm_decode::{decode_rhythm_audio, decode_rhythm_audio_reviewed},
    timeline::{AudioClip, Timeline, TrackKind},
};
use anyhow::{ensure, Context, Result};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

const SAMPLES_PER_MS: u64 = RHYTHM_SAMPLE_RATE as u64 / 1_000;
pub const MAX_AUTOCUT_WINDOW_MS: u64 = 45_000;
pub const MIN_AUTOCUT_BEATS: usize = 4;
pub const MAX_AUTOCUT_BEATS: usize =
    MAX_AUTOCUT_WINDOW_MS as usize * MAX_RHYTHM_BPM as usize / 60_000 + 1;
/// Rhythm's heuristic is not a probability. Keep AutoCut out of its weakest
/// admitted score/margin tail; the editor can still show those onsets or
/// offer an explicitly reviewed authored grid instead.
pub const MIN_AUTOCUT_CONFIDENCE: f32 = 0.62;

#[derive(Clone, Debug, PartialEq)]
pub struct AutoCutGrid {
    pub audio_id: u64,
    /// Strictly increasing, absolute authored 48 kHz program coordinates.
    pub samples: Vec<u64>,
    /// Some for measured Rhythm confidence, None for explicitly confirmed
    /// existing project markers. Public input still needs validation.
    pub confidence: Option<f32>,
}

/// A measured grid and the local identity of the actual audio decoded for it.
/// No receipt is created by the compatibility analyzer or by manual markers.
#[derive(Clone, Debug)]
pub struct ReviewedAutoCutGrid {
    grid: AutoCutGrid,
    source: Arc<MediaSourceWitness>,
}

/// The measured soundtrack no longer names the file behind the analysis.
/// Match this type (including through context) to retire an analyzed draft;
/// ordinary render errors need not discard good measurement.
#[derive(Debug)]
pub struct AutoCutSourceChanged(anyhow::Error);

impl std::fmt::Display for AutoCutSourceChanged {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("Исходный звук изменился после анализа. Проанализируйте его заново.")
    }
}

impl std::error::Error for AutoCutSourceChanged {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

impl ReviewedAutoCutGrid {
    pub fn grid(&self) -> &AutoCutGrid {
        &self.grid
    }

    pub fn revalidate(&self) -> Result<()> {
        self.source.revalidate().map_err(AutoCutSourceChanged)?;
        Ok(())
    }

    pub(crate) fn canonical_path(&self) -> &Path {
        self.source.canonical_path()
    }

    pub(crate) fn revalidate_at(&self, path: &Path) -> Result<()> {
        self.source
            .revalidate_at(path)
            .map_err(AutoCutSourceChanged)?;
        Ok(())
    }
}

impl AutoCutGrid {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.audio_id != 0,
            "AutoCut requires a selected original A-lane audio item"
        );
        ensure!(
            (MIN_AUTOCUT_BEATS..=MAX_AUTOCUT_BEATS).contains(&self.samples.len()),
            "AutoCut needs {MIN_AUTOCUT_BEATS}–{MAX_AUTOCUT_BEATS} supported beats"
        );
        ensure!(
            self.confidence
                .is_none_or(|score| (MIN_AUTOCUT_CONFIDENCE..=1.0).contains(&score)),
            "Rhythm did not establish a sufficiently confident AutoCut grid"
        );
        ensure!(
            self.samples.last().copied().unwrap_or(u64::MAX) <= MAX_BEAT_MARKER_SAMPLE
                && self.samples.windows(2).all(|pair| pair[0] < pair[1]),
            "AutoCut beats must be strictly increasing program samples within the first 24 hours"
        );
        let first = self.samples[0];
        let last = *self.samples.last().expect("validated beat count");
        ensure!(
            last - first <= MAX_AUTOCUT_WINDOW_MS * SAMPLES_PER_MS,
            "AutoCut accepts at most {MAX_AUTOCUT_WINDOW_MS} ms of authored program time"
        );

        // Fit one grid to the ENTIRE input, rather than accepting a series
        // whose neighbors only look locally similar (accumulating tempo
        // drift), or quietly deleting a stray marker. Offsets relative to
        // the first beat keep all arithmetic exactly representable here.
        let n = self.samples.len() as f64;
        let x_center = (n - 1.0) / 2.0;
        let mean = self
            .samples
            .iter()
            .map(|&s| (s - first) as f64)
            .sum::<f64>()
            / n;
        let (cov, vary) =
            self.samples
                .iter()
                .enumerate()
                .fold((0.0, 0.0), |(cov, vary), (i, &s)| {
                    let x = i as f64 - x_center;
                    (cov + x * ((s - first) as f64 - mean), vary + x * x)
                });
        let period = cov / vary;
        let minute = f64::from(RHYTHM_SAMPLE_RATE) * 60.0;
        // Allow one sample of integer quantization at the detector's
        // tempo endpoints; don't permit arbitrarily dense/sparse notes.
        ensure!(
            (minute / f64::from(MAX_RHYTHM_BPM) - 1.0..=minute / f64::from(MIN_RHYTHM_BPM) + 1.0)
                .contains(&period),
            "AutoCut beat tempo must be within {MIN_RHYTHM_BPM}–{MAX_RHYTHM_BPM} BPM"
        );
        let phase_tolerance = (42.0 * SAMPLES_PER_MS as f64).max(period * 0.065);
        let interval_tolerance = (70.0 * SAMPLES_PER_MS as f64).max(period * 0.13);
        ensure!(
            self.samples.iter().enumerate().all(|(i, &s)| {
                let expected = mean + (i as f64 - x_center) * period;
                ((s - first) as f64 - expected).abs() <= phase_tolerance
            }) && self.samples.windows(2).all(|pair| {
                ((pair[1] - pair[0]) as f64 - period).abs() <= interval_tolerance
            }),
            "AutoCut requires one consistent beat grid without stray markers, missing steps or tempo drift"
        );
        Ok(())
    }
}

/// Explicitly opt in to using *only* markers already authored/reviewed in
/// this project. The exact half-open selection filters rather than rounds
/// or deduplicates them. May start a bounded local audio probe; call from
/// the background worker, not a blocking paint/input callback.
pub fn confirm_project_markers(
    t: &Timeline,
    audio_id: u64,
    start_ms: u64,
    end_ms: u64,
) -> Result<AutoCutGrid> {
    let range = AudioRange::new(t, audio_id, start_ms, end_ms)?;
    let grid = AutoCutGrid {
        audio_id,
        samples: t
            .beat_markers
            .iter()
            .map(|marker| marker.sample)
            .filter(|sample| (range.start_sample..range.end_sample).contains(sample))
            .collect(),
        confidence: None,
    };
    grid.validate()?;
    let tools = MediaTools::discover()
        .context("Cannot verify the original audio for confirmed AutoCut markers")?;
    range.checked_original(&tools, &AtomicBool::new(false))?;
    Ok(grid)
}

/// Analyze the exact selected original-audio range after accounting for its
/// source trim and timeline start. Only real detector beat results are used;
/// loud but irregular/ambiguous audio with onsets alone does not qualify.
pub fn analyze_audio_grid(
    tools: &MediaTools,
    t: &Timeline,
    audio_id: u64,
    start_ms: u64,
    end_ms: u64,
    cancel: &AtomicBool,
) -> Result<AutoCutGrid> {
    check_cancel(cancel)?;
    let range = AudioRange::new(t, audio_id, start_ms, end_ms)?;
    let original = range.checked_original(tools, cancel)?;
    let pcm = decode_rhythm_audio(
        tools,
        &original,
        range.source_in_ms,
        range.source_out_ms,
        cancel,
    )
    .context("Cannot decode the selected original AutoCut audio range")?;
    fit_audio_grid(&range, &pcm, cancel)
}

/// Measure the selected original without reusing a cached stream probe, and
/// issue a live receipt only if that exact source remains current after fit.
pub fn analyze_audio_grid_reviewed(
    tools: &MediaTools,
    t: &Timeline,
    audio_id: u64,
    start_ms: u64,
    end_ms: u64,
    cancel: &AtomicBool,
) -> Result<ReviewedAutoCutGrid> {
    check_cancel(cancel)?;
    let range = AudioRange::new(t, audio_id, start_ms, end_ms)?;
    let decoded = decode_rhythm_audio_reviewed(
        tools,
        &range.audio.path,
        range.source_in_ms,
        range.source_out_ms,
        cancel,
    )
    .context("Cannot decode the selected original AutoCut audio range")?;
    range.ensure_original_end(decoded.source_end_ms)?;
    let grid = fit_audio_grid(&range, &decoded.frames, cancel);
    check_cancel(cancel)?;
    decoded.source.revalidate().map_err(AutoCutSourceChanged)?;
    Ok(ReviewedAutoCutGrid {
        grid: grid?,
        source: decoded.source,
    })
}

fn fit_audio_grid(
    range: &AudioRange<'_>,
    pcm: &[[f32; 2]],
    cancel: &AtomicBool,
) -> Result<AutoCutGrid> {
    let expected_len = range.end_sample - range.start_sample;
    ensure!(
        pcm.len() as u64 == expected_len,
        "Original audio did not fill the exact AutoCut selection"
    );
    let analysis = analyze_rhythm(pcm, cancel)?;
    check_cancel(cancel)?;
    if analysis.grid.is_none() && analysis.silent_gap.is_some() {
        anyhow::bail!(
            "Почти цифровая тишина на двух ожидаемых долях подряд. Сетка не создана. Выберите более короткий участок или подтвердите метки проекта."
        );
    }
    let scored = analysis.grid
        .context("Rhythm found no stable beat grid here; review existing project markers or pick other audio")?;
    ensure!(
        scored.beats.iter().all(|&beat| beat < expected_len),
        "Rhythm returned a beat outside the selected original audio"
    );
    let grid = AutoCutGrid {
        audio_id: range.audio.id,
        samples: scored
            .beats
            .into_iter()
            .map(|sample| range.start_sample + sample)
            .collect(),
        confidence: Some(scored.confidence),
    };
    grid.validate()?;
    Ok(grid)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "AutoCut audio analysis canceled"
    );
    Ok(())
}

struct AudioRange<'a> {
    audio: &'a AudioClip,
    source_in_ms: u64,
    source_out_ms: u64,
    start_sample: u64,
    end_sample: u64,
}

impl<'a> AudioRange<'a> {
    fn new(t: &'a Timeline, audio_id: u64, start_ms: u64, end_ms: u64) -> Result<Self> {
        let duration_ms = end_ms
            .checked_sub(start_ms)
            .context("AutoCut selection end must follow its start")?;
        ensure!(
            (1..=MAX_AUTOCUT_WINDOW_MS).contains(&duration_ms),
            "Select a nonempty AutoCut range up to 45 seconds"
        );
        ensure!(
            end_ms <= MAX_BEAT_MARKER_SAMPLE / SAMPLES_PER_MS,
            "AutoCut selection must stay within the first 24 hours"
        );
        t.validate()
            .context("Invalid source timeline for AutoCut")?;
        let audio = t
            .audio
            .iter()
            .find(|audio| audio.id == audio_id)
            .context("Choose an existing original A-lane audio item for AutoCut")?;
        ensure!(
            !t.detached_audio.contains_key(&audio_id),
            "AutoCut V1 uses ordinary original A-lane audio, not detached J/L sound"
        );
        ensure!(
            audio.gain > 0.0 && t.is_track_enabled(TrackKind::Audio, audio.track),
            "Choose unmuted audio on an enabled A track for AutoCut"
        );
        ensure!(
            (audio.start_ms..audio.end_ms()).contains(&start_ms) && end_ms <= audio.end_ms(),
            "AutoCut selection must be fully inside the chosen original audio item"
        );
        let source_in_ms = audio
            .in_ms
            .checked_add(start_ms - audio.start_ms)
            .context("AutoCut original source start exceeds the clock")?;
        let source_out_ms = source_in_ms
            .checked_add(duration_ms)
            .context("AutoCut original source end exceeds the clock")?;
        ensure!(
            source_out_ms <= audio.out_ms,
            "AutoCut ends beyond the chosen original audio trim"
        );
        Ok(Self {
            audio,
            source_in_ms,
            source_out_ms,
            start_sample: start_ms * SAMPLES_PER_MS,
            end_sample: end_ms * SAMPLES_PER_MS,
        })
    }

    fn checked_original(&self, tools: &MediaTools, cancel: &AtomicBool) -> Result<PathBuf> {
        let (path, _, actual_end_ms) = tools
            .audio_index_cancelable(&self.audio.path, cancel)
            .context("AutoCut requires the available original local audio stream")?;
        self.ensure_original_end(actual_end_ms)?;
        Ok(path)
    }

    fn ensure_original_end(&self, actual_end_ms: u64) -> Result<()> {
        ensure!(
            self.audio.out_ms <= actual_end_ms && self.source_out_ms <= actual_end_ms,
            "The original audio is shorter than its project trim; relink the source before AutoCut"
        );
        Ok(())
    }
}
