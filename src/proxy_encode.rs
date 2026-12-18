//! Encode one verified source clip to a smaller, video-only local MP4.
//! This writes only the cache's pre-reserved staging file. The cache owns
//! source admission, strict post-probe and final sealed publication.

use crate::media::{command, MediaTools};
use crate::proxy_probe::{ProxySource, MAX_PROXY_SOURCE_BYTES};
use anyhow::{bail, ensure, Context, Result};
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const MAX_PROXY_BYTES: u64 = 96 * 1024 * 1024;
const MAX_WALL: Duration = Duration::from_secs(300);
const TICK: Duration = Duration::from_millis(32);
const LOG_BYTES: usize = 12 * 1024;

pub(crate) fn encode_proxy(
    tools: &MediaTools,
    source: &Path,
    spec: &ProxySource,
    dims: (u32, u32),
    staged: &Path,
    byte_limit: u64,
    cancel: &AtomicBool,
    mut progress: impl FnMut(f32),
) -> Result<()> {
    check_cancel(cancel)?;
    ensure!(
        source.is_absolute() && staged.is_absolute() && source != staged,
        "Proxy needs distinct absolute source and staging paths"
    );
    let src = fs::symlink_metadata(source).context("Cannot inspect the proxy source")?;
    let dst =
        fs::symlink_metadata(staged).context("Cannot inspect the reserved proxy staging file")?;
    ensure!(
        src.is_file() && (1..=MAX_PROXY_SOURCE_BYTES).contains(&src.len()),
        "Proxy source must be a bounded regular local file"
    );
    ensure!(
        dst.is_file() && dst.len() == 0,
        "Proxy staging file must be a new empty regular file"
    );
    let dest_identity = same_file::Handle::from_path(staged)
        .context("Cannot identify the reserved proxy staging file")?;
    let source_identity = same_file::Handle::from_path(source)
        .context("Cannot identify the original proxy source")?;
    ensure!(
        dest_identity != source_identity,
        "Proxy staging must not alias the original source"
    );
    ensure!(
        (1..=240).contains(&spec.fps)
            && spec.timescale <= i32::MAX as u32
            && spec.timescale >= spec.fps
            && spec.timescale % spec.fps == 0
            && spec.frames != 0,
        "Proxy needs a supported integer source clock"
    );
    let (width, height) = dims;
    ensure!(
        width >= 2
            && width % 2 == 0
            && width < spec.width
            && height >= 2
            && height % 2 == 0
            && height < spec.height
            && width.min(height) <= 540
            && u64::from(width) * u64::from(spec.height)
                == u64::from(height) * u64::from(spec.width),
        "Proxy dimensions must be a strictly smaller, proportional even canvas"
    );
    ensure!(
        (1..=MAX_PROXY_BYTES).contains(&byte_limit),
        "Invalid proxy byte budget"
    );
    let maximum_frames = spec
        .frames
        .checked_add(1)
        .context("Proxy frame limit overflow")?;

    let mut ffmpeg = command(tools.ffmpeg());
    ffmpeg.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-nostats",
        "-y",
        "-progress",
        "pipe:1",
        "-stats_period",
        "0.12",
        "-filter_threads",
        "1",
        "-copyts",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        "mov",
        "-enable_drefs",
        "0",
        "-use_absolute_path",
        "0",
        "-threads",
        "2",
        "-max_pixels",
        "67108864",
        "-noautorotate",
        "-i",
    ]);
    ffmpeg.arg(source);
    // Keep the *actual* track time base, including subframe seek rounding.
    // 1/fps would store the same frame times but make non-frame-aligned
    // input seeks differ from the original clip when decoded in compose.
    ffmpeg.args([
        "-map",
        &format!("0:{}", spec.video_stream),
        "-an",
        "-sn",
        "-dn",
        "-map_metadata",
        "-1",
        "-map_chapters",
        "-1",
        "-vf",
        &format!("scale={width}:{height}:flags=area,setsar=1,format=yuv420p"),
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "24",
        "-pix_fmt",
        "yuv420p",
        "-threads:v",
        "2",
        "-bf",
        "0",
        "-g",
        &spec.fps.to_string(),
        "-fps_mode",
        "passthrough",
        "-enc_time_base",
        &format!("1:{}", spec.timescale),
        "-video_track_timescale",
        &spec.timescale.to_string(),
        "-avoid_negative_ts",
        "disabled",
        "-frames:v",
        &maximum_frames.to_string(),
        "-fs",
        &byte_limit.to_string(),
        "-f",
        "mp4",
    ]);
    ffmpeg.arg(staged);
    run(
        &mut ffmpeg,
        staged,
        byte_limit,
        spec.frames,
        cancel,
        &mut progress,
    )?;
    check_cancel(cancel)?;
    let data =
        fs::symlink_metadata(staged).context("Cannot inspect the encoded proxy staging file")?;
    ensure!(
        data.is_file() && (1..=byte_limit).contains(&data.len()),
        "Encoded proxy is empty or outside its byte budget"
    );
    ensure!(
        dest_identity == same_file::Handle::from_path(staged)?,
        "Reserved proxy staging file changed while encoding"
    );
    Ok(())
}

struct Encoding(Child);

impl Encoding {
    fn stop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Encoding {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            self.stop();
        }
    }
}

fn run(
    command: &mut Command,
    staged: &Path,
    byte_limit: u64,
    expected_frames: u64,
    cancel: &AtomicBool,
    mut progress: impl FnMut(f32),
) -> Result<()> {
    check_cancel(cancel)?;
    let written = AtomicU64::new(0);
    thread::scope(|scope| {
        let mut encoding = Encoding(
            command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("Cannot start FFmpeg proxy encoding")?,
        );
        let stdout = encoding
            .0
            .stdout
            .take()
            .context("Missing proxy progress stream")?;
        let stderr = encoding
            .0
            .stderr
            .take()
            .context("Missing proxy diagnostics")?;
        let steps = thread::Builder::new()
            .name("kadrs-proxy-progress".into())
            .spawn_scoped(scope, || -> std::io::Result<()> {
                for line in BufReader::new(stdout).lines() {
                    if let Some(frame) = line?
                        .strip_prefix("frame=")
                        .and_then(|n| n.trim().parse::<u64>().ok())
                    {
                        written.store(frame, Ordering::Relaxed);
                    }
                }
                Ok(())
            })
            .context("Cannot start proxy progress reader")?;
        let logs = thread::Builder::new()
            .name("kadrs-proxy-log".into())
            .spawn_scoped(scope, move || log_tail(stderr))
            .context("Cannot start proxy diagnostic reader")?;
        let started = Instant::now();
        let mut last = 0u64;
        progress(0.0);
        let outcome = (|| loop {
            check_cancel(cancel)?;
            ensure!(
                started.elapsed() < MAX_WALL,
                "Proxy encoding exceeded its five-minute limit"
            );
            let stage = fs::symlink_metadata(staged)
                .context("Proxy staging file was lost during encoding")?;
            ensure!(
                stage.is_file() && stage.len() <= byte_limit,
                "Proxy encoding exceeded its byte budget"
            );
            if let Some(status) = encoding
                .0
                .try_wait()
                .context("Cannot poll FFmpeg proxy encode")?
            {
                break Ok(status);
            }
            let count = written.load(Ordering::Relaxed);
            if count > last {
                last = count;
                progress((count as f64 / expected_frames as f64).min(0.99) as f32);
            }
            thread::sleep(TICK);
        })();
        if outcome.is_err() {
            encoding.stop();
        }
        let tail = logs
            .join()
            .map_err(|_| anyhow::anyhow!("Proxy diagnostic reader stopped"))??;
        steps
            .join()
            .map_err(|_| anyhow::anyhow!("Proxy progress reader stopped"))??;
        let status = outcome?;
        ensure!(
            status.success(),
            "FFmpeg proxy encode exited with {status}: {}",
            String::from_utf8_lossy(&tail).trim()
        );
        let count = written.load(Ordering::Relaxed);
        if count != expected_frames {
            bail!(
                "Proxy staged {count} of {expected_frames} source frames; the byte limit or source changed"
            );
        }
        check_cancel(cancel)?;
        // Full completion is for the cache after its strict output probe and
        // final publication. This function only stages a candidate.
        if last != expected_frames {
            progress(0.99);
        }
        Ok(())
    })
}

fn log_tail(mut input: impl Read) -> std::io::Result<Vec<u8>> {
    let mut tail = VecDeque::new();
    let mut buf = [0; 4096];
    loop {
        let count = input.read(&mut buf)?;
        if count == 0 {
            return Ok(tail.into_iter().collect());
        }
        let old = (tail.len() + count).saturating_sub(LOG_BYTES);
        drop(tail.drain(..old));
        tail.extend(&buf[..count]);
    }
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Proxy encoding canceled");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::path::PathBuf;

    const FPS: u32 = 120;
    const TIMESCALE: u32 = 90_000;
    const FRAMES: u64 = 480;
    const SOURCE_WIDTH: u32 = 240;
    const SOURCE_HEIGHT: u32 = 136;
    const PROXY_DIMS: (u32, u32) = (120, 68);

    fn fixture(tools: &MediaTools) -> (tempfile::TempDir, PathBuf, ProxySource) {
        let home = tempfile::tempdir().unwrap();
        let original = home.path().join("Original video + sound.mp4");
        let p = command(tools.ffmpeg())
            .args([
                "-nostdin", "-v", "error", "-filter_threads", "1",
                "-f", "lavfi", "-i",
                "nullsrc=s=240x136:r=120:d=4,geq=lum='42+172*mod(floor(N/pow(2,floor(X/24))),2)':cb=109:cr=153",
                "-f", "lavfi", "-i", "sine=f=501:r=48000:d=4",
                "-map", "0:v:0", "-map", "1:a:0", "-c:v", "libx264",
                "-qp", "0", "-preset", "ultrafast", "-threads:v", "1",
                "-video_track_timescale", "90000", "-c:a", "aac", "-f", "mp4",
            ])
            .arg(&original)
            .output()
            .unwrap();
        assert!(p.status.success(), "{}", String::from_utf8_lossy(&p.stderr));
        let spec = ProxySource {
            video_stream: 0,
            width: SOURCE_WIDTH,
            height: SOURCE_HEIGHT,
            fps: FPS,
            frames: FRAMES,
            timescale: TIMESCALE,
        };
        (home, original, spec)
    }

    fn trimmed_frame_ids(tools: &MediaTools, path: &Path) -> Vec<u16> {
        // Original clip-IN = 2.731 s with a 2.000 s preroll, an actual
        // fractional source seek. The 120 FPS branch mirrors source_video.
        let filter = "settb=AVTB,tpad=stop_mode=clone:stop=-1,trim=end=2.500,\
                      setpts=PTS-2.000/TB,fps=120:start_time=0:round=near:eof_action=pass,\
                      scale=120:68:flags=area,format=gray,trim=end_frame=60";
        let output = command(tools.ffmpeg())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-filter_threads",
                "1",
                "-threads",
                "1",
                "-ss",
                "0.731",
                "-i",
            ])
            .arg(path)
            .args([
                "-map",
                "0:v:0",
                "-vf",
                filter,
                "-an",
                "-fps_mode",
                "passthrough",
                "-c:v",
                "rawvideo",
                "-threads:v",
                "1",
                "-pix_fmt",
                "gray",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let pixels = (PROXY_DIMS.0 * PROXY_DIMS.1) as usize;
        assert_eq!(output.stdout.len(), pixels * 60);
        output
            .stdout
            .chunks_exact(pixels)
            .map(|p| {
                (0..9).fold(0, |id, bit| {
                    id | (u16::from(p[33 * PROXY_DIMS.0 as usize + 6 + bit * 12] >= 125) << bit)
                })
            })
            .collect()
    }

    #[test]
    fn actual_proxy_encoder_keeps_the_exact_track_and_non_grid_seek() {
        let tools =
            MediaTools::discover().expect("FFmpeg/FFprobe are required for proxy encoder tests");
        let (home, source, spec) = fixture(&tools);
        let source_bytes = fs::read(&source).unwrap();
        let staged = tempfile::NamedTempFile::new_in(home.path()).unwrap();
        let cancel = AtomicBool::new(false);
        let mut last = 0.0;
        encode_proxy(
            &tools,
            &source,
            &spec,
            PROXY_DIMS,
            staged.path(),
            MAX_PROXY_BYTES,
            &cancel,
            |progress| {
                assert!(progress >= last && progress < 1.0);
                last = progress;
            },
        )
        .unwrap();
        assert!(last >= 0.98);
        assert_eq!(fs::read(&source).unwrap(), source_bytes);
        let probe = tools
            .ffmpeg()
            .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
        let output = command(&probe)
            .args([
                "-v", "error", "-show_entries",
                "stream=codec_type,codec_name,width,height,pix_fmt,time_base:frame=best_effort_timestamp",
                "-of", "json",
            ])
            .arg(staged.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        let streams = value["streams"].as_array().unwrap();
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0]["codec_type"], "video");
        assert_eq!(streams[0]["codec_name"], "h264");
        assert_eq!(streams[0]["pix_fmt"], "yuv420p");
        assert_eq!(streams[0]["width"].as_u64(), Some(u64::from(PROXY_DIMS.0)));
        assert_eq!(streams[0]["height"].as_u64(), Some(u64::from(PROXY_DIMS.1)));
        assert_eq!(streams[0]["time_base"], "1/90000");
        let frames = value["frames"].as_array().unwrap();
        assert_eq!(frames.len(), FRAMES as usize);
        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(
                frame["best_effort_timestamp"].as_u64(),
                Some(i as u64 * 750)
            );
        }

        let original_ids = trimmed_frame_ids(&tools, &source);
        assert!(original_ids[0] >= 326 && original_ids.windows(2).all(|x| x[0] + 1 == x[1]));
        assert_eq!(trimmed_frame_ids(&tools, staged.path()), original_ids);
    }

    #[test]
    fn actual_encoder_rejects_bounded_failure_and_cancels_without_touching_source() {
        let tools =
            MediaTools::discover().expect("FFmpeg/FFprobe are required for proxy encoder tests");
        let (home, source, spec) = fixture(&tools);
        let original = fs::read(&source).unwrap();
        let bounded = tempfile::NamedTempFile::new_in(home.path()).unwrap();
        let cancel = AtomicBool::new(false);
        let err = encode_proxy(
            &tools,
            &source,
            &spec,
            PROXY_DIMS,
            bounded.path(),
            512,
            &cancel,
            |_| {},
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("byte limit") || format!("{err:#}").contains("byte budget"),
            "{err:#}"
        );
        let staging = tempfile::NamedTempFile::new_in(home.path()).unwrap();
        let err = encode_proxy(
            &tools,
            &source,
            &spec,
            PROXY_DIMS,
            staging.path(),
            MAX_PROXY_BYTES,
            &cancel,
            |_| {
                // Initial progress is after the real FFmpeg process starts.
                cancel.store(true, Ordering::Relaxed);
            },
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("canceled"), "{err:#}");
        assert_eq!(fs::read(&source).unwrap(), original);
    }
}
