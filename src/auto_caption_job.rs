//! One local, discardable transcription job. No network API, project writes,
//! mixer changes, or persistent audio artifacts belong to this layer.

use crate::{
    auto_caption::{Draft, Request},
    auto_caption_audio::decode_selected_audio,
    auto_caption_engine::recognize_local,
};
use anyhow::{ensure, Context, Result};
use std::{
    fs::{self, File},
    io::{BufReader, Read, Seek, SeekFrom},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

const MAX_WAVE_BYTES: u64 = 32_000 * 30 + 4_096;
const SILENT_ABS_PEAK: i16 = 16;

fn not_cancelled(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Acquire), "Распознавание отменено");
    Ok(())
}

pub fn run(request: Request, model: &Path, cancel: &AtomicBool) -> Result<Draft> {
    not_cancelled(cancel)?;
    ensure!(
        model.is_absolute() && model.exists(),
        "Выберите установленную локальную модель. Автозагрузки нет."
    );
    request.verify_source()?;
    let mut scratch_builder = tempfile::Builder::new();
    scratch_builder.prefix("kadrs-local-asr-");
    #[cfg(unix)]
    {
        use std::{fs::Permissions, os::unix::fs::PermissionsExt};
        scratch_builder.permissions(Permissions::from_mode(0o700));
    }
    let scratch = scratch_builder
        .tempdir()
        .context("Не удалось создать временную папку для локального распознавания")?;
    let wave = scratch.path().join("selected-audio.wav");
    decode_selected_audio(&request, &wave, cancel)
        .context("Не удалось получить выбранный диапазон дорожки")?;
    not_cancelled(cancel)?;
    ensure!(
        !is_near_silent(&wave, request.expected_samples(), cancel)?,
        "В выбранном диапазоне почти тишина. Черновик не создан."
    );
    let rows = recognize_local(model, &wave, request.language(), cancel)
        .context("Локальная модель не создала разборчивый черновик")?;
    not_cancelled(cancel)?;
    request.verify_source()?;
    Draft::from_recognition(request, rows)
}

/// Cheap negative evidence only, not a speech classifier. Parse the RIFF
/// container emitted by the selected-audio decoder and inspect only its S16LE sample payload.
fn is_near_silent(path: &Path, expected: u64, cancel: &AtomicBool) -> Result<bool> {
    let len = fs::metadata(path)?.len();
    ensure!(
        (44..=MAX_WAVE_BYTES).contains(&len),
        "Неверный размер временного WAV"
    );
    let mut wav = BufReader::new(File::open(path)?);
    let mut head = [0u8; 12];
    wav.read_exact(&mut head)?;
    let len_in_header = u64::from(u32::from_le_bytes(head[4..8].try_into()?));
    ensure!(
        &head[..4] == b"RIFF" && &head[8..] == b"WAVE" && len_in_header.checked_add(8) == Some(len),
        "Неожиданный формат временного WAV"
    );
    let mut seen_fmt = false;
    let mut peak = 0u16;
    for _ in 0..64 {
        not_cancelled(cancel)?;
        let at = wav.stream_position()?;
        ensure!(
            at <= len.saturating_sub(8),
            "Нет звуковых данных во временном WAV"
        );
        let mut h = [0u8; 8];
        wav.read_exact(&mut h)?;
        let n = u64::from(u32::from_le_bytes(h[4..].try_into()?));
        let end = at + 8 + n + n % 2;
        ensure!(end <= len, "Некорректный диапазон данных WAV");
        match &h[..4] {
            b"fmt " => {
                let mut fmt = [0u8; 16];
                ensure!(!seen_fmt && n >= 16, "Неверный аудиоформат временного WAV");
                wav.read_exact(&mut fmt)?;
                ensure!(
                    u16::from_le_bytes(fmt[0..2].try_into()?) == 1
                        && u16::from_le_bytes(fmt[2..4].try_into()?) == 1
                        && u32::from_le_bytes(fmt[4..8].try_into()?) == 16_000
                        && u16::from_le_bytes(fmt[12..14].try_into()?) == 2
                        && u16::from_le_bytes(fmt[14..16].try_into()?) == 16,
                    "Распознавание требует моно PCM 16 кГц / 16 бит"
                );
                seen_fmt = true;
            }
            b"data" => {
                ensure!(
                    seen_fmt && expected.checked_mul(2) == Some(n) && n > 0,
                    "Размер временного WAV не совпал с выбранным диапазоном"
                );
                let mut remaining = n as usize;
                let mut block = [0u8; 16 * 1024];
                while remaining > 0 {
                    not_cancelled(cancel)?;
                    let chunk = remaining.min(block.len());
                    wav.read_exact(&mut block[..chunk])?;
                    peak = block[..chunk]
                        .chunks_exact(2)
                        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]).unsigned_abs())
                        .fold(peak, u16::max);
                    remaining -= chunk;
                }
                return Ok(peak <= SILENT_ABS_PEAK as u16);
            }
            _ => {}
        }
        wav.seek(SeekFrom::Start(end))?;
    }
    anyhow::bail!("Слишком много блоков во временном WAV")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn pcm(samples: &[i16]) -> Vec<u8> {
        let bytes = (samples.len() * 2) as u32;
        let mut wave = b"RIFF".to_vec();
        wave.extend_from_slice(&(bytes + 36).to_le_bytes());
        wave.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
        wave.extend_from_slice(&16_000u32.to_le_bytes());
        wave.extend_from_slice(&32_000u32.to_le_bytes());
        wave.extend_from_slice(b"\x02\0\x10\0data");
        wave.extend_from_slice(&bytes.to_le_bytes());
        wave.extend(samples.iter().flat_map(|x| x.to_le_bytes()));
        wave
    }

    #[test]
    fn only_sample_payload_counts_for_silence_and_truncation() {
        let scratch = tempfile::tempdir().unwrap();
        let wave = scratch.path().join("prepared.wav");
        fs::write(&wave, pcm(&[0, 0, 16, -16])).unwrap();
        let flag = AtomicBool::new(false);
        assert!(is_near_silent(&wave, 4, &flag).unwrap());
        assert!(is_near_silent(&wave, 3, &flag).is_err());
        fs::write(&wave, pcm(&[0, 0, i16::MIN, 0])).unwrap();
        assert!(!is_near_silent(&wave, 4, &flag).unwrap());
        flag.store(true, Ordering::Release);
        assert!(is_near_silent(&wave, 4, &flag).is_err());
        flag.store(false, Ordering::Release);
        fs::write(&wave, &pcm(&[0; 4])[..46]).unwrap();
        assert!(is_near_silent(&wave, 4, &flag).is_err());
    }
}
