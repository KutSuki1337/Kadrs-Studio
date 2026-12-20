//! Read-only levels of the decoded, app-owned Program AAC preview. The
//! file itself is not a trusted Program until the caller binds it to its
//! current preview revision and holds its private directory for this job.

use crate::audio_loudness::{IntegratedLoudness, LoudnessMeter};
use crate::audio_range::{AudioAccumulator, AudioFrameRange, AudioLevels, AUDIO_SAMPLE_RATE};
use crate::audio_true_peak::TruePeakMeter;
use crate::media::{
    checked_output_with_cancel, command, local_file, wait_bounded_with_cancel, MediaTools,
};
use crate::model::Media;
use crate::program_clock::ProgramClock;
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::fs::{self, Metadata};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const WALL_LIMIT: Duration = Duration::from_secs(30);
const AUDIO_HEADER_LIMIT: Duration = Duration::from_secs(6);
const HEADER_BYTES: usize = 64 * 1024;
const PCM_BLOCK_BYTES: usize = 64 * 1024;
const STEREO_FRAME_BYTES: usize = 8;
const STDERR_PAGE_BYTES: usize = 4 * 1024;
const STDERR_LINE_BYTES: usize = 4 * 1024;
const DIAGNOSTIC_BYTES: usize = 8 * 1024;
const STDERR_BYTE_LIMIT: usize = 24 * 1024 * 1024;
const AAC_LC_BLOCK: u64 = 1024;
const CLOCK_MARK: &[u8] = b"[ashowinfo@kadrs_pcm ";
const LOCAL_MOV_OPTIONS: &[&str] = &[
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
    "-max_pixels",
    "67108864",
];

/// Measure the exact half-open frame range of a current, already baked
/// Program preview. Decodes original mixed AAC from the program origin;
/// does not bake, seek, resample to a different rate, or alter the mix.
pub fn measure_program_audio(
    tools: &MediaTools,
    media: &Media,
    clock: ProgramClock,
    range: AudioFrameRange,
    cancel: &AtomicBool,
) -> Result<AudioLevels> {
    measure_exact(tools, media, clock, range, cancel, BasicOnly).map(|(basic, ())| basic)
}

/// Extended readings from the very same isolated, verified PCM interval.
/// The true-peak values are linear amplitudes, not sample peaks or dB.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExtendedProgramAudioLevels {
    pub basic: AudioLevels,
    pub integrated: IntegratedLoudness,
    pub true_peak: [f64; 2],
}

pub fn measure_program_audio_extended(
    tools: &MediaTools,
    media: &Media,
    clock: ProgramClock,
    range: AudioFrameRange,
    cancel: &AtomicBool,
) -> Result<ExtendedProgramAudioLevels> {
    let (basic, (integrated, true_peak)) = measure_exact(
        tools,
        media,
        clock,
        range,
        cancel,
        ProgrammeMeters {
            loudness: LoudnessMeter::new(),
            peaks: TruePeakMeter::new(),
        },
    )?;
    Ok(ExtendedProgramAudioLevels {
        basic,
        integrated,
        true_peak,
    })
}

trait Observation: Send {
    type Output: Send;
    fn push_stereo(&mut self, l: f32, r: f32);
    fn finish(self) -> Self::Output;
}
struct BasicOnly;
impl Observation for BasicOnly {
    type Output = ();
    #[inline]
    fn push_stereo(&mut self, _: f32, _: f32) {}
    fn finish(self) -> Self::Output {}
}
struct ProgrammeMeters {
    loudness: LoudnessMeter,
    peaks: TruePeakMeter,
}
impl Observation for ProgrammeMeters {
    type Output = (IntegratedLoudness, [f64; 2]);
    fn push_stereo(&mut self, l: f32, r: f32) {
        self.loudness.push_stereo(l, r);
        self.peaks.push_stereo(l, r);
    }
    fn finish(self) -> Self::Output {
        (self.loudness.finish(), self.peaks.finish())
    }
}

fn measure_exact<M: Observation>(
    tools: &MediaTools,
    media: &Media,
    clock: ProgramClock,
    range: AudioFrameRange,
    cancel: &AtomicBool,
    meter: M,
) -> Result<(AudioLevels, M::Output)> {
    let deadline = Instant::now() + WALL_LIMIT;
    time_left(deadline, cancel)?;
    let checked = AudioFrameRange::new(clock, range.start_frame(), range.end_frame())?;
    ensure!(
        range == checked,
        "Границы уровней не соответствуют частоте текущей программы"
    );
    let samples_per_frame = AUDIO_SAMPLE_RATE / u64::from(clock.fps());
    let programme_samples = clock
        .frames()
        .checked_mul(samples_per_frame)
        .context("Размер звуковой программы выходит за допустимые пределы")?;

    let source = ProgrammeFingerprint::read(&media.path)?;
    // The Studio normally has a hot baked-clock receipt for this file.
    // On a cache miss the existing probe has its own fixed 8s bound.
    let (baked, actual_clock) = tools.probe_baked_program(&media.path, clock.fps())?;
    time_left(deadline, cancel)?;
    ensure!(
        actual_clock == clock
            && baked.path == source.canonical
            && baked.duration_ms == media.duration_ms,
        "Файл и кадровые часы программы изменились; обновите предпросмотр"
    );
    ensure!(
        media.has_audio && baked.has_audio,
        "В текущей программе нет звукового потока"
    );
    source.revalidate(&media.path)?;

    let mut ffprobe = command(tools.ffprobe());
    ffprobe
        .args(["-hide_banner", "-v", "error"])
        .args(LOCAL_MOV_OPTIONS)
        .args([
            "-show_entries",
            "stream=index,codec_type,codec_name,profile,sample_rate,channels,channel_layout,time_base,start_pts,duration_ts:format=format_name,start_time",
            "-of",
            "json",
            "-i",
        ])
        .arg(&source.canonical);
    let bytes = checked_output_with_cancel(
        ffprobe,
        "FFprobe звука программы",
        HEADER_BYTES,
        time_left(deadline, cancel)?.min(AUDIO_HEADER_LIMIT),
        Some(cancel),
    )?;
    let audio_index = parse_audio_header(&bytes, programme_samples)?;
    source.revalidate(&media.path)?;

    let audio_filter = format!(
        "asettb=expr=1/48000,ashowinfo@kadrs_pcm,atrim=start_sample={}:end_sample={}",
        range.start_sample(),
        range.end_sample()
    );
    let mut ffmpeg = command(tools.ffmpeg());
    ffmpeg
        .args([
            "-hide_banner",
            "-nostdin",
            "-nostats",
            "-v",
            "info",
            "-xerror",
            "-copyts",
            "-err_detect",
            "explode",
            "-filter_threads",
            "1",
            "-threads",
            "1",
        ])
        .args(LOCAL_MOV_OPTIONS)
        .arg("-i")
        .arg(&source.canonical)
        .args([
            "-map",
            &format!("0:{audio_index}"),
            "-vn",
            "-sn",
            "-dn",
            "-af",
            &audio_filter,
            "-c:a",
            "pcm_f32le",
            "-f",
            "f32le",
            "pipe:1",
        ]);
    let result = read_process(ffmpeg, range, programme_samples, deadline, cancel, meter)?;
    time_left(deadline, cancel)?;
    source.revalidate(&media.path)?;
    time_left(deadline, cancel)?;
    Ok(result)
}

fn time_left(deadline: Instant, cancel: &AtomicBool) -> Result<Duration> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Измерение уровней отменено"
    );
    let remaining = deadline.saturating_duration_since(Instant::now());
    ensure!(
        !remaining.is_zero(),
        "Измерение уровней не завершилось за 30 с"
    );
    Ok(remaining)
}

#[derive(Debug, PartialEq, Eq)]
struct ProgrammeFingerprint {
    canonical: PathBuf,
    stamp: FileStamp,
}

#[derive(Debug, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(not(unix))]
    created: Option<SystemTime>,
}

impl FileStamp {
    fn from_regular(info: &Metadata) -> Result<Self> {
        ensure!(
            info.file_type().is_file() && info.len() > 0,
            "Нужен непустой обычный файл программы без символической ссылки"
        );
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            size: info.len(),
            modified: info.modified().context("Нет времени изменения программы")?,
            #[cfg(unix)]
            identity: (info.dev(), info.ino()),
            #[cfg(unix)]
            changed: (info.ctime(), info.ctime_nsec()),
            #[cfg(not(unix))]
            created: info.created().ok(),
        })
    }
}

impl ProgrammeFingerprint {
    fn read(path: &Path) -> Result<Self> {
        let direct = fs::symlink_metadata(path).context("Не удалось открыть текущую программу")?;
        let stamp = FileStamp::from_regular(&direct)?;
        let (canonical, resolved) = local_file(path)?;
        ensure!(
            FileStamp::from_regular(&resolved)? == stamp,
            "Файл программы сменился при проверке пути"
        );
        Ok(Self { canonical, stamp })
    }

    fn revalidate(&self, path: &Path) -> Result<()> {
        ensure!(
            Self::read(path)? == *self,
            "Файл программы изменился; обновите предпросмотр перед измерением"
        );
        Ok(())
    }
}

fn wire_integer(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        let text = value.as_str()?;
        if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        text.parse().ok()
    })
}

fn parse_audio_header(bytes: &[u8], expected_samples: u64) -> Result<u32> {
    let json: Value = serde_json::from_slice(bytes).context("Повреждён заголовок MP4 программы")?;
    let format = &json["format"];
    ensure!(
        format["format_name"]
            .as_str()
            .is_some_and(|s| s.split(',').any(|name| name == "mp4"))
            && format["start_time"].as_str() == Some("0.000000"),
        "Программе нужен локальный MP4 с нулевой точкой отсчёта"
    );
    let streams = json["streams"]
        .as_array()
        .context("В MP4 программы нет таблицы потоков")?;
    ensure!(
        streams.len() == 2,
        "Нужна программа с одним видео и одним звуковым потоком"
    );
    let video = streams
        .iter()
        .find(|stream| stream["codec_type"].as_str() == Some("video"))
        .context("В MP4 программы нет видеопотока")?;
    let audio = streams
        .iter()
        .find(|stream| stream["codec_type"].as_str() == Some("audio"))
        .context("В MP4 программы нет звукового потока")?;
    let absolute =
        |stream: &Value| wire_integer(&stream["index"]).and_then(|i| u32::try_from(i).ok());
    let index = absolute(audio).context("Не указан абсолютный номер звукового потока")?;
    ensure!(
        absolute(video).is_some_and(|i| i != index),
        "Некорректные абсолютные номера потоков программы"
    );
    ensure!(
        audio["codec_name"].as_str() == Some("aac")
            && audio["profile"].as_str() == Some("LC")
            && wire_integer(&audio["sample_rate"]) == Some(AUDIO_SAMPLE_RATE)
            && wire_integer(&audio["channels"]) == Some(2)
            && audio["channel_layout"].as_str() == Some("stereo"),
        "Ожидается звук программы AAC LC, стерео 48 кГц"
    );
    ensure!(
        audio["time_base"].as_str() == Some("1/48000")
            && wire_integer(&audio["start_pts"]) == Some(0),
        "Нарушена нулевая точка отсчёта звука программы или шкала 1/48000"
    );
    ensure!(
        wire_integer(&audio["duration_ts"]) == Some(expected_samples),
        "Объявленная длина звука не совпадает с кадровой длиной программы ({expected_samples} стереокадров)"
    );
    Ok(index)
}

fn read_process<M: Observation>(
    mut command: Command,
    range: AudioFrameRange,
    programme_samples: u64,
    deadline: Instant,
    cancel: &AtomicBool,
    meter: M,
) -> Result<(AudioLevels, M::Output)> {
    time_left(deadline, cancel)?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Не удалось запустить FFmpeg для измерения уровней")?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        bail!("Недоступны каналы вывода FFmpeg для измерения");
    };
    let (status, pcm, diagnostics) = thread::scope(|scope| {
        let pcm =
            scope.spawn(move || scan_pcm_observed(stdout, range, meter, Some((deadline, cancel))));
        let diagnostics = scope.spawn(|| scan_clock(stderr, range.end_sample(), programme_samples));
        let status = wait_bounded_with_cancel(
            &mut child,
            "FFmpeg звука программы",
            deadline.saturating_duration_since(Instant::now()),
            Some(cancel),
        );
        (status, pcm.join(), diagnostics.join())
    });
    let status = status?;
    let pcm = pcm.map_err(|_| anyhow::anyhow!("Проверка PCM завершилась аварийно"))?;
    let diagnostics =
        diagnostics.map_err(|_| anyhow::anyhow!("Проверка шкалы звука завершилась аварийно"))??;
    if !status.success() {
        let tail = String::from_utf8_lossy(&diagnostics);
        let message = format!("Ошибка декодирования AAC ({status}): {}", tail.trim());
        return match pcm {
            Ok(_) => Err(anyhow::anyhow!("{message}")),
            Err(error) => Err(error).context(message),
        };
    }
    pcm
}

fn read_again(reader: &mut impl Read, bytes: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(bytes) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

#[cfg(test)]
fn scan_pcm(pcm: impl Read, range: AudioFrameRange) -> Result<AudioLevels> {
    scan_pcm_observed(pcm, range, BasicOnly, None).map(|(basic, ())| basic)
}

fn scan_pcm_observed<M: Observation>(
    mut pcm: impl Read,
    range: AudioFrameRange,
    mut meter: M,
    stop: Option<(Instant, &AtomicBool)>,
) -> Result<(AudioLevels, M::Output)> {
    let mut accumulator = AudioAccumulator::new(range);
    let mut page = [0_u8; PCM_BLOCK_BYTES + STEREO_FRAME_BYTES - 1];
    let mut carry = 0;
    let mut seen = 0_u64;
    let expected = range.end_sample() - range.start_sample();
    loop {
        if let Some((deadline, cancel)) = stop {
            time_left(deadline, cancel)?;
        }
        let n = read_again(&mut pcm, &mut page[carry..]).context("Не удалось прочитать PCM")?;
        if n == 0 {
            break;
        }
        let filled = carry + n;
        let complete = filled - filled % STEREO_FRAME_BYTES;
        seen += (complete / STEREO_FRAME_BYTES) as u64;
        ensure!(
            seen <= expected,
            "FFmpeg вернул лишние стереокадры PCM: ожидалось {expected}, получено не менее {seen}"
        );
        for frame in page[..complete].chunks_exact(STEREO_FRAME_BYTES) {
            let left = f32::from_le_bytes(frame[..4].try_into().expect("PCM channel width"));
            let right = f32::from_le_bytes(frame[4..].try_into().expect("PCM channel width"));
            ensure!(
                left.is_finite() && right.is_finite(),
                "FFmpeg вернул недопустимое значение PCM (NaN или Inf)"
            );
            accumulator.push(left, right)?;
            meter.push_stereo(left, right);
        }
        page.copy_within(complete..filled, 0);
        carry = filled - complete;
    }
    ensure!(carry == 0, "FFmpeg вернул неполный стереокадр PCM");
    ensure!(
        seen == expected,
        "Недостаточно PCM: ожидалось {expected} стереокадров, получено {seen}"
    );
    let basic = accumulator.finish()?;
    Ok((basic, meter.finish()))
}

#[derive(Default)]
struct PrefixClock {
    frames: u64,
    samples: u64,
}

impl PrefixClock {
    fn eat(&mut self, line: &[u8], last_needed: u64, programme_samples: u64) -> Result<()> {
        let line = std::str::from_utf8(line).context("Недопустимые метки декодера AAC")?;
        let (_, fields) = line
            .split_once(']')
            .context("Нет полей шкалы декодированного AAC")?;
        let field = |key: &str| {
            fields
                .split_ascii_whitespace()
                .find_map(|s| s.strip_prefix(key))
        };
        let value = |key: &str| field(key).and_then(|s| s.parse::<u64>().ok());
        ensure!(
            value("n:") == Some(self.frames) && value("pts:") == Some(self.samples),
            "Нарушена непрерывная шкала AAC: ожидалась первая точка или очередной сэмпл {}",
            self.samples
        );
        ensure!(
            value("rate:") == Some(AUDIO_SAMPLE_RATE)
                && value("channels:") == Some(2)
                && field("chlayout:") == Some("stereo"),
            "При декодировании изменились частота или раскладка каналов AAC"
        );
        let duration = value("nb_samples:")
            .filter(|&n| (1..=AAC_LC_BLOCK).contains(&n))
            .context("Недопустимая длина декодированного блока AAC LC")?;
        self.samples = self
            .samples
            .checked_add(duration)
            .context("Переполнение шкалы декодированного AAC")?;
        self.frames += 1;
        // The last decoded AAC block may contain physical padding past
        // the edit-list's presentation end. Do not include it in results.
        // The block straddling end may include almost one full block
        // of look-ahead; FFmpeg's filter scheduler can then pull one
        // additional block before atrim signals EOF.
        ensure!(
            self.samples <= last_needed.saturating_add(2 * AAC_LC_BLOCK)
                && self.samples <= programme_samples.saturating_add(AAC_LC_BLOCK - 1),
            "FFmpeg декодировал больше префикса AAC, чем нужно"
        );
        Ok(())
    }
}

/// Parse the decoder's actual sample PTS before the count-based trim.
/// Clock messages are streamed, never accumulated; unrelated diagnostics
/// keep only a short tail. All PCM and stderr allocations combined <96 KiB.
fn scan_clock(mut stderr: impl Read, last_needed: u64, programme_samples: u64) -> Result<Vec<u8>> {
    let mut page = [0_u8; STDERR_PAGE_BYTES];
    let mut line = [0_u8; STDERR_LINE_BYTES];
    let mut used = 0;
    let mut read = 0;
    let mut clock = PrefixClock::default();
    let mut diagnostic_tail = Vec::with_capacity(DIAGNOSTIC_BYTES);
    let mut process = |line: &[u8]| -> Result<()> {
        if line.starts_with(CLOCK_MARK) {
            clock.eat(line, last_needed, programme_samples)
        } else {
            let remove = (diagnostic_tail.len() + line.len() + 1).saturating_sub(DIAGNOSTIC_BYTES);
            if remove > 0 {
                drop(diagnostic_tail.drain(..remove));
            }
            diagnostic_tail.extend_from_slice(line);
            diagnostic_tail.push(b'\n');
            Ok(())
        }
    };
    loop {
        let n = read_again(&mut stderr, &mut page).context("Не удалось прочитать метки FFmpeg")?;
        if n == 0 {
            break;
        }
        read += n;
        ensure!(
            read <= STDERR_BYTE_LIMIT,
            "FFmpeg превысил предел диагностики аудио"
        );
        for &byte in &page[..n] {
            if byte == b'\n' {
                process(&line[..used])?;
                used = 0;
            } else {
                ensure!(
                    used < line.len(),
                    "Слишком длинная строка диагностики звука FFmpeg"
                );
                line[used] = byte;
                used += 1;
            }
        }
    }
    if used > 0 {
        process(&line[..used])?;
    }
    ensure!(
        clock.samples >= last_needed,
        "Декодированный AAC не дошёл до выбранной границы: {} из {last_needed} сэмплов",
        clock.samples
    );
    Ok(diagnostic_tail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct Fragments<'a> {
        input: Cursor<&'a [u8]>,
        read_size: usize,
    }

    impl Read for Fragments<'_> {
        fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
            let count = self.read_size.min(to.len());
            self.read_size = self.read_size % 13 + 1;
            self.input.read(&mut to[..count])
        }
    }

    fn fragments(bytes: &[u8]) -> Fragments<'_> {
        Fragments {
            input: Cursor::new(bytes),
            read_size: 1,
        }
    }

    #[test]
    fn extended_meter_uses_the_same_validated_pcm_and_cancel_boundary() {
        let clock = ProgramClock::new(120, 400).unwrap();
        let range = AudioFrameRange::new(clock, 61, 62).unwrap();
        let inputs = (0..400)
            .flat_map(|i| {
                let sign = if i % 4 < 2 { 0.8_f32 } else { -0.8_f32 };
                [sign, 0.0].into_iter().flat_map(f32::to_le_bytes)
            })
            .collect::<Vec<_>>();
        let current = scan_pcm(fragments(&inputs), range).unwrap();
        let meters = || ProgrammeMeters {
            loudness: LoudnessMeter::new(),
            peaks: TruePeakMeter::new(),
        };
        let (basic, (integrated, true_peak)) =
            scan_pcm_observed(fragments(&inputs), range, meters(), None).unwrap();
        assert_eq!(basic, current);
        assert_eq!(integrated, IntegratedLoudness::InsufficientDuration);
        assert!(true_peak[0] > 1., "{true_peak:?}");
        assert_eq!(true_peak[1], 0.);
        let cancel = AtomicBool::new(true);
        assert!(scan_pcm_observed(
            fragments(&inputs),
            range,
            meters(),
            Some((Instant::now() + Duration::from_secs(2), &cancel)),
        )
        .unwrap_err()
        .to_string()
        .contains("отменено"));
        assert!(scan_pcm_observed(
            fragments(&inputs[..inputs.len() - 8]),
            range,
            meters(),
            None,
        )
        .is_err());
    }

    #[test]
    fn programme_audio_pcm_framing_is_strict_through_unaligned_reads() {
        let clock = ProgramClock::new(120, 400).unwrap();
        let range = AudioFrameRange::new(clock, 61, 62).unwrap();
        let frame: Vec<u8> = [0.5_f32, -1.25_f32]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        let mut bytes = frame.repeat(400);
        let levels = scan_pcm(fragments(&bytes), range).unwrap();
        assert_eq!(levels.range, range);
        assert_eq!(levels.channels[0].sample_peak, 0.5);
        assert_eq!(levels.channels[0].rms, 0.5);
        assert_eq!(levels.channels[0].full_scale_or_over, 0);
        assert_eq!(levels.channels[1].sample_peak, 1.25);
        assert_eq!(levels.channels[1].rms, 1.25);
        assert_eq!(levels.channels[1].full_scale_or_over, 400);
        assert!(scan_pcm(fragments(&bytes[..bytes.len() - 1]), range)
            .unwrap_err()
            .to_string()
            .contains("неполный"));
        assert!(scan_pcm(fragments(&bytes[..bytes.len() - 8]), range)
            .unwrap_err()
            .to_string()
            .contains("Недостаточно"));
        bytes.extend(frame);
        assert!(scan_pcm(fragments(&bytes), range)
            .unwrap_err()
            .to_string()
            .contains("лишние"));
        bytes.truncate(400 * 8);
        bytes[8..12].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(scan_pcm(fragments(&bytes), range)
            .unwrap_err()
            .to_string()
            .contains("NaN"));
    }

    fn row(n: u64, pts: i64, size: u64) -> String {
        format!(
            "[ashowinfo@kadrs_pcm @ 0xbe00] n:{n} pts:{pts} pts_time:0 fmt:fltp channels:2 chlayout:stereo rate:48000 nb_samples:{size} checksum:8130C08C plane_checksums: [ FFFFFF01 0000008D ]\n"
        )
    }

    #[test]
    fn programme_audio_prefix_accepts_gapless_padding_not_missing_or_off_clock_blocks() {
        // Last 848 physical PCM samples are AAC padding past programme
        // samples=1200; they aren't returned or included in the levels.
        let valid = format!("Input #0\n{}{}", row(0, 0, 1024), row(1, 1024, 1024));
        assert_eq!(
            scan_clock(fragments(valid.as_bytes()), 1200, 1200).unwrap(),
            b"Input #0\n"
        );
        // An early end inside the first packet may still decode both
        // the containing block and one scheduler look-ahead block.
        assert!(scan_clock(fragments(valid.as_bytes()), 400, 1200).is_ok());
        let broken = [
            format!("{}{}", row(0, -1024, 1024), row(1, 0, 1024)),
            format!("{}{}", row(0, 0, 1024), row(1, 1025, 1024)),
            format!("{}{}", row(0, 0, 1024), row(1, 1023, 1024)),
            format!("{}{}", row(0, 0, 1024), row(2, 1024, 1024)),
            format!("{}{}", row(0, 0, 1024), row(1, 1024, 0)),
            valid.replace("chlayout:stereo", "chlayout:mono"),
            valid.replace("rate:48000", "rate:44100"),
            row(0, 0, 1024),
        ];
        for evidence in broken {
            assert!(scan_clock(fragments(evidence.as_bytes()), 1200, 1200).is_err());
        }
        let oversized = format!("{valid}{}", row(2, 2048, 1024));
        assert!(scan_clock(fragments(oversized.as_bytes()), 1200, 1200).is_err());
        assert!(scan_clock(&[b'x'; STDERR_LINE_BYTES + 1][..], 1200, 1200).is_err());
    }

    #[test]
    fn programme_audio_header_rejects_bad_native_clock_and_multistream_selection() {
        let header = serde_json::json!({
            "format": {"format_name": "mov,mp4,m4a", "start_time": "0.000000"},
            "streams": [
                {"index": 3, "codec_type": "audio", "time_base":"1/48000", "start_pts": 0,
                 "duration_ts": 120400, "codec_name":"aac", "profile":"LC",
                 "sample_rate":"48000","channels":2,"channel_layout":"stereo"},
                {"index": 0, "codec_type": "video"}
            ]
        });
        let parse = |value: &Value| parse_audio_header(value.to_string().as_bytes(), 120400);
        assert_eq!(parse(&header).unwrap(), 3);
        for (key, value) in [
            ("codec_name", serde_json::json!("alac")),
            ("profile", serde_json::json!("HE-AAC")),
            ("channels", serde_json::json!(1)),
            ("channel_layout", serde_json::json!("dual mono")),
            ("sample_rate", serde_json::json!(44100)),
            ("start_pts", serde_json::json!(-1)),
            ("start_pts", serde_json::json!(1)),
            ("time_base", serde_json::json!("1/1000")),
            ("duration_ts", serde_json::json!(120399)),
            ("duration_ts", serde_json::json!(120401)),
            ("index", serde_json::json!(0)),
        ] {
            let mut bad = header.clone();
            bad["streams"][0][key] = value;
            assert!(parse(&bad).is_err(), "{key}");
        }
        let mut bad = header.clone();
        bad["format"]["start_time"] = serde_json::json!("0.001000");
        assert!(parse(&bad).is_err());
        let mut bad = header.clone();
        bad["streams"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!(
                {"index": 4, "codec_type": "audio", "codec_name": "aac"}
            ));
        assert!(parse(&bad).is_err());
    }

    #[test]
    fn programme_audio_real_aac_keeps_priming_and_one_non_codec_aligned_end() {
        let tools = MediaTools::discover().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("Program · stereo.mp4");
        let encode = command(tools.ffmpeg())
            .args([
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-filter_complex_threads",
                "1",
                "-f",
                "lavfi",
                "-i",
                "color=c=gray:size=64x36:rate=120",
                "-f",
                "lavfi",
                "-i",
                "aevalsrc=exprs=0.25*sin(2*PI*440*t)|0.1*sin(2*PI*700*t):sample_rate=48000",
                "-filter_complex",
                "[0:v]trim=end_frame=301[v];[1:a]atrim=end_sample=120400[a]",
                "-map",
                "[v]",
                "-map",
                "[a]",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-video_track_timescale",
                "120",
                "-movie_timescale",
                "48000",
                "-c:a",
                "aac",
                "-movflags",
                "+faststart",
                "-threads",
                "1",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            encode.status.success(),
            "{}",
            String::from_utf8_lossy(&encode.stderr)
        );

        let (media, clock) = tools.probe_baked_program(&path, 120).unwrap();
        assert_eq!(clock.frames(), 301);
        let receipt = std::fs::read(&path).unwrap();
        // Direct complete ordinary decoder from true file start. The
        // expected answer is a host slice of exact f32 bytes, not atrim.
        let decoded = command(tools.ffmpeg())
            .args(["-hide_banner", "-nostdin", "-v", "error", "-i"])
            .arg(&path)
            .args([
                "-map",
                "0:a:0",
                "-c:a",
                "pcm_f32le",
                "-f",
                "f32le",
                "pipe:1",
            ])
            .output()
            .unwrap();
        assert!(decoded.status.success());
        assert!(decoded.stdout.len() >= 120400 * 8);
        let cancel = AtomicBool::new(false);
        for (first, last) in [(0, 1), (64, 87), (298, 301), (0, 301)] {
            let range = AudioFrameRange::new(clock, first, last).unwrap();
            let measure = measure_program_audio(&tools, &media, clock, range, &cancel).unwrap();
            let bytes = &decoded.stdout[(first * 400 * 8) as usize..(last * 400 * 8) as usize];
            for channel in 0..2 {
                let amounts: Vec<f64> = bytes
                    .chunks_exact(8)
                    .map(|pair| {
                        f64::from(f32::from_le_bytes(
                            pair[channel * 4..channel * 4 + 4].try_into().unwrap(),
                        ))
                    })
                    .collect();
                let peak = amounts.iter().map(|x| x.abs()).fold(0.0, f64::max);
                let rms =
                    (amounts.iter().map(|x| x * x).sum::<f64>() / amounts.len() as f64).sqrt();
                let over = amounts.iter().filter(|x| x.abs() >= 1.0).count() as u64;
                assert_eq!(measure.channels[channel].sample_peak, peak);
                assert!((measure.channels[channel].rms - rms).abs() < 1e-12);
                assert_eq!(measure.channels[channel].full_scale_or_over, over);
            }
            assert_ne!(measure.channels[0], measure.channels[1]);
        }
        let region = AudioFrameRange::new(clock, 298, 301).unwrap();
        assert!(
            measure_program_audio(&tools, &media, clock, region, &AtomicBool::new(true))
                .unwrap_err()
                .to_string()
                .contains("отменено")
        );
        let wrong_clock = ProgramClock::new(60, clock.frames()).unwrap();
        assert!(measure_program_audio(&tools, &media, wrong_clock, region, &cancel).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), receipt);
    }

    #[test]
    fn programme_audio_fingerprint_detects_disappeared_or_rewritten_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("Program.mp4");
        fs::write(&path, b"aaaa").unwrap();
        let before = ProgrammeFingerprint::read(&path).unwrap();
        before.revalidate(&path).unwrap();
        // Distinct regular file (same-length), not tied to an mtime sleep.
        fs::rename(&path, directory.path().join("old.mp4")).unwrap();
        fs::write(&path, b"bbbb").unwrap();
        #[cfg(unix)]
        assert!(before.revalidate(&path).is_err());
        fs::remove_file(&path).unwrap();
        assert!(before.revalidate(&path).is_err());
    }
}

/// Retain only the exact post-AAC interval used for a saved-branch review.
/// The established Program meter checks the same selected stream, clock,
/// finite samples and exact count before either levels or PCM can escape.
pub(crate) fn capture_branch_program_audio(
    tools: &MediaTools,
    media: &Media,
    clock: ProgramClock,
    range: AudioFrameRange,
    cancel: &AtomicBool,
) -> Result<(AudioLevels, Vec<[f32; 2]>)> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Сравнение звука A/B отменено"
    );
    range.validate_for(clock)?;
    let (levels, pairs) =
        measure_exact(tools, media, clock, range, cancel, BranchPcm::new(range)?)?;
    ensure!(
        levels.range == range && pairs.len() as u64 == range.sample_count(),
        "Звук A/B не совпал с точным интервалом Program"
    );
    Ok((levels, pairs))
}

pub(crate) const MIN_BRANCH_AUDIO_PAIRS: u64 = AUDIO_SAMPLE_RATE / 4;
pub(crate) const MAX_BRANCH_AUDIO_PAIRS: u64 = 3 * AUDIO_SAMPLE_RATE;

struct BranchPcm {
    pairs: Vec<[f32; 2]>,
}

impl BranchPcm {
    fn new(range: AudioFrameRange) -> Result<Self> {
        let count = range.sample_count();
        ensure!(
            (MIN_BRANCH_AUDIO_PAIRS..=MAX_BRANCH_AUDIO_PAIRS).contains(&count),
            "Для звука A/B нужен интервал от 0,25 до 3 секунд"
        );
        let mut pairs = Vec::new();
        pairs.try_reserve_exact(usize::try_from(count)?)?;
        Ok(Self { pairs })
    }
}

impl Observation for BranchPcm {
    type Output = Vec<[f32; 2]>;

    fn push_stereo(&mut self, l: f32, r: f32) {
        // scan_pcm_observed admits only finite pairs and checks the total
        // against the pre-reserved exact count before pushing any block.
        self.pairs.push([l, r]);
    }

    fn finish(self) -> Self::Output {
        self.pairs
    }
}

#[cfg(test)]
mod branch_capture_tests {
    use super::*;

    #[test]
    fn retains_the_same_finite_bits_as_the_existing_meter_only_within_the_branch_budget(
    ) -> Result<()> {
        let clock = ProgramClock::new(120, 400)?;
        let selected = |frames: u64| AudioFrameRange::new(clock, 17, 17 + frames);
        assert!(BranchPcm::new(selected(29)?).is_err());
        let range = selected(30)?;
        let capture = BranchPcm::new(range)?;
        assert!(BranchPcm::new(selected(360)?).is_ok());
        assert!(BranchPcm::new(selected(361)?).is_err());

        let mut raw = Vec::new();
        for n in 0..range.sample_count() {
            raw.extend_from_slice(&((n % 23) as f32 * -0.07).to_le_bytes());
            raw.extend_from_slice(&(if n % 17 == 0 { 1.25_f32 } else { -0.0 }).to_le_bytes());
        }
        let baseline = scan_pcm(raw.as_slice(), range)?;
        let (levels, pairs) = scan_pcm_observed(raw.as_slice(), range, capture, None)?;
        assert_eq!(levels, baseline);
        assert_eq!(pairs.len() as u64, range.sample_count());
        for (pair, bytes) in pairs.iter().zip(raw.chunks_exact(8)) {
            assert_eq!(pair[0].to_le_bytes().as_slice(), &bytes[..4]);
            assert_eq!(pair[1].to_le_bytes().as_slice(), &bytes[4..]);
        }
        assert!(scan_pcm_observed(&raw[8..], range, BranchPcm::new(range)?, None).is_err());
        raw[..4].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(scan_pcm_observed(raw.as_slice(), range, BranchPcm::new(range)?, None).is_err());
        Ok(())
    }
}
