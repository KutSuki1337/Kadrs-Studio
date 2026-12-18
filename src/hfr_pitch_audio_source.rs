//! Live proof for the narrow HFR "lower pitch" mode. No extraction file,
//! no audio interpolation here, and no permanent lock or historical hash.

use crate::{
    catalog_assets::Sha256,
    hfr_pitch_audio::{HfrPitchAudioClock, HfrPitchAudioInput},
    high_rate_source::HighRateSource,
    media::{
        checked_output_with_cancel, command, local_file, wait_bounded_with_cancel, MediaTools,
    },
    model::Media,
};
use anyhow::{bail, ensure, Context, Result};
use same_file::Handle;
use serde_json::Value;
use std::{
    fs::{self, Metadata, OpenOptions},
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

const HEADER_BYTES: usize = 32 * 1024;
const AUDIO_TIMEOUT: Duration = Duration::from_secs(20);
const AUDIO_HEADER_TIMEOUT: Duration = Duration::from_secs(6);
const LOG_BYTES: usize = 4 * 1024 * 1024;
const LOG_LINE: usize = 4 * 1024;
const MARK: &[u8] = b"[ashowinfo@kadrs_hfr_pcm ";
const TWO_S16_BYTES: u64 = 4;
pub(crate) const MOV: &[&str] = &[
    "-protocol_whitelist",
    "file",
    "-format_whitelist",
    "mov",
    "-enable_drefs",
    "0",
    "-use_absolute_path",
    "0",
    "-advanced_editlist",
    "1",
    "-max_alloc",
    "67108864",
    "-max_streams",
    "32",
    "-max_pixels",
    "8294400",
    "-threads",
    "1",
    "-probesize",
    "8388608",
    "-analyzeduration",
    "5000000",
    "-err_detect",
    "explode",
];

/// Checked stream and extent, bound to the exact in-memory high-rate media
/// and to the current original. A late check is not a fresh audio decode.
#[derive(Debug)]
pub struct HfrPitchAudioSourceProof {
    media: Media,
    path: PathBuf,
    file: FileIdentity,
    picture: PictureClock,
    stream: u32,
    samples: u64,
    input: HfrPitchAudioInput,
    aac_padding: Option<u64>,
}

impl HfrPitchAudioSourceProof {
    pub fn stream(&self) -> u32 {
        self.stream
    }

    /// Exclusive end, counted in actual original 48 kHz stereo sample pairs.
    pub fn samples(&self) -> u64 {
        self.samples
    }

    pub fn input(&self) -> HfrPitchAudioInput {
        self.input
    }

    /// Physically decoded AAC tail beyond the logical source interval.
    /// `None` for the strict PCM mode, including PCM files with no tail.
    pub fn aac_padding(&self) -> Option<u64> {
        self.aac_padding
    }

    pub(crate) fn begin_aac(media: &Media, video: &HighRateSource) -> Result<Self> {
        let timing = PictureClock::from_video(video)?;
        let clock = HfrPitchAudioClock::new(timing.fps, timing.frames, 0)?;
        ensure!(
            media.has_audio && media.duration_ms == clock.source_samples() / 48,
            "Для AAC HFR нужна полная дорожка исходника от 1 до 12 целых секунд"
        );
        ensure!(
            media
                .path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("mov")),
            "Звуку AAC HFR нужен исходный QuickTime MOV, не MP4"
        );
        let stream = video
            .audio_stream()
            .context("В исходнике HFR нет AAC дорожки")?;
        let (path, _) = local_file(&media.path)?;
        let witness = Self {
            media: media.clone(),
            file: FileIdentity::open(&media.path, &path)?,
            path,
            picture: timing,
            stream,
            samples: clock.source_samples(),
            input: HfrPitchAudioInput::AacLc,
            aac_padding: None,
        };
        witness.revalidate_for(media, video)?;
        Ok(witness)
    }

    pub(crate) fn finish_aac(mut self, padding: u64) -> Self {
        debug_assert_eq!(self.input, HfrPitchAudioInput::AacLc);
        self.aac_padding = Some(padding);
        self
    }

    pub(crate) fn aac_file(&self) -> &std::fs::File {
        self.file.handle.as_file()
    }

    pub(crate) fn source_path(&self) -> &Path {
        &self.path
    }

    pub fn revalidate(&self) -> Result<()> {
        self.file.revalidate(&self.media.path, &self.path)
    }

    pub fn revalidate_for(&self, media: &Media, video: &HighRateSource) -> Result<()> {
        ensure!(
            self.media == *media
                && self.path == video.path()
                && self.picture == PictureClock::from_video(video)?
                && video.audio_stream() == Some(self.stream),
            "Звук HFR проверен для другого исходника или другого кадрового такта"
        );
        self.revalidate()?;
        video.revalidate_media(media)?;
        self.revalidate()
    }
}

#[derive(Debug, PartialEq, Eq)]
struct PictureClock {
    video_stream: u32,
    fps: u32,
    frames: u64,
    first: (u64, u32, u32),
    last: (u64, u32, u32),
}

impl PictureClock {
    fn from_video(video: &HighRateSource) -> Result<Self> {
        Ok(Self {
            video_stream: video.video_stream(),
            fps: video.fps(),
            frames: video.frames(),
            first: video.frame_pts(0).context("Нет первого кадра HFR")?,
            last: video
                .frame_pts(video.frames().saturating_sub(1))
                .context("Нет последнего кадра HFR")?,
        })
    }
}

#[derive(Debug)]
struct FileIdentity {
    /// Retains the open original, so its inode remains distinct from a replacement.
    handle: Handle,
    metadata: Metadata,
}

impl FileIdentity {
    fn open(requested: &Path, canonical: &Path) -> Result<Self> {
        ensure!(
            fs::symlink_metadata(requested).is_ok_and(|metadata| metadata.is_file()),
            "Звук HFR требует обычный локальный MOV без символической ссылки"
        );
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(0o400000 | 0o4000); // O_NOFOLLOW | O_NONBLOCK
        }
        let file = options
            .open(canonical)
            .context("Не удалось открыть исходник звука HFR")?;
        let metadata = file.metadata()?;
        ensure!(metadata.is_file(), "Исходник звука HFR не обычный файл");
        let out = Self {
            handle: Handle::from_file(file)?,
            metadata,
        };
        out.revalidate(requested, canonical)?;
        Ok(out)
    }

    fn revalidate(&self, requested: &Path, canonical: &Path) -> Result<()> {
        let current = fs::symlink_metadata(canonical).context("Исходник звука HFR изменился")?;
        ensure!(
            fs::symlink_metadata(requested).is_ok_and(|metadata| metadata.is_file())
                && current.is_file()
                && requested.canonicalize().ok().as_deref() == Some(canonical)
                && current.len() == self.metadata.len()
                && current.modified()? == self.metadata.modified()?,
            "Исходник звука HFR изменился после проверки"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let stamp = |m: &Metadata| (m.dev(), m.ino(), m.ctime(), m.ctime_nsec());
            ensure!(
                stamp(&current) == stamp(&self.metadata),
                "Исходник звука HFR изменился после проверки"
            );
            let _held_original = &self.handle;
        }
        #[cfg(not(unix))]
        ensure!(
            Handle::from_path(canonical)? == self.handle,
            "Исходник звука HFR изменился после проверки"
        );
        Ok(())
    }
}

/// Admit only actual local QuickTime MOV with one strict H.264 HFR picture
/// and one S16 stereo 48 kHz PCM track. Both edited and raw MOV presentation
/// must decode from zero continuously to the same exact length and identical
/// PCM; an edit list affecting sound, AAC priming/tail, and all other codecs
/// are deliberately unsupported. No decoded clip is retained in memory.
pub fn prove_hfr_pitch_audio_source(
    tools: &MediaTools,
    media: &Media,
    video: &HighRateSource,
    cancel: &AtomicBool,
) -> Result<HfrPitchAudioSourceProof> {
    let deadline = Instant::now() + AUDIO_TIMEOUT;
    remaining(deadline, cancel)?;
    let timing = PictureClock::from_video(video)?;
    let clock = HfrPitchAudioClock::new(timing.fps, timing.frames, 0)?;
    ensure!(
        media.has_audio && media.duration_ms == clock.source_samples() / 48,
        "Для звука HFR нужна полная дорожка исходника целой длительности, от 1 до 12 секунд"
    );
    ensure!(
        media
            .path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mov")),
        "Вариант PCM требует оригинал QuickTime MOV с одной дорожкой PCM S16, стерео 48 кГц"
    );
    let stream = video
        .audio_stream()
        .context("В исходнике HFR нет звуковой дорожки")?;
    let (path, _) = local_file(&media.path)?;
    let witness = HfrPitchAudioSourceProof {
        media: media.clone(),
        file: FileIdentity::open(&media.path, &path)?,
        path,
        picture: timing,
        stream,
        samples: clock.source_samples(),
        input: HfrPitchAudioInput::Pcm16,
        aac_padding: None,
    };
    witness.revalidate_for(media, video)?;
    let mut probe = command(tools.ffprobe());
    probe
        .args(["-hide_banner", "-v", "error"])
        .args(MOV)
        .args([
            "-ignore_editlist", "0", "-show_entries",
            "stream=index,codec_type,codec_name,codec_tag_string,sample_fmt,channels,channel_layout,sample_rate,bits_per_sample,time_base,start_pts,duration_ts:format=format_name:format_tags=major_brand",
            "-of", "json", "-i",
        ])
        .arg(&witness.path);
    let json = checked_output_with_cancel(
        probe,
        "FFprobe: PCM исходника HFR",
        HEADER_BYTES,
        remaining(deadline, cancel)?.min(AUDIO_HEADER_TIMEOUT),
        Some(cancel),
    )?;
    check_header(&json, witness.picture.video_stream, stream, witness.samples)?;
    witness.revalidate()?;

    let shown = inspect_pcm(tools, &witness, false, deadline, cancel)?;
    witness.revalidate()?;
    let raw = inspect_pcm(tools, &witness, true, deadline, cancel)
        .context("Звуковой монтаж MOV не может сдвигать или обрезать оригинал HFR")?;
    ensure!(
        shown == raw,
        "Звуковой монтаж MOV меняет оригинальные стереосэмплы HFR"
    );
    remaining(deadline, cancel)?;
    witness.revalidate_for(media, video)?;
    Ok(witness)
}

pub(crate) fn remaining(deadline: Instant, cancel: &AtomicBool) -> Result<Duration> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Проверка звука HFR отменена"
    );
    let time = deadline.saturating_duration_since(Instant::now());
    ensure!(!time.is_zero(), "Проверка звука HFR не завершилась за 20 с");
    Ok(time)
}

fn number(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        let value = value.as_str()?;
        value
            .bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| value.parse().ok())
            .flatten()
    })
}

fn check_header(bytes: &[u8], video_index: u32, audio_index: u32, samples: u64) -> Result<()> {
    let value: Value =
        serde_json::from_slice(bytes).context("Неверный отчёт FFprobe о звуке HFR")?;
    let format = &value["format"];
    ensure!(
        format["format_name"]
            .as_str()
            .is_some_and(|s| s.split(',').any(|name| name == "mov"))
            && format["tags"]["major_brand"].as_str() == Some("qt  "),
        "Звуку HFR нужен оригинальный контейнер QuickTime MOV"
    );
    let streams = value["streams"]
        .as_array()
        .context("В MOV HFR нет таблицы дорожек")?;
    ensure!(
        streams.len() == 2
            && video_index != audio_index
            && streams
                .iter()
                .any(|s| number(&s["index"]) == Some(u64::from(video_index))
                    && s["codec_type"].as_str() == Some("video")
                    && s["codec_name"].as_str() == Some("h264")),
        "Звуку HFR нужны ровно одно проверенное видео H.264 и одна дорожка PCM"
    );
    let audio = streams
        .iter()
        .find(|s| number(&s["index"]) == Some(u64::from(audio_index)))
        .context("В MOV нет выбранной звуковой дорожки HFR")?;
    ensure!(
        audio["codec_type"].as_str() == Some("audio")
            && matches!(
                (
                    audio["codec_name"].as_str(),
                    audio["codec_tag_string"].as_str()
                ),
                (Some("pcm_s16le"), Some("sowt")) | (Some("pcm_s16be"), Some("twos"))
            )
            && audio["sample_fmt"].as_str() == Some("s16")
            && audio["channel_layout"].as_str() == Some("stereo")
            && number(&audio["channels"]) == Some(2)
            && number(&audio["sample_rate"]) == Some(48_000)
            && number(&audio["bits_per_sample"]) == Some(16),
        "Звуку HFR нужна одна дорожка PCM S16, стерео 48 кГц в MOV (не AAC)"
    );
    ensure!(
        audio["time_base"].as_str() == Some("1/48000")
            && number(&audio["start_pts"]) == Some(0)
            && number(&audio["duration_ts"]) == Some(samples),
        "Звук HFR должен начинаться с нуля и длиться ровно {samples} стереосэмплов в такте 1/48000"
    );
    Ok(())
}

fn inspect_pcm(
    tools: &MediaTools,
    witness: &HfrPitchAudioSourceProof,
    raw: bool,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<String> {
    remaining(deadline, cancel)?;
    let mut process = command(tools.ffmpeg());
    process
        .args([
            "-hide_banner",
            "-nostdin",
            "-nostats",
            "-v",
            "info",
            "-xerror",
            "-copyts",
            "-filter_threads",
            "1",
        ])
        .args(MOV)
        .args(["-ignore_editlist", if raw { "1" } else { "0" }, "-i"])
        .arg(&witness.path)
        .args([
            "-map",
            &format!("0:{}", witness.stream),
            "-vn",
            "-dn",
            "-sn",
            // Preserve incoming PTS and order. No trim, silence, resample, timestamp reset
            // or limit conceals a short/missing/extra decoded frame.
            "-af",
            "ashowinfo@kadrs_hfr_pcm",
            "-c:a",
            "pcm_s16le",
            "-f",
            "s16le",
            "pipe:1",
        ]);
    let mut child = process
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Не удалось декодировать PCM звука HFR")?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        bail!("FFmpeg не открыл каналы проверки PCM HFR");
    };
    let (status, hash, drawn_clock) = thread::scope(|scope| {
        let hash = scope.spawn(move || scan_pcm(stdout, witness.samples));
        let log = scope.spawn(move || scan_clock(stderr, witness.samples));
        let status = wait_bounded_with_cancel(
            &mut child,
            "FFmpeg звук HFR",
            deadline.saturating_duration_since(Instant::now()),
            Some(cancel),
        );
        (status, hash.join(), log.join())
    });
    let status = status?;
    drawn_clock.map_err(|_| anyhow::anyhow!("Проверка такта PCM HFR прервана"))??;
    ensure!(status.success(), "Ошибка декодирования PCM HFR: {status}");
    hash.map_err(|_| anyhow::anyhow!("Проверка стереосэмплов HFR прервана"))?
}

fn scan_pcm(mut reader: impl Read, samples: u64) -> Result<String> {
    let expected = samples
        .checked_mul(TWO_S16_BYTES)
        .context("Слишком длинный PCM HFR")?;
    let mut count = 0;
    let mut chunk = [0; 8192];
    let mut hash = Sha256::new();
    loop {
        let size = match reader.read(&mut chunk) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if size == 0 {
            break;
        }
        count += size as u64;
        ensure!(
            count <= expected,
            "Декодировано больше {samples} стереосэмплов HFR"
        );
        hash.update(&chunk[..size]);
    }
    ensure!(
        count == expected,
        "PCM HFR не содержит ожидаемые {samples} стереосэмплов"
    );
    Ok(hash.finish_hex())
}

fn scan_clock(reader: impl Read, expected: u64) -> Result<()> {
    let mut reader = BufReader::with_capacity(8192, reader);
    let mut total = 0usize;
    let mut start = 0;
    let mut index = 0;
    let mut line = Vec::with_capacity(512);
    loop {
        line.clear();
        // BufRead without an unbounded read_line allocation.
        let n = (&mut reader)
            .take((LOG_LINE + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        total += n;
        ensure!(
            n <= LOG_LINE && total <= LOG_BYTES,
            "Слишком большой отчёт PCM HFR"
        );
        if !line.starts_with(MARK) {
            continue;
        }
        let text = std::str::from_utf8(&line).context("Неверная шкала PCM HFR")?;
        let (_, fields) = text
            .split_once("] ")
            .context("Неверная строка шкалы PCM HFR")?;
        let field = |name: &str| {
            let mut values = fields
                .split_ascii_whitespace()
                .filter_map(|token| token.strip_prefix(name));
            let value = values.next()?;
            values.next().is_none().then_some(value)
        };
        let integer = |name: &str| {
            field(name).and_then(|v| {
                v.bytes()
                    .all(|c| c.is_ascii_digit())
                    .then(|| v.parse::<u64>().ok())
                    .flatten()
            })
        };
        let length = integer("nb_samples:").context("В PCM HFR не указан размер блока")?;
        ensure!(
            integer("n:") == Some(index)
                && integer("pts:") == Some(start)
                && integer("rate:") == Some(48_000)
                && integer("channels:") == Some(2)
                && field("fmt:") == Some("s16")
                && field("chlayout:") == Some("stereo")
                && length > 0
                && length <= expected - start,
            "Непрерывный стереотакт PCM HFR нарушен у сэмпла {start}"
        );
        start += length;
        index += 1;
    }
    ensure!(
        start == expected,
        "PCM HFR закончился после {start}, ожидалось {expected} стереосэмплов"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(index: i64, pts: i64, len: u64) -> String {
        format!("[ashowinfo@kadrs_hfr_pcm @ 0xff] n:{index} pts:{pts} pts_time:0 fmt:s16 channels:2 chlayout:stereo rate:48000 nb_samples:{len} checksum:1234\n")
    }

    #[test]
    fn requires_actual_contiguous_origin_and_exact_end() {
        assert!(scan_clock(format!("{}{}", row(0, 0, 7), row(1, 7, 3)).as_bytes(), 10).is_ok());
        for (second, len) in [(8, 2), (6, 4), (7, 4), (7, 2), (7, 0)] {
            assert!(scan_clock(
                format!("{}{}", row(0, 0, 7), row(1, second, len)).as_bytes(),
                10
            )
            .is_err());
        }
        assert!(scan_clock(row(0, -1, 10).as_bytes(), 10).is_err());
        assert!(scan_clock(row(1, 0, 10).as_bytes(), 10).is_err());
        assert!(scan_clock(&vec![b'x'; LOG_LINE + 1][..], 10).is_err());
    }

    #[test]
    fn exact_pcm_payload_is_independently_counted_and_hashed() {
        let signal = [1_u8; 28];
        assert_eq!(
            scan_pcm(&signal[..], 7).unwrap(),
            crate::catalog_assets::sha256_hex(&signal)
        );
        assert!(scan_pcm(&signal[..27], 7).is_err());
        assert!(scan_pcm(&signal[..], 6).is_err());
    }
}
