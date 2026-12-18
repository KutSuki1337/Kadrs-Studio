//! Cancellable extraction of a proved, half-open source interval from one
//! selected independent A item. This never decodes the mix, inserts silence,
//! or sends source data outside a local FFmpeg process.

use crate::{
    auto_caption::{Request, AUTO_CAPTION_SAMPLE_RATE, MAX_AUTO_CAPTION_MS},
    media::{checked_output_with_cancel, command, wait_bounded_with_cancel, MediaTools},
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

const SAMPLES_PER_MS: u64 = AUTO_CAPTION_SAMPLE_RATE as u64 / 1_000;
pub const MAX_CAPTION_PCM_SAMPLES: u64 = MAX_AUTO_CAPTION_MS * SAMPLES_PER_MS;
const PREROLL_MS: u64 = 1_000;
const SEEK_GRID_MS: u64 = 200;
const RESAMPLE_TAIL_MS: u64 = 250;
const PROBE_TIMEOUT: Duration = Duration::from_secs(12);
const DECODE_TIMEOUT: Duration = Duration::from_secs(35);
const PROBE_BYTES: usize = 64 * 1024;
const MAX_DIAGNOSTIC_BYTES: usize = 8 * 1024;
const MAX_LOG_LINE: usize = 2 * 1024;
const HEADER_BYTES: u64 = 44;
const SAFE_FORMATS: &str = "wav,flac";
const SAFE_CODECS: &str = "pcm_s16le,flac";

/// A nonexistent output in the caller's owned private job directory. This
/// creates an exclusive staging file there and publishes a fixed canonical
/// mono 16 kHz PCM S16LE RIFF only after the actual source/sample proof.
/// No output file is created if probing, decoding, or verification fails.
///
/// Admission is intentionally narrow: standalone zero-origin PCM S16LE
/// WAV or native FLAC, 16/44.1/48 kHz, one or two channels. WAV has an
/// implicit zero start when FFprobe omits its timestamp. Compressed MP3
/// and AAC delay/edit-list semantics are not guessed.
pub fn decode_selected_audio(req: &Request, wave_path: &Path, cancel: &AtomicBool) -> Result<()> {
    check_cancel(cancel)?;
    let first = req
        .source_from_ms()
        .checked_mul(SAMPLES_PER_MS)
        .context("Начало выбранного звука переполняет сетку 16 кГц")?;
    let count = req.expected_samples();
    ensure!(
        (1..=MAX_CAPTION_PCM_SAMPLES).contains(&count) && count % SAMPLES_PER_MS == 0,
        "Нужен непустой выбранный диапазон до 30 секунд"
    );
    let end = first
        .checked_add(count)
        .context("Конец выбранного звука вне сетки 16 кГц")?;
    let source_end_ms = end / SAMPLES_PER_MS;
    let destination = absent_local_destination(wave_path)?;
    req.verify_source()?;

    let tools =
        MediaTools::discover().context("Для извлечения звука нужны локальные FFmpeg и FFprobe")?;
    check_cancel(cancel)?;
    let stream = inspect_audio(&tools, req.source_path(), source_end_ms, cancel)?;
    req.verify_source()?;
    check_cancel(cancel)?;

    // Seek on a common sample grid and decode at least one second of
    // real preroll, unless the source starts closer than that. With
    // -copyts the trim is tested on its original absolute 16 kHz clock.
    let seek = req.source_from_ms().saturating_sub(PREROLL_MS) / SEEK_GRID_MS * SEEK_GRID_MS;
    let graph = format!(
        "aresample={AUTO_CAPTION_SAMPLE_RATE}:async=0,aformat=sample_fmts=s16:channel_layouts=mono,\
         asettb=expr=1/{AUTO_CAPTION_SAMPLE_RATE},atrim=start_pts={first}:end_pts={end},ashowinfo"
    );
    let mut ffmpeg = command(tools.ffmpeg());
    ffmpeg.args([
        "-hide_banner",
        "-nostdin",
        "-nostats",
        "-loglevel",
        "repeat+info",
        "-xerror",
        "-copyts",
        "-filter_threads",
        "1",
        "-threads",
        "1",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        SAFE_FORMATS,
        "-codec_whitelist",
        SAFE_CODECS,
        "-max_alloc",
        "67108864",
    ]);
    if seek != 0 {
        ffmpeg.args(["-ss", &seconds(seek)]);
    }
    // Bound source processing too, not only the emitted payload. This is
    // input-relative to -ss; the short tail gives the resampler enough real
    // post-roll. atrim still determines the requested half-open output.
    let decode_limit_ms = source_end_ms - seek + RESAMPLE_TAIL_MS;
    ffmpeg
        .args(["-thread_queue_size", "0", "-t", &seconds(decode_limit_ms)])
        .arg("-i")
        .arg(req.source_path())
        .args([
            "-map",
            &format!("0:{stream}"),
            "-vn",
            "-sn",
            "-dn",
            "-af",
            &graph,
            "-c:a",
            "pcm_s16le",
            "-f",
            "s16le",
            "pipe:1",
        ]);

    let mut stage = tempfile::Builder::new()
        .prefix(".kadrs-asr-pcm-")
        .tempfile_in(destination.parent().context("У временного WAV нет папки")?)
        .context("Не удалось создать временный файл звукового диапазона")?;
    let stage_file = stage.as_file_mut();
    let payload = count * 2;
    write_header(stage_file, payload)?;
    decode_child(ffmpeg, stage_file, first, count, cancel, DECODE_TIMEOUT)?;
    req.verify_source()?;
    check_cancel(cancel)?;
    ensure!(
        stage_file.metadata()?.len() == HEADER_BYTES + payload,
        "Неверная длина подготовленного WAV"
    );
    stage_file
        .sync_all()
        .context("Не удалось завершить подготовку WAV")?;
    check_cancel(cancel)?;
    match stage.persist_noclobber(&destination) {
        Ok(_) => Ok(()),
        Err(tempfile::PersistError { error, file }) => {
            drop(file);
            Err(error).context("Не удалось сохранить временный WAV без перезаписи")
        }
    }
}

fn absent_local_destination(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.is_absolute(),
        "Временный WAV должен иметь абсолютный локальный путь"
    );
    let name = path.file_name().context("У временного WAV нет имени")?;
    let parent = path
        .parent()
        .context("У временного WAV нет папки")?
        .canonicalize()
        .context("Папка локального задания не существует")?;
    let folder = fs::metadata(&parent).context("Папка локального задания недоступна")?;
    ensure!(folder.is_dir(), "Папка локального задания недоступна");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            folder.permissions().mode() & 0o077 == 0,
            "Временный звук можно записывать только в закрытую папку локального задания"
        );
    }
    let path = parent.join(name);
    match fs::symlink_metadata(&path) {
        Ok(_) => bail!("Временный WAV уже существует; ничего не перезаписано"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(path),
        Err(error) => Err(error).context("Не удалось проверить путь временного WAV"),
    }
}

fn inspect_audio(tools: &MediaTools, path: &Path, end_ms: u64, cancel: &AtomicBool) -> Result<u32> {
    ensure!(
        path.is_absolute(),
        "Нужен абсолютный путь к локальному аудио"
    );
    let mut probe = command(tools.ffprobe());
    probe.args([
        "-hide_banner", "-v", "error", "-protocol_whitelist", "file",
        "-format_whitelist", SAFE_FORMATS, "-codec_whitelist", SAFE_CODECS,
        "-max_alloc", "67108864", "-select_streams", "a",
        "-show_entries",
        "stream=index,codec_type,codec_name,start_pts,start_time,sample_rate,channels,time_base,duration_ts:format=format_name,start_time",
        "-of", "json", "-i",
    ]).arg(path);
    let supported = "Для точного распознавания нужен оригинал WAV PCM S16LE или FLAC с нулевым началом, 16/44,1/48 кГц";
    let bytes = checked_output_with_cancel(
        probe,
        "FFprobe автоcубтитров",
        PROBE_BYTES,
        PROBE_TIMEOUT,
        Some(cancel),
    )
    .context(supported)?;
    let meta: Value = serde_json::from_slice(&bytes).context("FFprobe вернул неверные данные")?;
    let streams = meta["streams"]
        .as_array()
        .context("В оригинале не найден звуковой поток")?;
    ensure!(
        streams.len() == 1,
        "Нужен один самостоятельный звуковой поток"
    );
    let stream = &streams[0];
    let format = &meta["format"];
    let wav = format["format_name"].as_str() == Some("wav");
    ensure!(
        stream["codec_type"].as_str() == Some("audio")
            && ((wav && stream["codec_name"].as_str() == Some("pcm_s16le"))
                || (format["format_name"].as_str() == Some("flac")
                    && stream["codec_name"].as_str() == Some("flac"))),
        "{supported}"
    );
    let rate = uint(&stream["sample_rate"]).context("Не указана частота источника")?;
    ensure!(
        matches!(rate, 16_000 | 44_100 | 48_000)
            && matches!(uint(&stream["channels"]), Some(1 | 2)),
        "{supported}, моно или стерео"
    );
    ensure!(
        stream["time_base"].as_str() == Some(format!("1/{rate}").as_str()),
        "Звуковой поток не использует точную сетку его частоты дискретизации"
    );
    ensure!(
        zero_origin(&stream["start_pts"], wav)
            && zero_origin(&stream["start_time"], wav)
            && zero_origin(&format["start_time"], wav),
        "Автосубтитры не угадывают смещённое начало исходного аудио"
    );
    let count =
        uint(&stream["duration_ts"]).context("Не удалось подтвердить точную длительность звука")?;
    ensure!(
        count > 0 && u128::from(end_ms) * u128::from(rate) <= u128::from(count) * 1_000,
        "Выбранный диапазон заканчивается за фактическим концом исходного звука"
    );
    uint(&stream["index"])
        .and_then(|index| u32::try_from(index).ok())
        .context("Не удалось выбрать локальный аудиопоток")
}

fn zero_origin(value: &Value, allow_implicit: bool) -> bool {
    if value.is_null() || value.as_str() == Some("N/A") {
        return allow_implicit;
    }
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse::<f64>().ok())
        .is_some_and(|number| number == 0.0)
}

fn uint(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Acquire), "Извлечение звука отменено");
    Ok(())
}

fn seconds(ms: u64) -> String {
    format!("{}.{:03}", ms / 1_000, ms % 1_000)
}

fn write_header(writer: &mut File, payload: u64) -> Result<()> {
    let len = u32::try_from(payload)?;
    let mut header = [0; HEADER_BYTES as usize];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&(len + 36).to_le_bytes());
    header[8..16].copy_from_slice(b"WAVEfmt ");
    header[16..20].copy_from_slice(&16_u32.to_le_bytes()); // PCM fmt chunk
    header[20..22].copy_from_slice(&1_u16.to_le_bytes()); // PCM S16LE
    header[22..24].copy_from_slice(&1_u16.to_le_bytes()); // mono
    header[24..28].copy_from_slice(&AUTO_CAPTION_SAMPLE_RATE.to_le_bytes());
    header[28..32].copy_from_slice(&(AUTO_CAPTION_SAMPLE_RATE * 2).to_le_bytes());
    header[32..34].copy_from_slice(&2_u16.to_le_bytes()); // block align
    header[34..36].copy_from_slice(&16_u16.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&len.to_le_bytes());
    writer.write_all(&header)?;
    Ok(())
}

fn decode_child(
    mut process: Command,
    writer: &mut File,
    first: u64,
    count: u64,
    cancel: &AtomicBool,
    timeout: Duration,
) -> Result<()> {
    check_cancel(cancel)?;
    let mut child = process
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Не удалось запустить FFmpeg для локального звука")?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        kill_wait(&mut child);
        bail!("FFmpeg не открыл каналы проверки звука");
    };
    thread::scope(|scope| {
        let audio = thread::Builder::new()
            .name("kadrs-asr-wave".into())
            .spawn_scoped(scope, move || copy_pcm(stdout, writer, count * 2));
        let audit = thread::Builder::new()
            .name("kadrs-asr-pts".into())
            .spawn_scoped(scope, move || audit_pts(stderr, first, count));
        let (audio, audit) = match (audio, audit) {
            (Ok(audio), Ok(audit)) => (audio, audit),
            (Err(error), _) | (_, Err(error)) => {
                kill_wait(&mut child);
                return Err(error).context("Не удалось начать проверку звукового потока");
            }
        };
        let status =
            wait_bounded_with_cancel(&mut child, "Локальный звук FFmpeg", timeout, Some(cancel));
        let copied = audio.join();
        let checked = audit
            .join()
            .map_err(|_| anyhow::anyhow!("Поток проверки временных отсечек остановился"))??;
        let status = status?;
        ensure!(
            status.success(),
            "FFmpeg не смог извлечь выбранный звук ({status}): {}",
            String::from_utf8_lossy(&checked.diagnostic).trim()
        );
        copied.map_err(|_| anyhow::anyhow!("Поток записи PCM остановился"))??;
        if let Some(error) = checked.problem {
            bail!("{error}");
        }
        ensure!(
            checked.next == first + count && checked.packets != 0,
            "Временные отсечки не покрывают весь выбранный диапазон без пропусков"
        );
        Ok(())
    })
}

fn kill_wait(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn read_some(pipe: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    loop {
        match pipe.read(buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

fn copy_pcm(mut reader: impl Read, writer: &mut File, budget: u64) -> Result<()> {
    let mut bytes = [0; 8192];
    let mut total = 0_u64;
    loop {
        let n = read_some(&mut reader, &mut bytes)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        ensure!(
            total <= budget,
            "FFmpeg превысил лимит PCM для выбранного диапазона"
        );
        writer.write_all(&bytes[..n])?;
    }
    ensure!(
        total == budget,
        "Оригинал не покрыл весь выбранный диапазон: извлечено {} из {} сэмплов",
        total / 2,
        budget / 2
    );
    Ok(())
}

struct Audit {
    diagnostic: Vec<u8>,
    problem: Option<&'static str>,
    next: u64,
    packets: u64,
}

fn audit_pts(mut reader: impl Read, first: u64, count: u64) -> Result<Audit> {
    let mut report = Audit {
        diagnostic: Vec::new(),
        problem: None,
        next: first,
        packets: 0,
    };
    let mut line = Vec::with_capacity(MAX_LOG_LINE);
    let mut chunk = [0; 4096];
    loop {
        let n = read_some(&mut reader, &mut chunk)?;
        if n == 0 {
            if !line.is_empty() {
                inspect_log_line(&line, &mut report, first + count);
            }
            return Ok(report);
        }
        for &byte in &chunk[..n] {
            if byte == b'\n' {
                inspect_log_line(&line, &mut report, first + count);
                line.clear();
            } else if line.len() < MAX_LOG_LINE {
                line.push(byte);
            }
        }
    }
}

fn inspect_log_line(line: &[u8], report: &mut Audit, end: u64) {
    if !line.starts_with(b"[Parsed_ashowinfo_") {
        let free = MAX_DIAGNOSTIC_BYTES - report.diagnostic.len();
        report
            .diagnostic
            .extend_from_slice(&line[..line.len().min(free)]);
        if report.diagnostic.len() < MAX_DIAGNOSTIC_BYTES {
            report.diagnostic.push(b'\n');
        }
        return;
    }
    if report.problem.is_some() {
        return;
    }
    let valid = || -> Option<u64> {
        let text = std::str::from_utf8(line).ok()?;
        let (_, stats) = text.split_once("] ")?;
        let field = |key| {
            stats
                .split_ascii_whitespace()
                .find_map(|token| token.strip_prefix(key))
        };
        let ordinal = field("n:")?.parse::<u64>().ok()?;
        let pts = field("pts:")?.parse::<u64>().ok()?;
        let length = field("nb_samples:")?.parse::<u64>().ok()?;
        let next = pts.checked_add(length)?;
        (ordinal == report.packets
            && pts == report.next
            && length > 0
            && next <= end
            && field("fmt:") == Some("s16")
            && field("channels:") == Some("1")
            && field("rate:") == Some("16000"))
        .then_some(next)
    };
    if let Some(next) = valid() {
        report.next = next;
        report.packets += 1;
    } else {
        report.problem=Some("FFmpeg сообщил разрыв, перекрытие или неверный формат временных отсечек; звук не был дополнен тишиной");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_requires_order_exact_contiguity_and_mono_rate() -> Result<()> {
        fn line(index: u64, pts: u64, frames: u64) -> String {
            format!("[Parsed_ashowinfo_4 @ 0x7] n:{index} pts:{pts} pts_time:0 fmt:s16 channels:1 chlayout:mono rate:16000 nb_samples:{frames} checksum:1\n")
        }
        let good = line(0, 144, 9) + &line(1, 153, 7);
        let audit = audit_pts(good.as_bytes(), 144, 16)?;
        assert_eq!((audit.next, audit.packets, audit.problem), (160, 2, None));
        for second in [
            line(1, 154, 7),
            line(1, 152, 7),
            line(1, 153, 8),
            line(2, 153, 7),
            line(1, 153, 0),
            line(1, 153, 7).replace("channels:1", "channels:2"),
        ] {
            let bad = line(0, 144, 9) + &second;
            let audit = audit_pts(bad.as_bytes(), 144, 16)?;
            assert!(audit.problem.is_some());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn active_child_cancellation_and_deadline_reap_despite_blocked_pipes() -> Result<()> {
        use std::time::Instant;

        let mut output = tempfile::tempfile()?;
        let cancel = AtomicBool::new(false);
        let start = Instant::now();
        let err = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(100));
                cancel.store(true, Ordering::Release);
            });
            let mut stalled = Command::new("/bin/sleep");
            stalled.arg("10");
            decode_child(stalled, &mut output, 0, 16, &cancel, Duration::from_secs(3)).unwrap_err()
        });
        assert!(format!("{err:#}").contains("canceled"));
        assert!(start.elapsed() < Duration::from_secs(2));

        let mut stalled = Command::new("/bin/sleep");
        stalled.arg("10");
        let start = Instant::now();
        let err = decode_child(
            stalled,
            &mut output,
            0,
            16,
            &AtomicBool::new(false),
            Duration::from_millis(70),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("timed out"));
        assert!(start.elapsed() < Duration::from_secs(2));
        Ok(())
    }
}
