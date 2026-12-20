//! Read-only listening review of two saved, confirmed ordinary siblings.
//! Each side is the same exact stereo interval of a real stock Program
//! bake, decoded after AAC. There is no ambient playback or merge action.

use crate::{
    audio_range::{AudioFrameRange, AudioLevels, AUDIO_SAMPLE_RATE},
    branches::{BranchStore, PreparedBranchVisualPair, Revision, RevisionId},
    branches_audio_scope::{check_scope, prove_original},
    compose,
    media::MediaTools,
    media_relink_source::RelinkWitness,
    player::{play_branch_audition, BranchAudition, BRANCH_AUDITION_TAIL_PAIRS},
    program_audio_levels::{
        capture_branch_program_audio, MAX_BRANCH_AUDIO_PAIRS, MIN_BRANCH_AUDIO_PAIRS,
    },
    program_clock::ProgramClock,
};
use anyhow::{ensure, Context, Result};
use std::{
    fmt,
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

// Postflight guard on each private ordinary CRF 17 / AAC 192k bake. The
// source/cardinality, native raster, CFR and six-second render domain are
// separately proved before launching the stock compositor.
const MAX_BAKE_BYTES: u64 = 16 * 1024 * 1024;
const WAVE_HEADER_BYTES: usize = 58;
const PAIR_BYTES: usize = 8;
const WAVE_BLOCK_PAIRS: usize = 1_024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    A,
    B,
}

impl Side {
    fn index(self) -> usize {
        match self {
            Self::A => 0,
            Self::B => 1,
        }
    }
}

struct ProgramAudio {
    levels: AudioLevels,
    pcm: Vec<[f32; 2]>,
}

/// Owns both completed observations, and the saved project/branch and
/// source identity receipts. Does not expose a path, encoder, or edit.
pub struct BranchAudioReview {
    pair: PreparedBranchVisualPair,
    original: RelinkWitness,
    clock: ProgramClock,
    range: AudioFrameRange,
    gains: [f32; 2],
    audio: [ProgramAudio; 2],
}

impl fmt::Debug for BranchAudioReview {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("BranchAudioReview")
            .field("revisions", &self.revisions().map(|revision| revision.id))
            .field("clock", &self.clock)
            .field("range", &self.range)
            .finish_non_exhaustive()
    }
}

impl BranchAudioReview {
    pub fn revisions(&self) -> [&Revision; 2] {
        self.pair.revisions()
    }

    pub fn clock(&self) -> ProgramClock {
        self.clock
    }

    pub fn range(&self) -> AudioFrameRange {
        self.range
    }

    pub fn levels(&self, side: Side) -> AudioLevels {
        self.audio[side.index()].levels
    }

    pub fn pcm(&self, side: Side) -> &[[f32; 2]] {
        &self.audio[side.index()].pcm
    }

    pub fn gain(&self, side: Side) -> f32 {
        self.gains[side.index()]
    }

    /// Cheap metadata/held-file check for an already active read-only pane.
    /// No ordinary media decoding, packet scan or snapshot read here.
    pub fn revalidate_identity(&self, store: &BranchStore) -> Result<()> {
        revalidate_current(store, &self.pair, &self.original)
    }

    /// Explicitly audition the selected real post-AAC interval. Its exact
    /// samples are followed by private drain silence, never gain-adjusted
    /// or clipped. An unavailable player does not invalidate metrics.
    pub fn audition(
        &self,
        tools: &MediaTools,
        store: &BranchStore,
        side: Side,
        cancel: &AtomicBool,
    ) -> Result<BranchAudition> {
        if canceled(cancel) {
            return Ok(BranchAudition::Cancelled);
        }
        self.revalidate_identity(store)?;
        let ffplay = tools
            .ffplay()
            .context("Для прослушивания нужен FFplay; измеренные уровни A/B остаются доступны")?;
        let dir = private_dir("kadrs-branch-audio-play-")?;
        let wav = dir.path().join("selected.wav");
        let pcm = self.pcm(side);
        let pairs = self.range.sample_count();
        ensure!(
            pcm.len() as u64 == pairs,
            "Выбранный звук вышел за пределы A/B"
        );
        let result = if write_audition_wav(&wav, pcm, cancel)? && !canceled(cancel) {
            self.revalidate_identity(store)?;
            play_branch_audition(ffplay, &wav, pairs, cancel, || {
                self.revalidate_identity(store)
            })
        } else {
            Ok(BranchAudition::Cancelled)
        };
        let cleaned = dir.close().context("Не удалось удалить временный звук A/B");
        let result = result?;
        cleaned?;
        if canceled(cancel) {
            return Ok(BranchAudition::Cancelled);
        }
        if matches!(result, BranchAudition::Completed) {
            self.revalidate_identity(store)?;
        }
        Ok(result)
    }
}

pub fn prepare_branch_audio(
    tools: &MediaTools,
    store: &BranchStore,
    left: RevisionId,
    right: RevisionId,
    start: u64,
    end: u64,
    cancel: &AtomicBool,
) -> Result<BranchAudioReview> {
    check_cancel(cancel)?;
    let pair = store.prepare_visual_pair(left, right)?;
    check_cancel(cancel)?;
    let [a, b] = pair.timelines();
    let scope = check_scope([a, b], start, end)?;
    pair.revalidate_identity(store)?;
    check_cancel(cancel)?;
    let original = prove_original(tools, a, &scope, cancel)?;
    let check = || -> Result<()> {
        check_cancel(cancel)?;
        revalidate_current(store, &pair, &original)?;
        check_cancel(cancel)
    };
    check()?;
    let dir = private_dir("kadrs-branch-audio-review-")?;
    let bake = |timeline, name| -> Result<_> {
        let path = dir.path().join(name);
        check()?;
        compose::render_cancelable(tools, timeline, &path, cancel, |_| {})
            .context("Не удалось отрисовать штатный MP4 сохранённой ревизии для звука A/B")?;
        check()?;
        let info = fs::symlink_metadata(&path)?;
        ensure!(
            info.is_file() && (1..=MAX_BAKE_BYTES).contains(&info.len()),
            "Временный MP4 для звука A/B должен быть обычным непустым файлом не больше 16 МиБ"
        );
        let (media, clock) = tools.probe_baked_program(&path, scope.clock.fps())?;
        ensure!(
            clock == scope.clock && media.has_audio,
            "Физическая длина или звуковой поток MP4 не совпали с общим Program для A/B"
        );
        check()?;
        let (levels, pcm) = capture_branch_program_audio(tools, &media, clock, scope.range, cancel)
            .context("Не удалось измерить точный интервал звука AAC сохранённой ревизии")?;
        check()?;
        fs::remove_file(path).context("Не удалось удалить временный MP4 звука A/B")?;
        Ok(ProgramAudio { levels, pcm })
    };
    // Distinct names also keep the exact baked-file probe receipts from
    // being reused for another inode. Only one MP4 exists at a time.
    let a = bake(a, "side-a.mp4").context("Звук ревизии A недоступен")?;
    let b = bake(b, "side-b.mp4").context("Звук ревизии B недоступен")?;
    dir.close()
        .context("Не удалось удалить временную папку звука A/B")?;
    check()?;
    pair.revalidate_exact(store)?;
    check()?;
    Ok(BranchAudioReview {
        pair,
        original,
        clock: scope.clock,
        range: scope.range,
        gains: scope.gains,
        audio: [a, b],
    })
}

fn revalidate_current(
    store: &BranchStore,
    pair: &PreparedBranchVisualPair,
    original: &RelinkWitness,
) -> Result<()> {
    pair.revalidate_identity(store)
        .context("Сохранённые ревизии или проект изменились после проверки звука A/B")?;
    original
        .revalidate()
        .context("Общий оригинал двух ревизий изменился после проверки звука A/B")
}

fn private_dir(prefix: &str) -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder
        .tempdir()
        .context("Не удалось создать временную папку звука A/B")
}

fn canceled(cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Acquire)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!canceled(cancel), "Сравнение звука A/B отменено");
    Ok(())
}

fn wave_header(pairs: u64) -> Result<[u8; WAVE_HEADER_BYTES]> {
    ensure!(
        (MIN_BRANCH_AUDIO_PAIRS..=MAX_BRANCH_AUDIO_PAIRS).contains(&pairs),
        "Для прослушивания A/B нужен интервал от 0,25 до 3 секунд"
    );
    // Give FFplay's callback a deterministic drain interval. This is a
    // private transport tail, not part of the selection or its metrics.
    let count = u32::try_from(
        pairs
            .checked_add(BRANCH_AUDITION_TAIL_PAIRS)
            .context("Размер звука A/B вне RIFF")?,
    )?;
    let bytes = count
        .checked_mul(PAIR_BYTES as u32)
        .context("Размер звука A/B вне RIFF")?;
    let riff = bytes
        .checked_add((WAVE_HEADER_BYTES - 8) as u32)
        .context("Размер звука A/B вне RIFF")?;
    let rate = u32::try_from(AUDIO_SAMPLE_RATE)?;
    let mut header = [0; WAVE_HEADER_BYTES];
    header[..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&riff.to_le_bytes());
    header[8..16].copy_from_slice(b"WAVEfmt ");
    header[16..20].copy_from_slice(&18_u32.to_le_bytes());
    header[20..22].copy_from_slice(&3_u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
    header[22..24].copy_from_slice(&2_u16.to_le_bytes());
    header[24..28].copy_from_slice(&rate.to_le_bytes());
    header[28..32].copy_from_slice(&(rate * PAIR_BYTES as u32).to_le_bytes());
    header[32..34].copy_from_slice(&(PAIR_BYTES as u16).to_le_bytes());
    header[34..36].copy_from_slice(&32_u16.to_le_bytes());
    // cbSize=0; IEEE Float requires a fact chunk with count per channel.
    header[38..42].copy_from_slice(b"fact");
    header[42..46].copy_from_slice(&4_u32.to_le_bytes());
    header[46..50].copy_from_slice(&count.to_le_bytes());
    header[50..54].copy_from_slice(b"data");
    header[54..58].copy_from_slice(&bytes.to_le_bytes());
    Ok(header)
}

fn write_audition_wav(path: &Path, pcm: &[[f32; 2]], cancel: &AtomicBool) -> Result<bool> {
    if canceled(cancel) {
        return Ok(false);
    }
    let header = wave_header(u64::try_from(pcm.len())?)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .context("Не удалось создать временный WAV для прослушивания A/B")?;
    file.write_all(&header)?;
    let mut bytes = [0_u8; WAVE_BLOCK_PAIRS * PAIR_BYTES];
    for block in pcm.chunks(WAVE_BLOCK_PAIRS) {
        if canceled(cancel) {
            return Ok(false);
        }
        for (dst, &[l, r]) in bytes.chunks_exact_mut(PAIR_BYTES).zip(block) {
            ensure!(
                l.is_finite() && r.is_finite(),
                "Недопустимый PCM для прослушивания A/B"
            );
            dst[..4].copy_from_slice(&l.to_le_bytes());
            dst[4..].copy_from_slice(&r.to_le_bytes());
        }
        file.write_all(&bytes[..block.len() * PAIR_BYTES])?;
    }
    let tail_bytes = usize::try_from(BRANCH_AUDITION_TAIL_PAIRS)?
        .checked_mul(PAIR_BYTES)
        .context("Размер временного хвоста A/B вне RIFF")?;
    bytes.fill(0);
    let mut remaining = tail_bytes;
    while remaining > 0 {
        if canceled(cancel) {
            return Ok(false);
        }
        let write = remaining.min(bytes.len());
        file.write_all(&bytes[..write])?;
        remaining -= write;
    }
    file.flush()?;
    Ok(!canceled(cancel))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_audition_wav_is_bounded_exact_stereo_and_never_clips() -> Result<()> {
        let directory = private_dir("kadrs-branch-audio-wave-test-")?;
        let path = directory.path().join("test.wav");
        let mut pcm = vec![[1.25, -0.0]; MIN_BRANCH_AUDIO_PAIRS as usize];
        *pcm.last_mut().unwrap() = [1.50, -1.25];
        let stop = AtomicBool::new(true);
        assert!(!write_audition_wav(&path, &pcm, &stop)?);
        assert!(!path.exists());
        stop.store(false, Ordering::Release);
        assert!(write_audition_wav(&path, &pcm, &stop)?);
        let raw = fs::read(&path)?;
        let u16_at = |i| u16::from_le_bytes(raw[i..i + 2].try_into().unwrap());
        let u32_at = |i| u32::from_le_bytes(raw[i..i + 4].try_into().unwrap());
        assert_eq!(&raw[..4], b"RIFF");
        assert_eq!(u32_at(4) as usize + 8, raw.len());
        assert_eq!(&raw[8..16], b"WAVEfmt ");
        assert_eq!(
            (u16_at(20), u16_at(22), u32_at(24), u16_at(32), u16_at(34)),
            (3, 2, 48_000, 8, 32)
        );
        assert_eq!(&raw[38..42], b"fact");
        assert_eq!(
            u32_at(46),
            (MIN_BRANCH_AUDIO_PAIRS + BRANCH_AUDITION_TAIL_PAIRS) as u32
        );
        assert_eq!(&raw[50..54], b"data");
        assert_eq!(u32_at(54) as usize, raw.len() - WAVE_HEADER_BYTES);
        let split = WAVE_HEADER_BYTES + pcm.len() * PAIR_BYTES;
        let selected = &raw[WAVE_HEADER_BYTES..split];
        for (frame, &[l, r]) in selected.chunks_exact(PAIR_BYTES).zip(&pcm) {
            assert_eq!(frame[..4], l.to_le_bytes());
            assert_eq!(frame[4..], r.to_le_bytes());
        }
        assert_eq!(
            raw[split..].len(),
            BRANCH_AUDITION_TAIL_PAIRS as usize * PAIR_BYTES
        );
        assert!(raw[split..].iter().all(|&byte| byte == 0));
        assert!(write_audition_wav(&path, &pcm, &stop).is_err());
        assert_eq!(fs::read(path)?, raw);
        assert!(wave_header(MIN_BRANCH_AUDIO_PAIRS - 1).is_err());
        assert!(wave_header(MAX_BRANCH_AUDIO_PAIRS).is_ok());
        assert!(wave_header(MAX_BRANCH_AUDIO_PAIRS + 1).is_err());
        Ok(())
    }
}
