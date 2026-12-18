//! Local auto-caption range proof and an editable, non-destructive draft.
//! This layer neither decodes audio nor runs recognition. It reuses the
//! regular caption model and returns an atomic candidate for explicit Apply.

use crate::{
    caption_model::{CaptionText, MAX_CAPTION_CUES, MAX_CAPTION_END_MS},
    media::local_file,
    timeline::{AudioClip, Timeline},
    track_locks::authorize_edit,
};
use anyhow::{ensure, Context, Result};
use same_file::Handle;
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    fs::{File, Metadata},
    path::{Path, PathBuf},
    sync::Arc,
};

pub const MAX_AUTO_CAPTION_MS: u64 = 30_000;
pub const AUTO_CAPTION_SAMPLE_RATE: u32 = 16_000;
const SAMPLES_PER_MS: u64 = AUTO_CAPTION_SAMPLE_RATE as u64 / 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Ru,
    En,
}

impl Language {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ru => "ru",
            Self::En => "en",
        }
    }
}

/// No cues were recognized. This is not a measured confidence score or proof
/// that no words occurred in the underlying audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoSpeech;

impl fmt::Display for NoSpeech {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("На выбранном участке речь не распознана")
    }
}

impl std::error::Error for NoSpeech {}

#[derive(Debug, Clone)]
pub struct Request {
    audio: AudioClip,
    source: Arc<SourceStamp>,
    from_ms: u64,
    to_ms: u64,
    source_from_ms: u64,
    source_to_ms: u64,
    source_start_sample: u64,
    source_end_sample: u64,
    language: Language,
}

impl Request {
    /// Name the half-open programme range of one explicitly selected
    /// independent audio item. Recognition reads its original, not the
    /// project mix or an approximation to an attached/detached clip.
    pub fn from_timeline(
        t: &Timeline,
        audio_id: u64,
        from_ms: u64,
        to_ms: u64,
        language: Language,
    ) -> Result<Self> {
        let duration_ms = to_ms
            .checked_sub(from_ms)
            .filter(|&n| n != 0)
            .context("Выберите непустой диапазон для автосубтитров")?;
        ensure!(
            duration_ms <= MAX_AUTO_CAPTION_MS,
            "Автосубтитры принимают до {MAX_AUTO_CAPTION_MS} мс за один раз"
        );
        ensure!(
            to_ms <= MAX_CAPTION_END_MS,
            "Выбранный диапазон выходит за пределы времени субтитров"
        );
        t.validate()
            .context("Исходный таймлайн не прошёл проверку")?;
        let audio = independent_audio(t, audio_id)?;
        let clip_duration_ms = audio
            .out_ms
            .checked_sub(audio.in_ms)
            .context("Недопустимая обрезка выбранного аудио")?;
        let clip_end_ms = audio
            .start_ms
            .checked_add(clip_duration_ms)
            .context("Конец выбранного аудио выходит за пределы шкалы времени")?;
        ensure!(
            audio.start_ms <= from_ms && to_ms <= clip_end_ms,
            "Весь диапазон должен находиться внутри выбранного независимого аудиоклипа"
        );
        let source_from_ms = audio
            .in_ms
            .checked_add(from_ms - audio.start_ms)
            .context("Начало выбранного исходного звука выходит за пределы шкалы времени")?;
        let source_to_ms = source_from_ms
            .checked_add(duration_ms)
            .context("Конец выбранного исходного звука выходит за пределы шкалы времени")?;
        ensure!(
            source_to_ms <= audio.out_ms && source_to_ms <= audio.source_duration_ms,
            "Выбранный диапазон выходит за обрезку исходного аудио"
        );
        let samples = |ms: u64| {
            ms.checked_mul(SAMPLES_PER_MS)
                .context("Исходная позиция переполняет шкалу 16 кГц")
        };
        let source_start_sample = samples(source_from_ms)?;
        let source_end_sample = samples(source_to_ms)?;
        let request = Self {
            audio: audio.clone(),
            source: Arc::new(SourceStamp::capture(&audio.path)?),
            from_ms,
            to_ms,
            source_from_ms,
            source_to_ms,
            source_start_sample,
            source_end_sample,
            language,
        };
        request.verify_source()?;
        Ok(request)
    }

    pub const fn audio_id(&self) -> u64 {
        self.audio.id
    }

    pub fn source_path(&self) -> &Path {
        &self.source.path
    }

    pub const fn source_from_ms(&self) -> u64 {
        self.source_from_ms
    }

    pub const fn source_to_ms(&self) -> u64 {
        self.source_to_ms
    }

    pub const fn source_start_sample(&self) -> u64 {
        self.source_start_sample
    }

    pub const fn source_end_sample(&self) -> u64 {
        self.source_end_sample
    }

    pub const fn expected_samples(&self) -> u64 {
        self.source_end_sample - self.source_start_sample
    }

    pub const fn from_ms(&self) -> u64 {
        self.from_ms
    }

    pub const fn to_ms(&self) -> u64 {
        self.to_ms
    }

    pub const fn language(&self) -> Language {
        self.language
    }

    /// Check around decode and before Apply. This detects a replaced local
    /// file or a changed observed stamp, not a byte-authentication promise.
    /// The decoder separately verifies the real stream and sample count.
    pub fn verify_source(&self) -> Result<()> {
        self.source.check(&self.audio.path)
    }

    fn duration_ms(&self) -> u64 {
        self.to_ms - self.from_ms
    }
}

#[derive(Debug)]
struct SourceStamp {
    path: PathBuf,
    identity: Handle,
    metadata: Metadata,
}

impl SourceStamp {
    fn capture(requested: &Path) -> Result<Self> {
        let (path, observed) = local_file(requested)
            .context("Оригинал выбранного аудио недоступен как локальный файл")?;
        let file = File::open(&path).context("Не удалось открыть оригинал аудио для чтения")?;
        let metadata = file.metadata()?;
        ensure!(
            same_stamp(&metadata, &observed)?,
            "Исходное аудио изменилось"
        );
        let identity =
            Handle::from_file(file).context("Не удалось проверить файл исходного аудио")?;
        Ok(Self {
            path,
            identity,
            metadata,
        })
    }

    fn check(&self, requested: &Path) -> Result<()> {
        let (path, current) =
            local_file(requested).context("Исходное аудио изменилось или стало недоступно")?;
        ensure!(
            path == self.path,
            "Исходное аудио изменилось: путь ведёт к другому файлу"
        );
        ensure!(
            same_stamp(&self.metadata, &current)?
                && Handle::from_path(&path)
                    .context("Исходное аудио изменилось или стало недоступно")?
                    == self.identity,
            "Исходное аудио изменилось; создайте черновик заново"
        );
        Ok(())
    }
}

fn same_stamp(before: &Metadata, after: &Metadata) -> Result<bool> {
    let unchanged = before.is_file()
        && after.is_file()
        && before.len() == after.len()
        && before.modified()? == after.modified()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(unchanged
            && (before.ctime(), before.ctime_nsec()) == (after.ctime(), after.ctime_nsec()))
    }
    #[cfg(not(unix))]
    Ok(unchanged)
}

fn independent_audio(t: &Timeline, audio_id: u64) -> Result<&AudioClip> {
    let audio = t
        .audio
        .iter()
        .find(|audio| audio.id == audio_id)
        .context("Для автосубтитров выберите существующий независимый аудиоклип")?;
    ensure!(
        !t.detached_audio.contains_key(&audio_id),
        "Автосубтитры принимают независимый аудиоклип, а не отделённый звук J/L"
    );
    Ok(audio)
}

fn same_selection(old: &AudioClip, current: &AudioClip) -> bool {
    // Gain/track mute affect playback, not the original being transcribed.
    old.id == current.id
        && old.path == current.path
        && old.track == current.track
        && old.source_duration_ms == current.source_duration_ms
        && (old.start_ms, old.in_ms, old.out_ms)
            == (current.start_ms, current.in_ms, current.out_ms)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecognizedCue {
    /// Milliseconds relative to the selected programme range, not project
    /// origin and not the original file's start.
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct Draft {
    request: Request,
    rows: Vec<RecognizedCue>,
}

impl Draft {
    pub fn from_recognition(request: Request, rows: Vec<RecognizedCue>) -> Result<Self> {
        let rows = checked_rows(&request, rows)?;
        Ok(Self { request, rows })
    }

    pub fn request(&self) -> &Request {
        &self.request
    }

    pub fn rows(&self) -> &[RecognizedCue] {
        &self.rows
    }

    /// A failed edit leaves the previous draft intact. Timing remains
    /// relative and all cue intervals remain half-open.
    pub fn replace_rows(&mut self, rows: Vec<RecognizedCue>) -> Result<()> {
        self.rows = checked_rows(&self.request, rows)?;
        Ok(())
    }

    /// Add reviewed captions to a clone of the current timeline. Existing
    /// cues are not overwritten or renumbered; nothing is written to disk.
    pub fn candidate(&self, current: &Timeline) -> Result<Timeline> {
        current
            .validate()
            .context("Текущий таймлайн не прошёл проверку")?;
        let selected = independent_audio(current, self.request.audio_id())
            .context("Выбранное аудио изменилось после распознавания")?;
        ensure!(
            same_selection(&self.request.audio, selected),
            "Выбранное аудио перемещено, обрезано или заменено; создайте черновик заново"
        );
        self.request.verify_source()?;
        ensure!(
            current.captions.len() + self.rows.len() <= MAX_CAPTION_CUES,
            "После добавления получится больше {MAX_CAPTION_CUES} субтитров"
        );
        let first = current.fresh_id()?;
        first
            .checked_add((self.rows.len() - 1) as u64)
            .context("Не хватает ID для всех новых субтитров")?;

        let mut new_cues = Vec::with_capacity(self.rows.len());
        for (index, row) in self.rows.iter().enumerate() {
            let at = |offset: u64| {
                self.request
                    .from_ms
                    .checked_add(offset)
                    .context("Позиция субтитра выходит за пределы шкалы времени")
            };
            let data = CaptionText {
                start_ms: at(row.start_ms)?,
                end_ms: at(row.end_ms)?,
                text: row.text.clone(),
            };
            data.validate()?;
            if let Some(old) = current
                .captions
                .iter()
                .find(|c| data.start_ms < c.end_ms && c.start_ms < data.end_ms)
            {
                anyhow::bail!(
                    "Строка черновика {} пересекается с существующим субтитром №{}; измените её время перед добавлением",
                    index + 1,
                    old.id
                );
            }
            new_cues.push(data.into_cue(first + index as u64));
        }
        let mut next = current.clone();
        next.captions.extend(new_cues);
        // Same stable order as ordinary Timeline caption insertion.
        next.captions.sort_by_key(|cue| cue.start_ms);
        next.validate()
            .context("Не удалось добавить черновик субтитров целиком")?;
        authorize_edit(current, &next)?;
        self.request.verify_source()?;
        Ok(next)
    }
}

fn checked_rows(request: &Request, mut rows: Vec<RecognizedCue>) -> Result<Vec<RecognizedCue>> {
    if rows.is_empty() {
        return Err(NoSpeech.into());
    }
    ensure!(
        rows.len() <= MAX_CAPTION_CUES,
        "Черновик содержит больше {MAX_CAPTION_CUES} субтитров"
    );
    let mut prev_end = 0;
    for (index, row) in rows.iter_mut().enumerate() {
        let line = index + 1;
        ensure!(
            row.start_ms < row.end_ms && row.end_ms <= request.duration_ms(),
            "Строка {line} должна иметь непустой диапазон внутри выбранного звука"
        );
        ensure!(
            row.start_ms >= prev_end,
            "Строка {line} не по порядку или пересекается с предыдущей строкой"
        );
        let raw = CaptionText {
            start_ms: row.start_ms,
            end_ms: row.end_ms,
            text: std::mem::take(&mut row.text),
        };
        // Validate before trimming so forbidden controls can't be hidden in
        // stripped leading/trailing whitespace. Reuse regular CC validation.
        raw.validate()
            .with_context(|| format!("Недопустимый текст строки {line}"))?;
        row.text = if raw.text.contains('\r') {
            raw.text.replace("\r\n", "\n").trim().to_owned()
        } else {
            raw.text.trim().to_owned()
        };
        prev_end = row.end_ms;
    }
    Ok(rows)
}
