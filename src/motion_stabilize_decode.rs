//! Full native-cadence luma stream for stabilization only.
//! Pair the selected input's separately authenticated exact rational clock
//! with FFmpeg's same-process presentation ordinals and actual gray bytes.

use crate::{
    foundation::clock::TimeBase,
    media::{command, MediaTools},
    precision_probe::MAX_SOURCE_PIXELS,
};
use anyhow::{bail, ensure, Context, Result};
use std::{
    io::Read,
    path::Path,
    process::{Child, ExitStatus, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(75);
const LOG_BYTES: usize = 512 * 1024;
const MAX_FRAMES: usize = 360;
const SHOWINFO: &str = "[showinfo@kadrs_stabilize @ ";

#[derive(Clone, Copy)]
pub(crate) struct Raster {
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl Raster {
    pub(crate) fn contain(w: u32, h: u32) -> Result<Self> {
        ensure!(
            (80..=1280).contains(&w) && (80..=1280).contains(&h) && w % 2 == 0 && h % 2 == 0,
            "Неподдерживаемый растр исходника стабилизации"
        );
        // Nearest even contained rectangle on the 320×180 analysis box.
        // No upscale; account for the two actual pixel ratios when converting
        // the analysis estimate back to original pixels.
        let even = |num: u32, den: u32| ((num + den) / (2 * den)) * 2;
        let (width, height) = if w <= 320 && h <= 180 {
            (w, h)
        } else if w * 180 >= h * 320 {
            (320, even(h * 320, w))
        } else {
            (even(w * 180, h), 180)
        };
        ensure!(
            (64..=320).contains(&width) && (64..=180).contains(&height),
            "После пропорционального уменьшения нужно не менее 64 пикселей по обеим осям анализа стабилизации"
        );
        Ok(Self { width, height })
    }

    fn bytes(self) -> usize {
        self.width as usize * self.height as usize
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Source<'a> {
    pub(crate) path: &'a Path,
    pub(crate) stream: u32,
    pub(crate) fps: u32,
    pub(crate) frames: usize,
    pub(crate) step_ticks: u64,
    pub(crate) time_base: TimeBase,
}

pub(crate) fn scan(
    tools: &MediaTools,
    source: Source<'_>,
    raster: Raster,
    cancel: &AtomicBool,
    mut visit: impl FnMut(usize, &[u8], &[u8], &AtomicBool) -> Result<()>,
) -> Result<()> {
    check_cancel(cancel)?;
    ensure!(
        (1..=MAX_FRAMES).contains(&source.frames)
            && matches!(source.fps, 24 | 60 | 120)
            && u128::from(source.step_ticks)
                * u128::from(source.fps)
                * u128::from(source.time_base.numerator())
                == u128::from(source.time_base.denominator())
            && (64..=320).contains(&raster.width)
            && (64..=180).contains(&raster.height),
        "Неверные границы нативного чтения стабилизации"
    );
    let (w, h) = (raster.width, raster.height);
    let mut ffmpeg = command(tools.ffmpeg());
    ffmpeg
        .env_remove("AV_LOG_FORCE_COLOR")
        .env("AV_LOG_FORCE_NOCOLOR", "1")
        .args([
            "-nostdin", "-hide_banner", "-nostats", "-v", "info", "-xerror",
            "-filter_threads", "1", "-threads", "1", "-copyts", "-noautorotate",
            "-protocol_whitelist", "file", "-format_whitelist", "mov", "-enable_drefs", "0",
            "-use_absolute_path", "0", "-ignore_editlist", "0", "-advanced_editlist", "1",
            "-max_alloc", "67108864", "-max_pixels", &MAX_SOURCE_PIXELS.to_string(),
            "-max_streams", "32", "-err_detect", "explode", "-i",
        ])
        .arg(source.path)
        .args([
            "-map", &format!("0:{}", source.stream), "-an", "-sn", "-dn",
            "-vf",
            &format!("scale=w={w}:h={h}:flags=area:in_range=tv:out_range=tv,format=yuv420p,setsar=1,extractplanes=y,showinfo@kadrs_stabilize=checksum=1"),
            "-noautoscale", "-frames:v", &(source.frames + 1).to_string(),
            "-fps_mode", "passthrough", "-enc_time_base", "filter", "-c:v", "rawvideo",
            "-threads:v", "1", "-pix_fmt", "gray", "-f", "rawvideo", "pipe:1",
        ]);

    let mut child = ffmpeg
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Не удалось запустить FFmpeg для стабилизации")?;
    let (Some(mut stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        kill_wait(&mut child);
        bail!("Нет потоков пикселей и меток FFmpeg для стабилизации");
    };
    let deadline = Instant::now() + LIMIT;
    let stop = AtomicBool::new(false);
    let done = AtomicBool::new(false);

    let (code, images, diagnostics) = thread::scope(|scope| {
        let (stop, done) = (&stop, &done);
        let watch = scope.spawn(move || watch(child, stop, done, cancel, deadline));
        let logs = scope.spawn(move || {
            let result = read_log(stderr);
            if result.is_err() {
                stop.store(true, Ordering::Relaxed);
            }
            result
        });
        let mut state = SignalOnExit {
            stop,
            done,
            ok: false,
        };
        let images = (|| -> Result<Vec<u32>> {
            let mut first = vec![0_u8; raster.bytes()];
            let mut current = vec![0_u8; raster.bytes()];
            let mut checksums = Vec::with_capacity(source.frames);
            for n in 0..source.frames {
                ensure!(
                    !stop.load(Ordering::Relaxed),
                    "Чтение кадров стабилизации остановлено"
                );
                let out = if n == 0 { &mut first } else { &mut current };
                stdout
                    .read_exact(out)
                    .with_context(|| format!("Нет полного физического кадра стабилизации №{n}"))?;
                checksums.push(adler_gray(out));
                if n != 0 {
                    visit(n, &first, &current, stop)?;
                }
            }
            let mut extra = [0];
            ensure!(
                stdout.read(&mut extra)? == 0,
                "FFmpeg вывел лишний физический кадр стабилизации"
            );
            Ok(checksums)
        })();
        drop(stdout); // Stop blocked writer on a failed or rejected frame.
        state.ok = images.is_ok();
        drop(state);
        (watch.join(), images, logs.join())
    });
    check_cancel(cancel)?;
    ensure!(
        Instant::now() < deadline,
        "Чтение и измерение кадров стабилизации превысило 75 секунд"
    );
    let report = diagnostics.map_err(|_| anyhow::anyhow!("Поток журнала FFmpeg прерван"))??;
    let code = code.map_err(|_| anyhow::anyhow!("Наблюдение процесса FFmpeg прервано"))?;
    let checksums = images?;
    let code = code?;
    if !code.success() {
        let tail = &report[report.len().saturating_sub(1_200)..];
        bail!(
            "FFmpeg не смог читать оригинал для стабилизации ({code}): {}",
            String::from_utf8_lossy(tail).trim()
        );
    }
    verify_log(&report, source, raster, &checksums)
}

struct SignalOnExit<'a> {
    stop: &'a AtomicBool,
    done: &'a AtomicBool,
    ok: bool,
}
impl Drop for SignalOnExit<'_> {
    fn drop(&mut self) {
        if !self.ok {
            self.stop.store(true, Ordering::Relaxed);
        }
        self.done.store(true, Ordering::Relaxed);
    }
}

fn watch(
    mut child: Child,
    stop: &AtomicBool,
    done: &AtomicBool,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Result<ExitStatus> {
    let mut status = None;
    loop {
        if stop.load(Ordering::Relaxed)
            || cancel.load(Ordering::Relaxed)
            || Instant::now() >= deadline
        {
            stop.store(true, Ordering::Relaxed);
            kill_wait(&mut child);
            bail!("Чтение кадров стабилизации остановлено");
        }
        if status.is_none() {
            status = match child.try_wait() {
                Ok(status) => status,
                Err(error) => {
                    stop.store(true, Ordering::Relaxed);
                    kill_wait(&mut child);
                    return Err(error).context("Не удалось дождаться FFmpeg стабилизации");
                }
            };
        }
        // Keep watching after FFmpeg exits: the final anchored fit may
        // still be in progress with its last buffered frame.
        if done.load(Ordering::Relaxed) {
            if let Some(status) = status {
                return Ok(status);
            }
        }
        thread::sleep(Duration::from_millis(6));
    }
}

fn kill_wait(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !cancel.load(Ordering::Relaxed),
        "Анализ стабилизации отменён"
    );
    Ok(())
}

fn read_log(input: impl Read) -> Result<Vec<u8>> {
    let mut log = Vec::new();
    input.take(LOG_BYTES as u64 + 1).read_to_end(&mut log)?;
    ensure!(
        log.len() <= LOG_BYTES,
        "Журнал FFmpeg стабилизации превысил допустимый размер"
    );
    Ok(log)
}

fn adler_gray(bytes: &[u8]) -> u32 {
    // FFmpeg showinfo uses initial accumulator zero; chunked modulo keeps
    // both unreduced accumulators below the u32 bound.
    let (mut a, mut b) = (0_u32, 0_u32);
    for chunk in bytes.chunks(4096) {
        for &v in chunk {
            a += u32::from(v);
            b += a;
        }
        a %= 65_521;
        b %= 65_521;
    }
    (b << 16) | a
}

fn verify_log(report: &[u8], source: Source<'_>, raster: Raster, checksums: &[u32]) -> Result<()> {
    let extent = format!("{}x{}", raster.width, raster.height);
    let mut time_base = None;
    let mut rows = 0;
    for line in report.split(|&v| v == b'\n') {
        let Some(row) = line.strip_prefix(SHOWINFO.as_bytes()) else {
            continue;
        };
        let row = std::str::from_utf8(row)?
            .split_once("] ")
            .context("Повреждена строка журнала времени стабилизации")?
            .1
            .trim_start();
        if let Some(clock) = row.strip_prefix("config in time_base: ") {
            let (n, d) = clock
                .split_once(',')
                .context("Нет числа шкалы FFmpeg")?
                .0
                .split_once('/')
                .context("Нет знаменателя шкалы FFmpeg")?;
            let tb = TimeBase::new(n.parse()?, d.parse()?)?;
            ensure!(
                rows == 0 && time_base.replace(tb).is_none() && tb == source.time_base,
                "FFmpeg изменил рациональную шкалу исходника стабилизации"
            );
        } else if row.starts_with("n:") {
            let field = |key| -> Result<_> {
                let mut words = row.split_ascii_whitespace();
                while let Some(word) = words.next() {
                    if let Some(value) = word.strip_prefix(key) {
                        return if value.is_empty() {
                            words.next().context("Нет значения в строке FFmpeg")
                        } else {
                            Ok(value)
                        };
                    }
                }
                bail!("Нет обязательного поля {key} исходного кадра");
            };
            let n: usize = field("n:")?.parse()?;
            let pts: i64 = field("pts:")?.parse()?;
            ensure!(
                time_base == Some(source.time_base)
                    && n == rows
                    && n < checksums.len()
                    && i128::from(pts) == i128::from(source.step_ticks) * (n as i128),
                "Реальный PTS кадра №{n} стабилизации расходится с подтверждённым CFR: {pts}"
            );
            ensure!(
                field("fmt:")? == "gray"
                    && field("sar:")? == "1/1"
                    && field("s:")? == extent
                    && field("i:")? == "P",
                "Изменился формат или размер анализа в кадре №{n}"
            );
            let hex = field("checksum:")?;
            ensure!(
                hex.len() == 8 && u32::from_str_radix(hex, 16)? == checksums[n],
                "Декодированные пиксели не совпали с меткой времени кадра №{n}"
            );
            rows += 1;
        }
    }
    ensure!(
        rows == source.frames && rows == checksums.len(),
        "Не получена каждая физическая метка кадра стабилизации: {rows} из {}",
        source.frames
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_analysis_raster_preserves_portrait_and_landscape_axes() -> Result<()> {
        for (src, want) in [
            ((96, 80), (96, 80)),
            ((1280, 720), (320, 180)),
            ((720, 1280), (102, 180)),
            ((640, 480), (240, 180)),
        ] {
            let r = Raster::contain(src.0, src.1)?;
            assert_eq!((r.width, r.height), want);
        }
        assert!(Raster::contain(80, 1280).is_err());
        assert!(Raster::contain(81, 80).is_err());
        Ok(())
    }

    #[test]
    fn physical_clock_ledger_refuses_a_gap_duplicate_excess_or_different_luma() -> Result<()> {
        let s = Source {
            path: Path::new("not-opened.mp4"),
            stream: 0,
            fps: 24,
            frames: 2,
            step_ticks: 5000,
            time_base: TimeBase::new(1, 120000)?,
        };
        let raster = Raster::contain(96, 80)?;
        let luma = [adler_gray(&[17; 6]), adler_gray(&[99; 6])];
        let rows = |next_n, next_pts, last_checksum| {
            format!(
                "{SHOWINFO}0x1] config in time_base: 1/120000, frame_rate: 24/1\n\
                 {SHOWINFO}0x1] n: 0 pts: 0 fmt:gray sar:1/1 s:96x80 i:P checksum:{:08X}\n\
                 {SHOWINFO}0x1] n: {next_n} pts: {next_pts} fmt:gray sar:1/1 s:96x80 i:P checksum:{last_checksum:08X}\n",
                luma[0]
            )
        };
        let ok = rows(1, 5000, luma[1]);
        verify_log(ok.as_bytes(), s, raster, &luma)?;
        for bad in [
            rows(1, 5001, luma[1]),
            rows(0, 5000, luma[1]),
            rows(1, 5000, luma[0]),
            format!("{ok}{SHOWINFO}0x1] n: 2 pts: 10000\n"),
            ok.replace("1/120000,", "1/90000,"),
        ] {
            assert!(
                verify_log(bad.as_bytes(), s, raster, &luma).is_err(),
                "{bad}"
            );
        }
        Ok(())
    }
}
