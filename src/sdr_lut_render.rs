//! Proof-bound single-raster RGB8 LUT prepass. No general color-management,
//! project timing changes or source audio. Contents of the one private
//! FFV1 intermediate are generated, never an authored path or command.

use crate::{
    foundation::clock::{FrameRate, TimeBase},
    media::{command, MediaTools, SDR_LUT_TO_RGB24},
    model::Clip,
    native_v1::NativeSpan,
    precision_probe::{authenticate_sdr_lut, VerifiedCfrSource},
    sdr_lut::{CubeLut, Trilinear},
};
use anyhow::{ensure, Context, Result};
use std::{
    collections::VecDeque,
    fs,
    io::{self, Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

pub(super) const SPOOL_NAME: &str = "v1-sdr-lut.mkv";
const MAX_SPOOL_BYTES: u64 = 5 * 1024 * 1024 * 1024 / 4; // 1.25 GiB
const MAX_PIXEL_FRAMES: u64 = 200_000_000;
const MAX_CLIP_MS: u64 = 12_000;
const IO_TIMEOUT: Duration = Duration::from_secs(150);
const STDERR_BYTES: usize = 16 * 1024;

pub(super) struct Plan {
    proof: VerifiedCfrSource,
    pub id: u64,
    fps: u32,
    width: u32,
    height: u32,
    seek_second: u64,
    start_tick: u64,
    end_tick: u64,
    time_base: TimeBase,
    pub frames: u64,
}

impl Plan {
    pub(super) fn inspect(
        tools: &MediaTools,
        clip: &Clip,
        fps: u32,
        program_frames: u64,
        native: Option<NativeSpan>,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        canceled(cancel)?;
        ensure!(
            matches!(fps, 24 | 60 | 120),
            "SDR LUT требует V1 CFR 24/60/120"
        );
        let (first, end) = match native {
            Some(window) => {
                ensure!(
                    window.id == clip.id
                        && window.end.checked_sub(window.start) == Some(program_frames)
                        && (1..=MAX_CLIP_MS / 1_000 * u64::from(fps)).contains(&program_frames),
                    "SDR LUT: неверный точный интервал Native V1; не больше 12 секунд"
                );
                // NativeV1 owns both half-open bounds. The serializable
                // millisecond source trim is only a compatibility shadow.
                (window.source_in, window.source_out)
            }
            None => {
                ensure!(
                    (1..=MAX_CLIP_MS).contains(&clip.duration_ms()),
                    "SDR LUT требует клип не длиннее 12 секунд"
                );
                (
                    exact_ordinal(clip.in_ms, fps)?,
                    exact_ordinal(clip.out_ms, fps)?,
                )
            }
        };
        let count = end
            .checked_sub(first)
            .context("SDR LUT: обратный интервал")?;
        ensure!(
            count > 0 && count == program_frames,
            "SDR LUT: фактический интервал Program не совпадает с точной длиной исходного клипа"
        );

        let proof = authenticate_sdr_lut(tools, &clip.media, FrameRate::new(fps, 1)?, cancel)?;
        let (origin_frames, ticks, time_base) = proof
            .decoded_timing()
            .context("SDR LUT: отсутствует подтверждённая шкала исходника")?;
        ensure!(
            end <= origin_frames,
            "SDR LUT: конец клипа находится за последним доказанным кадром исходника"
        );
        let (width, height) = proof
            .decoded_raster()
            .context("SDR LUT: отсутствует растр")?;
        let seek_second = first / u64::from(fps);
        let start_tick = first
            .checked_mul(ticks)
            .context("SDR LUT: переполнение исходного PTS")?;
        let end_tick = end
            .checked_mul(ticks)
            .context("SDR LUT: переполнение исходного PTS")?;
        // Include the logical whole-second seek prefix in the LUT raster
        // budget. Codec GOP look-back and the full-source proof are
        // separate, subject to the source cap and subprocess deadlines.
        let preroll = first % u64::from(fps);
        ensure!(
            within_budget(width, height, count + preroll),
            "SDR LUT: превышены 200 млн обрабатываемых пиксель-кадров; укоротите LUT-фрагмент или используйте меньший исходник"
        );
        proof.revalidate_media(&clip.media)?;
        canceled(cancel)?;
        Ok(Self {
            proof,
            id: clip.id,
            fps,
            width,
            height,
            seek_second,
            start_tick,
            end_tick,
            time_base,
            frames: count,
        })
    }

    pub(super) fn streams(&self) -> (u32, Option<u32>) {
        self.proof.streams()
    }

    pub(super) fn source_proof(&self) -> &VerifiedCfrSource {
        &self.proof
    }

    pub(super) fn revalidate(&self, cancel: &AtomicBool) -> Result<()> {
        canceled(cancel)?;
        self.proof
            .revalidate()
            .context("Исходник SDR LUT изменился после проверки")
    }

    pub(super) fn stage(
        &self,
        tools: &MediaTools,
        cube: &CubeLut,
        strength: u8,
        workspace: &Path,
        cancel: &AtomicBool,
        progress: impl FnMut(u64),
    ) -> Result<()> {
        self.revalidate(cancel)?;
        let lut = Trilinear::new(cube, strength)?;
        let output = workspace.join(SPOOL_NAME);
        let mut decoder = self.decoder(tools);
        let mut encoder = command(tools.ffmpeg());
        encoder.current_dir(workspace).args([
            "-hide_banner",
            "-v",
            "error",
            "-xerror",
            "-nostdin",
            "-n",
            "-progress",
            "pipe:1",
            "-nostats",
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgb24",
            "-video_size",
            &format!("{}x{}", self.width, self.height),
            "-framerate",
            &self.fps.to_string(),
            "-i",
            "pipe:0",
            "-map",
            "0:v:0",
            "-an",
            "-sn",
            "-dn",
            "-filter_threads",
            "1",
            "-vf",
            "format=bgr0",
            "-pix_fmt",
            "bgr0",
            "-c:v",
            "ffv1",
            "-level",
            "3",
            "-g",
            "1",
            "-threads:v",
            "1",
            "-color_range",
            "pc",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-fs",
            &MAX_SPOOL_BYTES.to_string(),
            "-f",
            "matroska",
            SPOOL_NAME,
        ]);
        stream_rgb(
            &mut decoder,
            &mut encoder,
            Job {
                bytes: self.width as usize * self.height as usize * 3,
                frames: self.frames,
                output: &output,
                limit: MAX_SPOOL_BYTES,
            },
            cancel,
            |pixels| lut.apply_rgb24(pixels),
            progress,
        )?;
        self.revalidate(cancel)?;
        Ok(())
    }

    fn decoder(&self, tools: &MediaTools) -> Command {
        let mut c = command(tools.ffmpeg());
        c.args([
            "-hide_banner",
            "-v",
            "error",
            "-nostdin",
            "-xerror",
            "-copyts",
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
            "-max_alloc",
            "67108864",
            // Coded H.264 raster can reach 1088 while the visible height
            // still must be explicitly proved ≤1080.
            "-max_pixels",
            "2088960",
            "-max_streams",
            "32",
            "-threads",
            "1",
            "-filter_threads",
            "1",
            "-err_detect",
            "explode",
            "-accurate_seek",
            "-noautorotate",
            "-ss",
            &self.seek_second.to_string(),
            "-i",
        ])
        .arg(self.proof.path())
        .args([
            "-map",
            &format!("0:{}", self.streams().0),
            "-an",
            "-sn",
            "-dn",
            "-vf",
            &format!(
                "settb=expr={}/{},trim=start_pts={}:end_pts={},{}",
                self.time_base.numerator(),
                self.time_base.denominator(),
                self.start_tick,
                self.end_tick,
                SDR_LUT_TO_RGB24,
            ),
            "-frames:v",
            &self.frames.to_string(),
            "-fps_mode",
            "passthrough",
            "-threads:v",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
        c
    }
}

fn exact_ordinal(ms: u64, fps: u32) -> Result<u64> {
    let numerator = u128::from(ms) * u128::from(fps);
    ensure!(
        numerator % 1_000 == 0,
        "Граница SDR LUT не лежит на точном кадровом такте"
    );
    Ok(u64::try_from(numerator / 1_000)?)
}

fn within_budget(w: u32, h: u32, frames: u64) -> bool {
    (2..=1920).contains(&w)
        && (2..=1080).contains(&h)
        && frames > 0
        && u128::from(w) * u128::from(h) * u128::from(frames) <= u128::from(MAX_PIXEL_FRAMES)
}

fn canceled(token: &AtomicBool) -> Result<()> {
    ensure!(!token.load(Ordering::Relaxed), "Рендер SDR LUT отменён");
    Ok(())
}

struct ChildGuard(Child);

impl ChildGuard {
    fn stop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            self.stop();
        }
    }
}

struct Job<'a> {
    bytes: usize,
    frames: u64,
    output: &'a Path,
    limit: u64,
}

/// All file names/processes are internally supplied. The pump owns exactly
/// one RGB frame, the supervisor kills either blocked child on failure,
/// bounded diagnostics never compete with pixel buffers, and a checked EOF
/// and completed encoder frame count are both required before admitting the
/// intermediate.
fn stream_rgb(
    decoder: &mut Command,
    encoder: &mut Command,
    job: Job<'_>,
    cancel: &AtomicBool,
    transform: impl Fn(&mut [u8]) -> Result<()> + Send,
    mut progress: impl FnMut(u64),
) -> Result<()> {
    canceled(cancel)?;
    ensure!(
        job.bytes > 0 && job.frames > 0 && job.limit > 0,
        "Некорректная работа SDR LUT"
    );
    ensure!(
        matches!(fs::symlink_metadata(job.output), Err(e) if e.kind() == io::ErrorKind::NotFound),
        "Временный файл SDR LUT уже существует"
    );
    let completed = AtomicU64::new(0);
    let deadline = Instant::now() + IO_TIMEOUT;

    thread::scope(|scope| {
        let mut decoder = ChildGuard(
            decoder
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("Не удалось запустить декодер SDR LUT")?,
        );
        let mut encoder = ChildGuard(
            encoder
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("Не удалось запустить FFV1 для SDR LUT")?,
        );
        let mut input = decoder.0.stdout.take().context("Нет потока RGB24")?;
        let mut output = encoder.0.stdin.take().context("Нет входа FFV1")?;
        let decoded_error = decoder
            .0
            .stderr
            .take()
            .context("Нет журнала декодера SDR LUT")?;
        let encoded_error = encoder
            .0
            .stderr
            .take()
            .context("Нет журнала FFV1 SDR LUT")?;
        let encoder_progress = encoder
            .0
            .stdout
            .take()
            .context("Нет счётчика кадров SDR LUT")?;
        let decode_log =
            thread::Builder::new().spawn_scoped(scope, move || log_tail(decoded_error))?;
        let encode_log =
            thread::Builder::new().spawn_scoped(scope, move || log_tail(encoded_error))?;
        let encode_count =
            thread::Builder::new().spawn_scoped(scope, move || count_frames(encoder_progress))?;

        let published = &completed;
        let pump = thread::Builder::new().spawn_scoped(scope, move || -> Result<()> {
            let mut frame = vec![0u8; job.bytes];
            for i in 0..job.frames {
                canceled(cancel)?;
                input.read_exact(&mut frame).with_context(|| {
                    format!(
                        "Не прочитан исходный RGB24 кадр {} из {}",
                        i + 1,
                        job.frames
                    )
                })?;
                transform(&mut frame)?;
                output
                    .write_all(&frame)
                    .context("Не загружен RGB24 кадр в FFV1")?;
                published.store(i + 1, Ordering::Release);
            }
            drop(output); // close stdin before waiting for the Matroska index
            ensure!(
                input.read(&mut [0u8])? == 0,
                "Декодер SDR LUT вернул лишний кадр"
            );
            Ok(())
        })?;

        let waited = (|| -> Result<()> {
            let mut reported = 0;
            loop {
                canceled(cancel)?;
                ensure!(
                    Instant::now() < deadline,
                    "Превышено время подготовки SDR LUT"
                );
                match fs::symlink_metadata(job.output) {
                    Ok(info) => ensure!(
                        info.is_file() && info.len() <= job.limit,
                        "Временный SDR LUT превысил 1.25 ГиБ или не является обычным файлом"
                    ),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e).context("Не удалось проверить временный SDR LUT"),
                }
                let d = decoder.0.try_wait()?;
                let e = encoder.0.try_wait()?;
                ensure!(
                    d.is_none_or(|status| status.success()),
                    "Сбой декодера SDR LUT: {d:?}"
                );
                ensure!(
                    e.is_none_or(|status| status.success()),
                    "Сбой FFV1 SDR LUT: {e:?}"
                );
                let count = completed.load(Ordering::Acquire);
                if count > reported {
                    reported = count;
                    progress(count);
                }
                if d.is_some() && e.is_some() && pump.is_finished() {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(16));
            }
        })();
        if waited.is_err() {
            decoder.stop();
            encoder.stop();
        }
        let pumped = pump
            .join()
            .map_err(|_| anyhow::anyhow!("Сбой буфера RGB24 SDR LUT"))?;
        let from_decoder = decode_log
            .join()
            .map_err(|_| anyhow::anyhow!("Сбой журнала SDR LUT"))??;
        let from_encoder = encode_log
            .join()
            .map_err(|_| anyhow::anyhow!("Сбой журнала FFV1"))??;
        let written = encode_count
            .join()
            .map_err(|_| anyhow::anyhow!("Сбой счётчика SDR LUT"))??;
        canceled(cancel)?;
        waited.with_context(|| {
            format!(
                "SDR LUT: декодер: {}; FFV1: {}",
                String::from_utf8_lossy(&from_decoder).trim(),
                String::from_utf8_lossy(&from_encoder).trim()
            )
        })?;
        pumped?;
        let file = fs::symlink_metadata(job.output).context("Отсутствует временный SDR LUT")?;
        ensure!(
            file.is_file() && (1..=job.limit).contains(&file.len()) && written == Some(job.frames),
            "Временный SDR LUT неполон: получено {} из {} кадров; проверьте место и лимит 1.25 ГиБ",
            written.unwrap_or(0),
            job.frames
        );
        Ok(())
    })
}

fn log_tail(mut r: impl Read) -> io::Result<Vec<u8>> {
    let mut tail = VecDeque::new();
    let mut block = [0u8; 4096];
    loop {
        let n = r.read(&mut block)?;
        if n == 0 {
            return Ok(tail.into_iter().collect());
        }
        drop(tail.drain(..(tail.len() + n).saturating_sub(STDERR_BYTES)));
        tail.extend(&block[..n]);
    }
}

fn count_frames(mut r: impl Read) -> io::Result<Option<u64>> {
    let mut result = None;
    let mut buffer = [0u8; 4096];
    let mut line = [0u8; 96];
    let mut size = 0usize;
    let mut over = false;
    loop {
        let n = r.read(&mut buffer)?;
        if n == 0 {
            return Ok(result);
        }
        for &b in &buffer[..n] {
            if b == b'\n' {
                if !over {
                    if let Ok(line) = std::str::from_utf8(&line[..size]) {
                        if let Some(value) = line
                            .strip_prefix("frame=")
                            .and_then(|n| n.trim().parse().ok())
                        {
                            result = Some(value);
                        }
                    }
                }
                over = false;
                size = 0;
            } else if size == line.len() {
                over = true;
            } else {
                line[size] = b;
                size += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_bound_includes_prefix_and_common_clock() -> Result<()> {
        assert_eq!(exact_ordinal(1_250, 120)?, 150);
        assert!(exact_ordinal(1_251, 120).is_err());
        assert!(within_budget(1920, 1080, 96));
        assert!(!within_budget(1920, 1080, 97));
        assert!(!within_budget(1922, 1080, 1));
        assert!(!within_budget(1920, 1080, 0));
        assert!(within_budget(320, 180, 12 * 120));
        Ok(())
    }

    #[test]
    fn small_bounded_encoder_progress_parses_only_complete_final_line() -> Result<()> {
        let raw = b"frame=2\nignored=whatever\nframe=   40\nprogress=end\nframe=99";
        assert_eq!(count_frames(raw.as_slice())?, Some(40));
        let attack = [b"x".repeat(7000), b"\nframe=7\n".to_vec()].concat();
        assert_eq!(count_frames(attack.as_slice())?, Some(7));
        assert_eq!(count_frames("not a frame\n".as_bytes())?, None);
        Ok(())
    }
}
