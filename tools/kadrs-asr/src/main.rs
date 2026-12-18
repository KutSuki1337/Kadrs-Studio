//! Kadrs' CPU-only, offline Whisper inference worker. No network client,
//! downloaded-on-demand assets, subprocesses, or arbitrary options.
//!
//! Model/dimensions reference: OpenAI Whisper (original MIT weights/code,
//! https://github.com/openai/whisper), and the upstream Hugging Face Candle
//! Whisper model v0.9.1 (MIT OR Apache-2.0). See README and notices.

use anyhow::{bail, ensure, Context, Result};
use candle_core::{Device, IndexOp, Tensor};
use candle_nn::{ops::softmax, VarBuilder};
use candle_transformers::models::whisper;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::Path;
use tokenizers::Tokenizer;

#[path = "../../../src/catalog_sha.rs"]
mod sha;
mod wire;

fn main() {
    if let Err(err) = run() {
        eprintln!("{err:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    // Limit Candle's CPU kernels/mel workers and tokenizer’s own parallel
    // iteration even for a direct, manually invoked companion process.
    std::env::set_var("RAYON_NUM_THREADS", "2");
    std::env::set_var("TOKENIZERS_PARALLELISM", "false");
    let argv: Vec<_> = std::env::args_os().skip(1).take(8).collect();
    ensure!(
        argv.len() == 7
            && argv[0] == "--recognize-v1"
            && argv[1] == "--language"
            && argv[3] == "--model-dir"
            && argv[5] == "--wave",
        "Ожидается вызов локального распознавателя Kadrs v1"
    );
    let lang = match argv[2].as_os_str() {
        x if x == OsStr::new("ru") => "<|ru|>",
        x if x == OsStr::new("en") => "<|en|>",
        _ => bail!("Поддерживаются только русский и английский языки"),
    };
    let dir = Path::new(&argv[4]);
    ensure!(
        dir.is_absolute() && fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()),
        "Не найдена локальная папка {0}, ревизия {1}",
        wire::MODEL_NAME,
        wire::MODEL_REVISION
    );
    let wave = read_checked(Path::new(&argv[6]), wire::MAX_WAV_BYTES)?;
    let frames =
        wire::verify_wave_header(wave.get(..44).context("Неполный WAV")?, wave.len() as u64)?;
    let config_bytes = load_pin(dir, wire::MODEL_FILES[0])?;
    let tokenizer_bytes = load_pin(dir, wire::MODEL_FILES[1])?;
    let weights = load_pin(dir, wire::MODEL_FILES[2])?;

    let mut pcm = Vec::new();
    pcm.try_reserve_exact(frames as usize)?;
    for bytes in wave[44..].chunks_exact(2) {
        let v = i16::from_le_bytes([bytes[0], bytes[1]]);
        pcm.push(f32::from(v) / 32768.0);
    }
    let duration_ms = frames / 16; // never publish over the selected input
    let rows = if duration_ms < 20 || is_digital_silence(&pcm) {
        Vec::new()
    } else {
        let config: whisper::Config = serde_json::from_slice(&config_bytes)?;
        // These sizes are also implied by the verified model bundle.
        ensure!(config.num_mel_bins == 80 && config.max_source_positions == 1500);
        let tokenizer =
            Tokenizer::from_bytes(tokenizer_bytes).map_err(|e| anyhow::anyhow!("{e}"))?;
        let device = Device::Cpu;
        // Exact hashed bytes, not a second file read or a path-backed mmap.
        let vb = VarBuilder::from_buffered_safetensors(weights, whisper::DTYPE, &device)?;
        let mut model = whisper::model::Whisper::load(&vb, config)?;
        drop(vb);
        recognize(&mut model, &tokenizer, &pcm, lang, duration_ms)?
    };
    let result = wire::ResultV1 {
        version: wire::VERSION,
        engine: wire::ENGINE.into(),
        rows,
    };
    let json = serde_json::to_vec(&result)?;
    // Validate the same protocol as the app before releasing any bytes.
    wire::verify_result(&json, frames)?;
    let mut stdout = BufWriter::new(std::io::stdout().lock());
    stdout.write_all(&json)?;
    stdout.flush()?;
    Ok(())
}

fn read_checked(path: &Path, max: u64) -> Result<Vec<u8>> {
    ensure!(path.is_absolute(), "Ожидается локальный абсолютный путь");
    let info = fs::symlink_metadata(path).context("Файл локального распознавания не найден")?;
    ensure!(
        info.is_file() && (1..=max).contains(&info.len()),
        "Некорректный обычный файл распознавания"
    );
    let file = File::open(path)?;
    let n: usize = info.len().try_into()?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(n)?;
    file.take(max + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() == n && bytes.len() as u64 <= max,
        "Размер локального файла изменился"
    );
    Ok(bytes)
}

fn load_pin(dir: &Path, entry: (&str, u64, &str)) -> Result<Vec<u8>> {
    let (name, bytes, digest) = entry;
    let data = read_checked(&dir.join(name), bytes).with_context(|| format!("Модель: {name}"))?;
    ensure!(
        data.len() as u64 == bytes && sha::sha256_hex(&data) == digest,
        "Модель: SHA-256 файла {name} не совпадает с закреплённой ревизией"
    );
    Ok(data)
}

fn is_digital_silence(pcm: &[f32]) -> bool {
    pcm.iter().all(|v| v.abs() <= 1.0 / 32768.0)
}

/// Area-normalized Slaney triangles with Whisper's 400-point FFT at 16 kHz.
/// Generate them from their definition rather than ship a binary coefficient
/// file. FFT bins are 40 Hz apart; band edges are uniform on the Slaney axis.
fn mel_filters() -> Vec<f32> {
    let log_step = 6.4_f64.ln() / 27.0;
    let mel_nyquist = 15.0 + 8.0_f64.ln() / log_step;
    let edges: Vec<f64> = (0..82)
        .map(|i| {
            let m = f64::from(i) * mel_nyquist / 81.0;
            if m < 15.0 {
                m * 200.0 / 3.0
            } else {
                1000.0 * ((m - 15.0) * log_step).exp()
            }
        })
        .collect();
    edges
        .windows(3)
        .flat_map(|window| {
            let [a, b, c] = [window[0], window[1], window[2]];
            (0..=200).map(move |bin| {
                let f = f64::from(bin) * 40.0;
                // Candle's DFT sums positive/negative energy for real PCM;
                // Whisper's original one-sided STFT uses each bin only once.
                let norm = if bin == 0 || bin == 200 { 2.0 } else { 1.0 };
                (norm / (c - a) * ((f - a) / (b - a)).min((c - f) / (c - b)).max(0.0)) as f32
            })
        })
        .collect()
}

fn recognize(
    model: &mut whisper::model::Whisper,
    tokenizer: &Tokenizer,
    pcm: &[f32],
    lang: &str,
    duration_ms: u64,
) -> Result<Vec<wire::Row>> {
    let device = Device::Cpu;
    // Reflect the 200-sample left half-window so Candle's left-aligned
    // analysis starts at the same centre as Whisper's original STFT.
    // Candle supplies the remaining right zero pad.
    let mut padded = Vec::with_capacity(pcm.len() + 200);
    padded.extend((1..=200).rev().map(|i| pcm.get(i).copied().unwrap_or(0.0)));
    padded.extend_from_slice(pcm);
    let mel = whisper::audio::pcm_to_mel(&model.config, &padded, &mel_filters());
    let stride = mel.len() / 80;
    ensure!(stride >= whisper::N_FRAMES);
    let mut features = Vec::with_capacity(80 * whisper::N_FRAMES);
    for channel in mel.chunks_exact(stride) {
        features.extend_from_slice(&channel[..whisper::N_FRAMES]);
    }
    let mel = Tensor::from_vec(features, (1, 80, whisper::N_FRAMES), &device)?;
    let audio_embedding = model.encoder.forward(&mel, true)?;
    let token = |text| {
        tokenizer
            .token_to_id(text)
            .with_context(|| format!("Нет токена Whisper {text}"))
    };
    let eot = token(whisper::EOT_TOKEN)?;
    let zero = token("<|0.00|>")?;
    let no_speech = whisper::NO_SPEECH_TOKENS
        .iter()
        .find_map(|name| tokenizer.token_to_id(name))
        .context("Нет токена отсутствия речи Whisper")?;
    let mut words = vec![
        token(whisper::SOT_TOKEN)?,
        token(lang)?,
        token(whisper::TRANSCRIBE_TOKEN)?,
    ];
    let begin = words.len();
    let mut confidence_sum = 0.0_f64;
    let mut no_speech_probability = 0.0_f32;
    let mut suppress = model.config.suppress_tokens.clone();
    // Between EOT and timestamp zero lie language/control tokens. The
    // language above is explicit and can't change mid-window.
    suppress.extend(eot + 1..zero);
    let ceil_time_token = zero + duration_ms.div_ceil(20) as u32;

    for step in 0..(model.config.max_target_positions / 2).min(224) {
        let sequence = Tensor::new(words.as_slice(), &device)?.unsqueeze(0)?;
        let states = model
            .decoder
            .forward(&sequence, &audio_embedding, step == 0)?;
        if step == 0 {
            let activity_logits = model.decoder.final_linear(&states.i(..1)?)?.i((0, 0))?;
            no_speech_probability = softmax(&activity_logits, 0)?
                .i(no_speech as usize)?
                .to_scalar()?;
        }
        let last = states.i((..1, words.len() - 1..))?;
        let mut logits = model
            .decoder
            .final_linear(&last)?
            .i((0, 0))?
            .to_vec1::<f32>()?;
        for &id in &suppress {
            if let Some(value) = logits.get_mut(id as usize) {
                *value = f32::NEG_INFINITY;
            }
        }
        let (next, confidence) =
            next_token(&mut logits, &words[begin..], eot, zero, ceil_time_token)?;
        if next == eot {
            break;
        }
        words.push(next);
        confidence_sum += confidence;
    }
    let generated = &words[begin..];
    if no_speech_probability > 0.6 && confidence_sum / (generated.len().max(1) as f64) < -1.0 {
        return Ok(Vec::new());
    }
    collect_rows(tokenizer, generated, zero, duration_ms)
}

fn next_token(
    scores: &mut [f32],
    emitted: &[u32],
    eot: u32,
    zero: u32,
    last_allowed: u32,
) -> Result<(u32, f64)> {
    let last = emitted.last().is_some_and(|&id| id >= zero);
    let before_last = emitted.iter().rev().nth(1).is_none_or(|&id| id >= zero);
    let closes_range = last && !before_last;
    let most_recent = emitted.iter().rev().copied().find(|&id| id >= zero);
    let time_min = most_recent.map_or(zero, |id| id + u32::from(!closes_range));

    // Timestamp tokens alternate start/end around text. Permit identical
    // adjacent end/start for touching cues, but never a zero-length cue or
    // a backwards transition. The first timestamp may be beyond one second
    // because selections can contain leading silence.
    for (i, score) in scores.iter_mut().enumerate() {
        let id = i as u32;
        let allowed = if id >= zero {
            !(last && before_last) && (time_min..=last_allowed).contains(&id)
        } else if id == eot {
            !emitted.is_empty()
        } else {
            !emitted.is_empty() && !closes_range
        };
        if !allowed || !score.is_finite() {
            *score = f32::NEG_INFINITY;
        }
    }

    // Combine all allowed timestamp probability mass before comparing with
    // the most likely text token. Work in a shared shifted log domain.
    let best = scores.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    ensure!(best.is_finite(), "Whisper не выдал допустимый токен");
    let exp = |s: f32| (f64::from(s) - f64::from(best)).exp();
    let split = zero as usize;
    let (text, timing) = scores.split_at(split);
    let time_mass: f64 = timing
        .iter()
        .copied()
        .filter(|x| x.is_finite())
        .map(exp)
        .sum();
    let text_max = text.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    if time_mass > exp(text_max) && time_mass > 0.0 {
        scores[..split].fill(f32::NEG_INFINITY);
    }
    let mut selected = (0usize, f32::NEG_INFINITY);
    for (id, &score) in scores.iter().enumerate() {
        if score > selected.1 {
            selected = (id, score);
        }
    }
    let total: f64 = scores
        .iter()
        .copied()
        .filter(|x| x.is_finite())
        .map(exp)
        .sum();
    Ok((selected.0 as u32, f64::from(selected.1 - best) - total.ln()))
}

fn collect_rows(
    tokenizer: &Tokenizer,
    emitted: &[u32],
    zero: u32,
    duration_ms: u64,
) -> Result<Vec<wire::Row>> {
    let mut start = None;
    let mut text_tokens = Vec::new();
    let mut rows = Vec::new();
    for &id in emitted {
        if id < zero {
            if start.is_some() {
                text_tokens.push(id);
            }
            continue;
        }
        let at = (u64::from(id - zero) * 20).min(duration_ms);
        if let Some(from) = start.take() {
            if from < at && !text_tokens.is_empty() {
                let text = tokenizer
                    .decode(&text_tokens, true)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                let text = text.trim();
                // A punctuation token by itself is not a transcription.
                // This filters e.g. the high-confidence "." Whisper can
                // emit from continuous non-speech noise.
                if text.chars().any(char::is_alphanumeric) {
                    ensure!(
                        rows.len() < wire::MAX_ROWS && text.len() <= wire::MAX_TEXT_BYTES,
                        "Слишком много текста распознавания"
                    );
                    rows.push(wire::Row {
                        start_ms: from,
                        end_ms: at,
                        text: text.to_owned(),
                    });
                }
            }
            text_tokens.clear();
        } else {
            start = Some(at);
        }
    }
    // Never invent an end time for unclosed model tokens.
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mel_has_only_slaney_triangles_and_finite_values() {
        let f = mel_filters();
        assert_eq!(f.len(), 80 * 201);
        for b in f.chunks_exact(201) {
            assert_eq!(b[0], 0.0);
            assert!(b.iter().all(|x| x.is_finite() && *x >= 0.0));
            assert!(b.iter().any(|x| *x > 0.0));
        }
    }

    #[test]
    fn timestamp_pairing_monotonicity_and_explicit_limit() {
        let eot = 4;
        let zero = 6;
        let mut initial = [10.0, 10.0, 10.0, 10.0, 10.0, 0.0, 1.0, 3.0, 7.0];
        assert_eq!(next_token(&mut initial, &[], eot, zero, 7).unwrap().0, 7);
        let mut after_start = [1.0, 4.0, 1.0, 1.0, 0.0, -1.0, 10.0, 10.0, 10.0];
        assert_eq!(
            next_token(&mut after_start, &[7], eot, zero, 8).unwrap().0,
            1
        );
        let mut closing = [1.0, 1.0, 1.0, 1.0, 0.0, -1.0, 10.0, 10.0, 11.0];
        assert_eq!(
            next_token(&mut closing, &[7, 1], eot, zero, 8).unwrap().0,
            8
        );
        let mut reopen = [10.0, 10.0, 10.0, 10.0, 0.0, -1.0, 10.0, 10.0, 2.0];
        assert_eq!(
            next_token(&mut reopen, &[7, 1, 8], eot, zero, 8).unwrap().0,
            8
        );
    }
}
