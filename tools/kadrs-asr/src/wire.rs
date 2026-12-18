//! Internal bridge between the Rust editor and its bundled Rust ASR worker.
//! The wire carries no project IDs, source paths, metadata or arbitrary options.

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

pub const VERSION: u32 = 1;
pub const ENGINE: &str = "kadrs-candle-whisper-base";
pub const MODEL_NAME: &str = "OpenAI Whisper base multilingual";
pub const MODEL_REVISION: &str = "e37978b90ca9030d5170a5c07aadb050351a65bb";
pub const MODEL_FILES: [(&str, u64, &str); 3] = [
    (
        "config.json",
        1_983,
        "a153c53883a6799b6f056b4a8d1a515c9926d03994682ba88a7616618d7da0c1",
    ),
    (
        "tokenizer.json",
        2_480_466,
        "27fc476bfe7f17299480be2273fc0608e4d5a99aba2ab5dec5374b4482d1a566",
    ),
    (
        "model.safetensors",
        290_403_936,
        "07cadb9f25677c8d50df603e66a98fbd842cce45047139baeb16e6219a1e807b",
    ),
];
pub const MAX_WAV_BYTES: u64 = 44 + 30 * 16_000 * 2;
pub const MAX_RESULT_BYTES: usize = 96 * 1024;
pub const MAX_ROWS: usize = 120;
pub const MAX_TEXT_BYTES: usize = 2_048;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResultV1 {
    pub version: u32,
    pub engine: String,
    pub rows: Vec<Row>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

/// Accept only the editor's canonical mono 16 kHz PCM16LE WAV produced from
/// the explicitly selected programme interval (RIFF, no foreign metadata).
pub fn verify_wave_header(h: &[u8], file_bytes: u64) -> Result<u64> {
    ensure!(
        h.len() == 44 && (46..=MAX_WAV_BYTES).contains(&file_bytes),
        "WAV для распознавания должен содержать от одного отсчёта до 30 секунд"
    );
    let u32_at = |i: usize| u32::from_le_bytes(h[i..i + 4].try_into().expect("fixed WAV header"));
    let u16_at = |i: usize| u16::from_le_bytes(h[i..i + 2].try_into().expect("fixed WAV header"));
    ensure!(
        &h[0..4] == b"RIFF"
            && u64::from(u32_at(4)) == file_bytes - 8
            && &h[8..16] == b"WAVEfmt "
            && u32_at(16) == 16
            && u16_at(20) == 1
            && u16_at(22) == 1
            && u32_at(24) == 16_000
            && u32_at(28) == 32_000
            && u16_at(32) == 2
            && u16_at(34) == 16
            && &h[36..40] == b"data"
            && u64::from(u32_at(40)) == file_bytes - 44
            && file_bytes % 2 == 0,
        "Ожидается локальный моно WAV PCM16LE, 16 000 Гц"
    );
    Ok((file_bytes - 44) / 2)
}

pub fn verify_result(data: &[u8], frames: u64) -> Result<Vec<Row>> {
    ensure!(
        data.len() <= MAX_RESULT_BYTES,
        "Ответ распознавания слишком велик"
    );
    let result: ResultV1 = serde_json::from_slice(data)?;
    ensure!(
        result.version == VERSION && result.engine == ENGINE,
        "Неверная версия локального распознавателя"
    );
    ensure!(
        result.rows.len() <= MAX_ROWS,
        "Слишком много строк распознавания"
    );
    let mut previous_end = 0;
    for row in &result.rows {
        ensure!(
            row.start_ms >= previous_end && row.start_ms < row.end_ms && row.end_ms <= frames / 16,
            "Неверный диапазон времени локального субтитра"
        );
        ensure!(
            row.text.len() <= MAX_TEXT_BYTES
                && !row.text.trim().is_empty()
                && !row
                    .text
                    .chars()
                    .any(|c| c.is_control() && c != '\n' && c != '\t'),
            "Неверный текст локального субтитра"
        );
        previous_end = row.end_ms;
    }
    Ok(result.rows)
}
