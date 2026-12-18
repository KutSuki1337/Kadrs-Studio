//! Bounded local-only Source pixels and their physical presentation clock.
//! This path does not see a running game or the Program/Timeline.

use crate::{
    foundation::clock::TimeBase,
    high_rate_source::verify_video_header,
    media::{
        checked_output_with_cancel, command, local_file, selected_streams_from_probe, MediaTools,
    },
    model::Media,
};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::{self, File, Metadata},
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Child, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

pub const WIDTH: u32 = 480;
pub const HEIGHT: u32 = 270;
pub const MAX_FRAMES: u32 = 3600;

const FRAME_BYTES: usize = WIDTH as usize * HEIGHT as usize;
const MAX_INPUT_BYTES: u64 = 512 * 1024 * 1024;
const MAX_SECONDS: i128 = 60;
const MAX_STREAMS: usize = 16;
const HEADER_BYTES: usize = 256 * 1024;
const HEADER_TIMEOUT: Duration = Duration::from_secs(8);
const DECODE_TIMEOUT: Duration = Duration::from_secs(45);
const LINE_BYTES: usize = 4096;
const DIAGNOSTIC_BYTES: usize = 4096;
const STD_ERR_BUDGET: usize = 8 * 1024 * 1024;
const INPUT_MARK: &[u8] = b"[showinfo@kadrs_input @ ";
const GRAY_MARK: &[u8] = b"[showinfo@kadrs_gray @ ";

const MOV_OPTIONS: &[&str] = &[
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
    "-max_streams",
    "16",
    "-max_alloc",
    "33554432",
    "-max_pixels",
    "2088960", // 1920 × 1088 permits coded H.264 macroblock padding.
    "-probesize",
    "4194304",
    "-analyzeduration",
    "3000000",
    "-threads",
    "1",
    "-err_detect",
    "explode",
];
const HEADER_FIELDS: &str = concat!(
    "stream=index,codec_type,codec_name,width,height,channels,start_time,start_pts,",
    "duration,duration_ts,time_base,nb_frames,field_order,pix_fmt,bits_per_raw_sample,",
    "sample_aspect_ratio,color_space,color_range,color_transfer,color_primaries:",
    "stream_disposition=default,attached_pic,timed_thumbnails,still_image:",
    "stream_tags=DURATION,rotate:stream_side_data=side_data_type,rotation:",
    "format=format_name,start_time,duration:format_tags=major_brand",
);

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    pub ordinal: u32,
    pub pts: i64,
    pub num: u32,
    pub den: u32,
}

#[derive(Debug)]
pub struct SourceFrame {
    pub stamp: Stamp,
    pub gray: Vec<u8>,
}

/// Transient original-file identity; not a durable proof or content hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceWitness {
    requested: PathBuf,
    canonical: PathBuf,
    stamp: FileStamp,
    duration_ms: u64,
    has_audio: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    object: (u64, u64),
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(not(unix))]
    created: Option<SystemTime>,
}

impl FileStamp {
    fn read(file: &Metadata) -> Result<Self> {
        ensure!(
            file.file_type().is_file() && (1..=MAX_INPUT_BYTES).contains(&file.len()),
            "Для черновика нужен непустой обычный файл до 512 МиБ без символической ссылки"
        );
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            size: file.len(),
            modified: file.modified()?,
            #[cfg(unix)]
            object: (file.dev(), file.ino()),
            #[cfg(unix)]
            changed: (file.ctime(), file.ctime_nsec()),
            #[cfg(not(unix))]
            created: file.created().ok(),
        })
    }
}

impl SourceWitness {
    pub fn capture(media: &Media) -> Result<Self> {
        let direct = fs::symlink_metadata(&media.path).context("Исходный файл недоступен")?;
        let stamp = FileStamp::read(&direct)?;
        let (canonical, resolved) = local_file(&media.path)?;
        ensure!(
            stamp == FileStamp::read(&resolved)?,
            "Исходный файл изменился при проверке пути"
        );
        Ok(Self {
            requested: media.path.clone(),
            canonical,
            stamp,
            duration_ms: media.duration_ms,
            has_audio: media.has_audio,
        })
    }

    pub fn revalidate(&self, media: &Media) -> Result<()> {
        ensure!(
            &Self::capture(media)? == self,
            "Исходный файл изменился; откройте новый черновик"
        );
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Header {
    video: u32,
    width: u32,
    height: u32,
    clock: TimeBase,
    frames: u64,
}

pub fn inspect_frame(
    tools: &MediaTools,
    media: &Media,
    ordinal: u32,
    cancel: &AtomicBool,
) -> Result<SourceFrame> {
    ensure!(
        ordinal < MAX_FRAMES,
        "Номер кадра выходит за предел черновика"
    );
    let mut result = None;
    scan_frames(tools, media, ordinal + 1, cancel, |stamp, pixels| {
        if stamp.ordinal == ordinal {
            result = Some(SourceFrame {
                stamp,
                gray: pixels.to_vec(),
            });
        }
        Ok(())
    })?;
    result.context("В исходнике нет такого декодированного кадра")
}

/// Stream the verified original prefix in presentation order. The visitor
/// may run before the final clean EOF and file-identity checks: keep its
/// output in a provisional draft and discard it if this function returns Err.
pub fn scan_frames(
    tools: &MediaTools,
    media: &Media,
    end_exclusive: u32,
    cancel: &AtomicBool,
    mut visit: impl FnMut(Stamp, &[u8]) -> Result<()>,
) -> Result<u32> {
    ensure!(
        (1..=MAX_FRAMES).contains(&end_exclusive),
        "Граница черновика должна быть от 1 до {MAX_FRAMES} кадров"
    );
    check_cancel(cancel)?;
    let source = SourceWitness::capture(media)?;
    let header = probe_header(tools, media, &source, cancel)?;
    let frames = end_exclusive.min(header.frames.min(u64::from(MAX_FRAMES)) as u32);
    let count = decode(
        tools,
        &source.canonical,
        header,
        end_exclusive,
        frames,
        cancel,
        &mut visit,
    )?;
    source.revalidate(media)?;
    check_cancel(cancel)?;
    Ok(count)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Чтение исходных кадров отменено"
    );
    Ok(())
}

fn probe_header(
    tools: &MediaTools,
    media: &Media,
    source: &SourceWitness,
    cancel: &AtomicBool,
) -> Result<Header> {
    let mut magic = [0; 8];
    File::open(&source.canonical)?
        .read_exact(&mut magic)
        .context("Не удалось прочитать заголовок MP4/MOV")?;
    ensure!(
        &magic[4..] == b"ftyp",
        "Черновик поддерживает локальные MP4/MOV"
    );
    let mut ffprobe = command(tools.ffprobe());
    ffprobe
        .args(["-hide_banner", "-v", "error"])
        .args(MOV_OPTIONS)
        .args(["-show_entries", HEADER_FIELDS, "-of", "json", "-i"])
        .arg(&source.canonical);
    let bytes = checked_output_with_cancel(
        ffprobe,
        "Проверка MP4/MOV для черновика",
        HEADER_BYTES,
        HEADER_TIMEOUT,
        Some(cancel),
    )?;
    let (selected, _) = selected_streams_from_probe(&bytes)?;
    let (_, remembered) = tools.cached_video_input(&source.canonical)?;
    ensure!(
        remembered.is_none_or(|current| current == selected),
        "Выбранный видеопоток изменился; импортируйте исходник снова"
    );
    let report: Value = serde_json::from_slice(&bytes)?;
    let header = parse_header(&report, selected)?;
    source.revalidate(media)?;
    check_cancel(cancel)?;
    Ok(header)
}

fn parse_header(report: &Value, selected: u32) -> Result<Header> {
    let format = &report["format"];
    ensure!(
        format["format_name"]
            .as_str()
            .is_some_and(|s| s.split(',').any(|name| name == "mov"))
            && format["tags"]["major_brand"].as_str().is_some_and(|s| {
                matches!(
                    s,
                    "qt  "
                        | "isom"
                        | "iso2"
                        | "iso3"
                        | "iso4"
                        | "iso5"
                        | "iso6"
                        | "iso7"
                        | "iso8"
                        | "iso9"
                        | "mp41"
                        | "mp42"
                        | "avc1"
                        | "M4V "
                        | "MSNV"
                )
            }),
        "Неподдерживаемый тип локального MP4/MOV"
    );
    let streams = report["streams"]
        .as_array()
        .context("У MP4/MOV нет списка потоков")?;
    ensure!(
        streams.len() <= MAX_STREAMS,
        "Слишком много потоков исходника"
    );
    let mut matches = streams
        .iter()
        .filter(|s| uint(&s["index"]) == Some(u64::from(selected)));
    let video = matches.next().context("Не найден выбранный видеопоток")?;
    ensure!(
        matches.next().is_none(),
        "Выбранный номер видеопотока неоднозначен"
    );
    verify_video_header(video)
        .context("Черновик требует прогрессивный 8-битный H.264 SDR без поворота")?;
    let axes = |key: &str, cap: u32| -> Result<u32> {
        uint(&video[key])
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| (1..=cap).contains(&v))
            .context("Размер выбранного исходного видео должен быть не больше 1920×1080")
    };
    let width = axes("width", 1920)?;
    let height = axes("height", 1080)?;
    ensure!(
        video["sample_aspect_ratio"].as_str() == Some("1:1"),
        "Черновик требует исходник с явно квадратным SAR 1:1"
    );
    ensure!(
        uint(&video["start_pts"]) == Some(0) && video["start_time"].as_str() == Some("0.000000"),
        "Видеопоток черновика должен начинаться с исходного PTS 0"
    );
    let clock = parse_ratio(
        video["time_base"]
            .as_str()
            .context("Не найдена шкала видеопотока")?,
    )?;
    let frames = uint(&video["nb_frames"])
        .filter(|n| *n > 0)
        .context("Обычный MP4/MOV должен содержать известное число видеокадров")?;
    Ok(Header {
        video: selected,
        width,
        height,
        clock,
        frames,
    })
}

fn uint(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        let s = value.as_str()?;
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    })
}

fn parse_ratio(value: &str) -> Result<TimeBase> {
    let (a, b) = value.split_once('/').context("Некорректная шкала PTS")?;
    let part = |s: &str| -> Result<u32> {
        ensure!(
            !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()),
            "Некорректная шкала PTS"
        );
        let u: u32 = s.parse()?;
        ensure!(
            (1..=i32::MAX as u32).contains(&u),
            "Шкала PTS вне допустимого диапазона"
        );
        Ok(u)
    };
    Ok(TimeBase::new(part(a)?, part(b)?)?)
}

fn decode(
    tools: &MediaTools,
    path: &Path,
    header: Header,
    requested: u32,
    expected: u32,
    cancel: &AtomicBool,
    visit: &mut impl FnMut(Stamp, &[u8]) -> Result<()>,
) -> Result<u32> {
    let graph = format!(
        "trim=end_frame={requested},showinfo@kadrs_input=checksum=0,\
          scale={WIDTH}:{HEIGHT}:flags=bilinear,setsar=1,format=gray,showinfo@kadrs_gray=checksum=1"
    );
    let mut process = command(tools.ffmpeg());
    process
        .env_remove("AV_LOG_FORCE_COLOR")
        .env("AV_LOG_FORCE_NOCOLOR", "1")
        .args([
            "-nostdin",
            "-hide_banner",
            "-nostats",
            "-v",
            "info",
            "-xerror",
            "-copyts",
            "-filter_threads",
            "1",
            "-noautorotate",
        ])
        .args(MOV_OPTIONS)
        .arg("-i")
        .arg(path)
        .args([
            "-map",
            &format!("0:{}", header.video),
            "-an",
            "-sn",
            "-dn",
            "-vf",
            &graph,
            "-frames:v",
            &requested.to_string(),
            "-noautoscale",
            "-fps_mode",
            "passthrough",
            "-enc_time_base",
            "filter",
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-pix_fmt",
            "gray",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
    check_cancel(cancel)?;
    let mut child = process
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Не удалось запустить FFmpeg для черновика")?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        kill_wait(&mut child);
        bail!("Не удалось открыть потоки кадров и меток FFmpeg");
    };

    let deadline = Instant::now() + DECODE_TIMEOUT;
    let stop = AtomicBool::new(false);
    let mut visit_error = None;
    let (status, pictures, log) = thread::scope(|threads| {
        // Only timestamp/checksum records are queued; Ledger rejects row
        // N+1, so at most 3600 records live here, never a queue of pictures.
        let (sender, receiver) = mpsc::channel();
        let pending = &stop;
        let watcher = threads.spawn(move || watch(child, pending, cancel, deadline));
        let pending = &stop;
        let logger = threads.spawn(move || {
            let result = read_log(stderr, header, expected, sender);
            if result.is_err() {
                pending.store(true, Ordering::Relaxed);
            }
            result
        });
        let mut halt = StopOnDrop(Some(&stop));
        let pictures = read_pictures(
            stdout,
            receiver,
            expected,
            cancel,
            deadline,
            &mut |stamp, bytes| {
                if let Err(error) = visit(stamp, bytes) {
                    visit_error = Some(error);
                    bail!("Обработка исходных пикселей остановлена");
                }
                Ok(())
            },
        );
        if pictures.is_ok() {
            halt.0 = None;
        }
        drop(halt);
        (watcher.join(), pictures, logger.join())
    });
    let status = status.map_err(|_| anyhow::anyhow!("Проверка процесса FFmpeg прервана"))?;
    check_cancel(cancel)?;
    if let Some(error) = visit_error {
        return Err(error);
    }
    ensure!(
        Instant::now() < deadline,
        "Декодирование исходных кадров превысило 45 секунд"
    );
    let (logs, diagnostics) = log.map_err(|_| anyhow::anyhow!("Поток меток FFmpeg прерван"))??;
    let pictures = pictures?;
    let status = status?;
    ensure!(
        status.success(),
        "FFmpeg не смог декодировать исходник ({status}): {}",
        String::from_utf8_lossy(&diagnostics).trim()
    );
    ensure!(
        logs==pictures && pictures==expected,
        "Кадры не совпали с метками или заявленным концом видео: {pictures} из {expected}, меток {logs}"
    );
    Ok(pictures)
}

struct StopOnDrop<'a>(Option<&'a AtomicBool>);
impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(stop) = self.0 {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

fn watch(
    mut child: Child,
    stop: &AtomicBool,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Result<ExitStatus> {
    loop {
        if stop.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) {
            kill_wait(&mut child);
            bail!("Чтение исходных кадров остановлено");
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(6)),
            Ok(None) => {
                kill_wait(&mut child);
                bail!("Декодирование исходных кадров превысило 45 секунд");
            }
            Err(error) => {
                kill_wait(&mut child);
                return Err(error).context("Не удалось дождаться FFmpeg");
            }
        }
    }
}

fn kill_wait(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[derive(Clone, Copy)]
struct WireFrame {
    stamp: Stamp,
    checksum: u32,
}

fn read_pictures(
    mut source: impl Read,
    records: mpsc::Receiver<WireFrame>,
    expected: u32,
    cancel: &AtomicBool,
    deadline: Instant,
    visit: &mut impl FnMut(Stamp, &[u8]) -> Result<()>,
) -> Result<u32> {
    let mut pixels = vec![0; FRAME_BYTES];
    let mut count = 0;
    loop {
        check_cancel(cancel)?;
        if read_some(&mut source, &mut pixels[..1])? == 0 {
            break;
        }
        ensure!(count < expected, "FFmpeg вернул лишние исходные кадры");
        source
            .read_exact(&mut pixels[1..])
            .context("FFmpeg вернул неполный серый кадр")?;
        let wire = loop {
            check_cancel(cancel)?;
            ensure!(
                Instant::now() < deadline,
                "Истекло время ожидания метки PTS"
            );
            match records.recv_timeout(Duration::from_millis(8)) {
                Ok(row) => break row,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("Нет исходной метки PTS для кадра {count}")
                }
            }
        };
        ensure!(
            wire.stamp.ordinal == count && adler32_gray(&pixels) == wire.checksum,
            "Серые пиксели не совпали с исходной меткой кадра {count}"
        );
        visit(wire.stamp, &pixels)?;
        count += 1;
    }
    Ok(count)
}

fn read_some(pipe: &mut impl Read, bytes: &mut [u8]) -> io::Result<usize> {
    loop {
        match pipe.read(bytes) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

// libavutil computes Adler-32 with an initial seed of zero. Compare it
// over the same tight 8-bit visible gray plane; no alignment bytes.
fn adler32_gray(pixels: &[u8]) -> u32 {
    let (mut a, mut b) = (0_u32, 0_u32);
    for chunk in pixels.chunks(4096) {
        for &value in chunk {
            a += u32::from(value);
            b += a;
        }
        a %= 65_521;
        b %= 65_521;
    }
    (b << 16) | a
}

struct Ledger {
    header: Header,
    limit: u32,
    source_clock: Option<TimeBase>,
    gray_clock: Option<TimeBase>,
    pending: Option<Stamp>,
    color_seen: bool,
    previous_pts: Option<i64>,
    produced: u32,
}

impl Ledger {
    fn new(header: Header, limit: u32) -> Self {
        Self {
            header,
            limit,
            source_clock: None,
            gray_clock: None,
            pending: None,
            color_seen: false,
            previous_pts: None,
            produced: 0,
        }
    }

    fn line(&mut self, line: &[u8], truncated: bool) -> Result<Option<WireFrame>> {
        let (input, rest) = if let Some(row) = line.strip_prefix(INPUT_MARK) {
            (true, row)
        } else if let Some(row) = line.strip_prefix(GRAY_MARK) {
            (false, row)
        } else {
            return Ok(None);
        };
        let body = rest
            .splitn(2, |&b| b == b']')
            .nth(1)
            .context("Некорректная строка метки исходника")?;
        let body = std::str::from_utf8(body)?.trim_start();
        if let Some(base) = body.strip_prefix("config in time_base: ") {
            let (ratio, _) = base.split_once(',').context("Некорректная шкала FFmpeg")?;
            let tb = parse_ratio(ratio)?;
            let slot = if input {
                &mut self.source_clock
            } else {
                &mut self.gray_clock
            };
            ensure!(
                !truncated && slot.is_none() && tb == self.header.clock,
                "Шкала исходного кадра изменилась или не совпала с видеопотоком"
            );
            *slot = Some(tb);
        } else if body.starts_with("n:") {
            ensure!(!truncated, "Слишком длинная строка метки исходного кадра");
            let tb = (if input {
                self.source_clock
            } else {
                self.gray_clock
            })
            .context("Нет шкалы исходного кадра")?;
            let (ordinal, pts) = frame_numbers(body)?;
            ensure!(
                ordinal == self.produced && ordinal < self.limit,
                "Отсутствующая, лишняя или повторная метка кадра {ordinal}"
            );
            let stamp = Stamp {
                ordinal,
                pts,
                num: tb.numerator(),
                den: tb.denominator(),
            };
            if input {
                ensure!(
                    self.pending.is_none(),
                    "Потеряно пиксельное соответствие исходного кадра"
                );
                // A reordered VFR track can present its last real
                // picture beyond the header's decode-table duration.
                // Only actual presentation ticks bound this prefix;
                // declaring fewer pictures still fails the count check.
                ensure!(
                    pts >= 0 && self.previous_pts.map_or(pts == 0, |p| pts > p),
                    "Исходные метки PTS не идут строго вперёд от нуля"
                );
                ensure!(
                    i128::from(pts) * i128::from(stamp.num) < MAX_SECONDS * i128::from(stamp.den),
                    "Черновик поддерживает только первые 60 секунд исходного видео"
                );
                ensure!(
                    field(body, "fmt:").is_some_and(|v| matches!(v, "yuv420p" | "yuvj420p"))
                        && field(body, "sar:") == Some("1/1")
                        && field(body, "i:") == Some("P")
                        && field(body, "s:").is_some_and(|extent| {
                            extent.split_once('x').is_some_and(|(w, h)| {
                                w.parse::<u32>().ok() == Some(self.header.width)
                                    && h.parse::<u32>().ok() == Some(self.header.height)
                            })
                        }),
                    "Геометрия, кодирование, SAR или прогрессивность исходника изменились"
                );
                self.pending = Some(stamp);
                self.color_seen = false;
            } else {
                ensure!(
                    self.pending == Some(stamp) && self.color_seen,
                    "Серый кадр не соответствует исходным пикселям или времени"
                );
                ensure!(
                    field(body, "fmt:") == Some("gray")
                        && field(body, "s:") == Some("480x270")
                        && field(body, "sar:") == Some("1/1")
                        && field(body, "i:") == Some("P"),
                    "Неподдерживаемая геометрия серого кадра черновика"
                );
                let hex = field(body, "checksum:").context("Нет контрольной суммы серого кадра")?;
                ensure!(
                    hex.len() == 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
                    "Некорректная контрольная сумма серого кадра"
                );
                let checksum = u32::from_str_radix(hex, 16)?;
                ensure!(
                    field(body, "plane_checksum:").is_some_and(|p| p.len() == 10
                        && p.as_bytes()[0] == b'['
                        && p.as_bytes()[9] == b']'
                        && &p[1..9] == hex),
                    "Серая плоскость не совпадает с заявленной контрольной суммой"
                );
                self.previous_pts = Some(pts);
                self.pending = None;
                self.produced += 1;
                return Ok(Some(WireFrame { stamp, checksum }));
            }
        } else if input && body.starts_with("color_range:") {
            ensure!(
                !truncated && self.pending.is_some() && !self.color_seen && sdr_color(body),
                "В исходном кадре изменился профиль SDR или метаданные сигнала"
            );
            self.color_seen = true;
        } else if input && body.starts_with("side data - ") {
            ensure!(
                !truncated
                    && [
                        "side data - H.26[45] User Data Unregistered SEI message:",
                        "side data - GOP timecode:",
                        "side data - S12M timecode:",
                        "side data - A53 Closed Captions:",
                    ]
                    .iter()
                    .any(|prefix| body.starts_with(prefix)),
                "Исходный кадр содержит HDR, матрицу отображения или неподдерживаемые метаданные"
            );
        }
        Ok(None)
    }
}

fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let mut words = text.split_ascii_whitespace();
    while let Some(word) = words.next() {
        if let Some(value) = word.strip_prefix(key) {
            return if value.is_empty() {
                words.next()
            } else {
                Some(value)
            };
        }
    }
    None
}

fn frame_numbers(body: &str) -> Result<(u32, i64)> {
    let ord = field(body, "n:")
        .context("Нет номера исходного кадра")?
        .parse()?;
    let pts = field(body, "pts:")
        .context("Нет целочисленной метки исходного кадра")?
        .parse()?;
    Ok((ord, pts))
}

fn sdr_color(body: &str) -> bool {
    let tag = |key, extra: &[&str]| {
        field(body, key).is_some_and(|value| {
            matches!(value, "unknown" | "unspecified" | "N/A") || extra.contains(&value)
        })
    };
    tag("color_range:", &["tv", "pc"])
        && tag(
            "color_space:",
            &["bt709", "smpte170m", "bt470bg", "smpte240m"],
        )
        && tag(
            "color_primaries:",
            &["bt709", "smpte170m", "bt470bg", "smpte240m"],
        )
        && tag(
            "color_trc:",
            &[
                "bt709",
                "smpte170m",
                "smpte240m",
                "gamma22",
                "gamma28",
                "iec61966-2-1",
            ],
        )
}

fn read_log(
    mut stderr: impl Read,
    header: Header,
    expected: u32,
    sender: mpsc::Sender<WireFrame>,
) -> Result<(u32, Vec<u8>)> {
    let mut ledger = Ledger::new(header, expected);
    let mut diagnostic = Vec::with_capacity(DIAGNOSTIC_BYTES);
    let mut page = [0_u8; 2048];
    let mut line = Vec::with_capacity(LINE_BYTES);
    let mut truncated = false;
    let mut consumed = 0;
    loop {
        let n = read_some(&mut stderr, &mut page)?;
        if n == 0 {
            break;
        }
        consumed += n;
        ensure!(
            consumed <= STD_ERR_BUDGET,
            "FFmpeg превысил лимит диагностики кадров"
        );
        for block in page[..n].split_inclusive(|&b| b == b'\n') {
            let piece = block.strip_suffix(b"\n").unwrap_or(block);
            let take = piece.len().min(LINE_BYTES - line.len());
            line.extend_from_slice(&piece[..take]);
            truncated |= take != piece.len();
            if piece.len() == block.len() {
                continue;
            }
            if let Some(record) = ledger.line(&line, truncated)? {
                // Receiver can disappear after a rejected visitor; the
                // watchdog kills the producer, and no new result is sent.
                let _ = sender.send(record);
            }
            if !line.starts_with(INPUT_MARK) && !line.starts_with(GRAY_MARK) {
                let take = line.len().min(DIAGNOSTIC_BYTES - diagnostic.len());
                diagnostic.extend_from_slice(&line[..take]);
                if diagnostic.len() < DIAGNOSTIC_BYTES {
                    diagnostic.push(b'\n');
                }
            }
            line.clear();
            truncated = false;
        }
    }
    ensure!(
        !line.starts_with(INPUT_MARK) && !line.starts_with(GRAY_MARK) && ledger.pending.is_none(),
        "Неполная последняя метка исходного кадра"
    );
    Ok((ledger.produced, diagnostic))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn exact_original_cfr_fractional_and_vfr_pixels_are_paired_with_native_pts() -> Result<()> {
        let tools = MediaTools::discover()?;
        let root = tempfile::tempdir()?;
        let cancel = AtomicBool::new(false);
        for (name, rate, scale, pts) in [
            ("cfr", "24", 24000_u32, None),
            ("fractional", "30000/1001", 30000, None),
            (
                "vfr",
                "24",
                24000,
                Some("settb=expr=1/24000,setpts='N*1000+floor(N/3)*500'"),
            ),
        ] {
            let path = root.path().join(format!("{name}.mp4"));
            encode(&tools, &path, rate, scale, pts)?;
            let media = tools.probe(&path)?;
            let wanted = SourceWitness::capture(&media)?;
            let proof = command(tools.ffprobe())
                .args([
                    "-hide_banner",
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_frames",
                    "-show_entries",
                    "frame=pts,best_effort_timestamp:stream=time_base",
                    "-of",
                    "json",
                    "-i",
                ])
                .arg(&path)
                .output()?;
            ensure!(proof.status.success(), "Independent FFprobe failed");
            let data: Value = serde_json::from_slice(&proof.stdout)?;
            let base = parse_ratio(data["streams"][0]["time_base"].as_str().unwrap())?;
            let physical: Vec<_> = data["frames"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| {
                    let pts = row["pts"].as_i64().unwrap();
                    assert_eq!(row["best_effort_timestamp"].as_i64(), Some(pts));
                    pts
                })
                .collect();
            assert_eq!(physical.len(), 23);
            if name == "vfr" {
                assert!(
                    physical.windows(3).any(|p| p[1] - p[0] != p[2] - p[1]),
                    "{physical:?}"
                );
            } else {
                let step = if name == "fractional" { 1001 } else { 1000 };
                assert_eq!(physical, (0..23).map(|i| i * step).collect::<Vec<_>>());
            }
            // Independent sequential raw decode, not the timestamp filter
            // or reader used in the production scan.
            let expected = command(tools.ffmpeg())
                .args(["-hide_banner", "-nostdin", "-v", "error", "-i"])
                .arg(&path)
                .args([
                    "-map",
                    "0:v:0",
                    "-vf",
                    "scale=480:270:flags=bilinear,format=gray",
                    "-fps_mode",
                    "passthrough",
                    "-pix_fmt",
                    "gray",
                    "-c:v",
                    "rawvideo",
                    "-threads:v",
                    "1",
                    "-f",
                    "rawvideo",
                    "pipe:1",
                ])
                .output()?;
            ensure!(expected.status.success(), "Independent pixel decode failed");
            assert_eq!(expected.stdout.len(), 23 * FRAME_BYTES);
            let mut observed = Vec::new();
            let count = scan_frames(&tools, &media, 71, &cancel, |stamp, gray| {
                let at = stamp.ordinal as usize;
                assert_eq!(observed.len(), at);
                assert_eq!(
                    gray,
                    &expected.stdout[at * FRAME_BYTES..(at + 1) * FRAME_BYTES],
                    "{name} ordinal {at}"
                );
                assert_eq!(
                    (stamp.pts, stamp.num, stamp.den),
                    (physical[at], base.numerator(), base.denominator())
                );
                observed.push(stamp);
                Ok(())
            })?;
            assert_eq!(count, 23);
            assert_eq!(observed.len(), 23);
            for j in [0_u32, 3, 22] {
                let frame = inspect_frame(&tools, &media, j, &cancel)?;
                assert_eq!(frame.stamp, observed[j as usize]);
                assert_eq!(
                    frame.gray,
                    &expected.stdout[j as usize * FRAME_BYTES..(j as usize + 1) * FRAME_BYTES]
                );
            }
            assert!(inspect_frame(&tools, &media, 23, &cancel).is_err());
            let mut visits = 0;
            let refused = scan_frames(&tools, &media, 23, &cancel, |_, _| {
                visits += 1;
                bail!("test visitor stopped")
            })
            .unwrap_err();
            assert_eq!(visits, 1);
            assert_eq!(refused.to_string(), "test visitor stopped");
            assert!(inspect_frame(&tools, &media, 0, &AtomicBool::new(true)).is_err());
            wanted.revalidate(&media)?;
            fs::write(&path, b"replaced verified MP4")?;
            assert!(wanted.revalidate(&media).is_err());
            assert!(inspect_frame(&tools, &media, 0, &cancel).is_err());
        }
        Ok(())
    }

    fn encode(
        tools: &MediaTools,
        path: &Path,
        rate: &str,
        scale: u32,
        pts: Option<&str>,
    ) -> Result<()> {
        let mut ffmpeg = command(tools.ffmpeg());
        ffmpeg.args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=s=96x54:r={rate}"),
        ]);
        if let Some(graph) = pts {
            ffmpeg.args(["-vf", graph]);
        }
        let result = ffmpeg
            .args([
                "-frames:v",
                "23",
                "-fps_mode",
                "passthrough",
                "-enc_time_base",
                "filter",
                "-c:v",
                "libx264",
                "-preset",
                "fast",
                "-threads:v",
                "1",
                "-pix_fmt",
                "yuv420p",
                "-x264-params",
                "bframes=2:scenecut=0",
                "-video_track_timescale",
                &scale.to_string(),
                "-movflags",
                "+faststart",
            ])
            .arg(path)
            .output()?;
        ensure!(
            result.status.success(),
            "Source fixture encode failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(())
    }

    #[test]
    fn stream_protocol_refuses_timestamp_drift_repeated_pts_and_wrong_pixels() {
        let header = Header {
            video: 0,
            width: 96,
            height: 54,
            clock: TimeBase::new(1, 24000).unwrap(),
            frames: 3,
        };
        let native = [8_u8; FRAME_BYTES];
        let checksum = adler32_gray(&native);
        let announce = |gray: bool, text: &str| {
            format!(
                "[showinfo@kadrs_{} @ 0x300] {text}\n",
                if gray { "gray" } else { "input" }
            )
        };
        let hello = format!(
            "{}{}",
            announce(false, "config in time_base: 1/24000, frame_rate: 24/1"),
            announce(true, "config in time_base: 1/24000, frame_rate: 24/1")
        );
        let frame = |i, p, g| {
            format!("{}{}{}",
                announce(false,&format!("n: {i} pts: {p} pts_time:99 fmt:yuv420p sar:1/1 s:96x54 i:P")),
                announce(false,"color_range:tv color_space:bt709 color_primaries:bt709 color_trc:bt709"),
                announce(true,&format!("n: {i} pts: {g} pts_time:99 fmt:gray sar:1/1 s:480x270 i:P checksum:{checksum:08X} plane_checksum:[{checksum:08X}]")))
        };
        let open = |wire: &str| {
            let (sender, receiver) = mpsc::channel();
            (read_log(wire.as_bytes(), header, 2, sender), receiver)
        };
        let accepted = format!("{hello}{}{}", frame(0, 0, 0), frame(1, 1000, 1000));
        let (ledger, rows) = open(&accepted);
        assert_eq!(ledger.unwrap().0, 2);
        let mut once = Vec::from(native);
        once.extend_from_slice(&native);
        let deadline = Instant::now() + Duration::from_secs(2);
        let cancel = AtomicBool::new(false);
        assert_eq!(
            read_pictures(once.as_slice(), rows, 2, &cancel, deadline, &mut |_, _| Ok(
                ()
            ))
            .unwrap(),
            2
        );
        let (_, rows) = open(&accepted);
        once[17] = 9;
        assert!(
            read_pictures(once.as_slice(), rows, 2, &cancel, deadline, &mut |_, _| Ok(
                ()
            ))
            .is_err()
        );
        let (_, rows) = open(&accepted);
        assert!(read_pictures(
            &native[..FRAME_BYTES - 1],
            rows,
            2,
            &cancel,
            deadline,
            &mut |_, _| Ok(())
        )
        .is_err());
        for dirty in [
            format!("{hello}{}", frame(0, 0, 1)),
            format!("{hello}{}{}", frame(0, 0, 0), frame(1, 0, 0)),
            format!("{hello}{}{}", frame(0, 0, 0), frame(2, 1000, 1000)),
            format!("{hello}{}{hello}", frame(0, 0, 0)),
            accepted.replace("i:P", "i:T"),
            accepted.replace("color_trc:bt709", "color_trc:smpte2084"),
            accepted.replace("plane_checksum:[", "bad:["),
        ] {
            assert!(open(&dirty).0.is_err(), "{dirty}");
        }
    }

    #[test]
    fn header_checks_absolute_stream_native_scope_and_geometry() {
        let header = serde_json::json!({
            "format":{"format_name":"mov,mp4,m4a","tags":{"major_brand":"isom"}},
            "streams":[
                {"index":0,"codec_type":"audio"},
                {"index":3,"codec_type":"video","codec_name":"h264","pix_fmt":"yuv420p",
                 "field_order":"progressive","sample_aspect_ratio":"1:1","start_pts":0,"start_time":"0.000000",
                 "width":1920,"height":1080,"time_base":"1/30000","nb_frames":"4200","duration_ts":4204200}
            ]
        });
        assert_eq!(parse_header(&header, 3).unwrap().frames, 4200);
        assert!(parse_header(&header, 0).is_err());
        for (key, value) in [
            ("nb_frames", serde_json::json!(null)),
            ("width", serde_json::json!(1921)),
            ("height", serde_json::json!(1081)),
            ("start_pts", serde_json::json!(1)),
            ("sample_aspect_ratio", serde_json::json!("15:16")),
            (
                "side_data_list",
                serde_json::json!([{"side_data_type":"Display Matrix","rotation":90}]),
            ),
        ] {
            let mut bad = header.clone();
            bad["streams"][1][key] = value;
            assert!(parse_header(&bad, 3).is_err(), "{key}");
        }
    }
}
