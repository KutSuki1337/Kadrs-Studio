//! Cancellable fixed-frame prepass for optional vector-shutter blur.
//! Source bytes are streamed, and no unbounded raw frames are buffered.
use crate::motion_blur::MotionBlur;
use crate::vector_blur::blur_frame;
use anyhow::{bail, ensure, Context, Result};
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

pub(super) const MAX_SPOOL_BYTES: u64 = 3_200_000_000;
const MAX_FRAME_PIXELS: u128 = 8_294_400;
const MAX_PIXEL_FRAMES: u128 = 750_000_000;
const MAX_FRAMES: u64 = 3_600;
const MAX_ACTIVE_SECONDS: u64 = 120;

pub(super) fn check_budget(width: u32, height: u32, fps: u32, frames: u64) -> Result<()> {
    if frames == 0 {
        return Ok(());
    }
    let area = u128::from(width) * u128::from(height);
    ensure!(
        area <= MAX_FRAME_PIXELS,
        "Vector Motion Blur exceeds the 8,294,400-pixel frame limit; lower the project resolution or disable the effect on those clips"
    );
    ensure!(
        area * u128::from(frames) <= MAX_PIXEL_FRAMES
            && frames <= MAX_FRAMES
            && frames <= MAX_ACTIVE_SECONDS * u64::from(fps),
        "Vector Motion Blur exceeds its render budget (750 million pixel-frames, 3,600 frames, or 120 seconds of affected output); shorten the affected clips, lower resolution/FPS, or disable the effect on some clips"
    );
    Ok(())
}

pub(super) struct Job<'a> {
    pub width: u32,
    pub height: u32,
    pub frames: u64,
    pub settings: &'a MotionBlur,
    pub spool: &'a Path,
    pub spool_limit: u64,
}

// Scope locals are dropped before worker joins on error/unwind. Killing a
// child releases its pipe even when a read or a write is currently blocked.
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

pub(super) fn render(
    decoder: &mut Command,
    encoder: &mut Command,
    job: Job<'_>,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64),
) -> Result<u64> {
    canceled(cancel)?;
    ensure!(
        job.spool_limit != 0,
        "Vector Motion Blur intermediates exceed the 3.2 GB render limit; shorten or disable some affected clips"
    );
    let Job {
        width,
        height,
        frames,
        settings,
        spool,
        spool_limit,
    } = job;
    let bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(3))
        .context("Vector Motion Blur frame size overflow")?;

    thread::scope(|scope| {
        let mut decoder = ChildGuard(
            decoder
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("Cannot start Vector Motion Blur decoder")?,
        );
        let mut encoder = ChildGuard(
            encoder
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("Cannot start Vector Motion Blur lossless encoder")?,
        );
        let mut input = decoder
            .0
            .stdout
            .take()
            .context("Missing RGB decoder pipe")?;
        let mut output = encoder
            .0
            .stdin
            .take()
            .context("Missing FFV1 encoder pipe")?;
        let decoder_err = decoder
            .0
            .stderr
            .take()
            .context("Missing decoder stderr pipe")?;
        let encoder_err = encoder
            .0
            .stderr
            .take()
            .context("Missing encoder stderr pipe")?;
        let encoder_out = encoder
            .0
            .stdout
            .take()
            .context("Missing encoder progress pipe")?;
        let decoder_log = thread::Builder::new()
            .name("kadrs-vector-decoder-log".into())
            .spawn_scoped(scope, move || log_tail(decoder_err))
            .context("Cannot start Vector Motion Blur decoder log reader")?;
        let encoder_log = thread::Builder::new()
            .name("kadrs-vector-encoder-log".into())
            .spawn_scoped(scope, move || log_tail(encoder_err))
            .context("Cannot start Vector Motion Blur encoder log reader")?;
        let frame_count = thread::Builder::new()
            .name("kadrs-vector-frame-count".into())
            .spawn_scoped(scope, move || count_progress(encoder_out))
            .context("Cannot start Vector Motion Blur progress reader")?;

        let (sender, receiver) = mpsc::channel();
        let pump = thread::Builder::new()
            .name("kadrs-vector-pump".into())
            .spawn_scoped(scope, move || -> Result<()> {
                let mut last = vec![0_u8; bytes];
                let mut now = vec![0_u8; bytes];
                let mut blurred = vec![0_u8; bytes];
                for index in 0..frames {
                    canceled(cancel)?;
                    input.read_exact(&mut now).with_context(|| {
                        format!(
                            "Cannot decode Vector Motion Blur frame {} of {frames}",
                            index + 1
                        )
                    })?;
                    if index == 0 {
                        output.write_all(&now)?;
                    } else {
                        blur_frame(&now, &last, width, height, settings, &mut blurred, cancel)?;
                        output.write_all(&blurred)?;
                    }
                    std::mem::swap(&mut now, &mut last);
                    let _ = sender.send(index + 1);
                }
                // EOF on the FFV1 encoder stdin finalizes the Matroska index.
                drop(output);
                Ok(())
            })
            .context("Cannot start Vector Motion Blur worker")?;

        let tick = Duration::from_millis(40);
        let mut pump_done = false;
        let wait_result = (|| -> Result<()> {
            loop {
                canceled(cancel)?;
                if let Ok(meta) = fs::metadata(spool) {
                    ensure!(
                        meta.len() <= spool_limit,
                        "Vector Motion Blur intermediates exceed the 3.2 GB render limit; shorten or disable some affected clips"
                    );
                }
                let decoded = decoder
                    .0
                    .try_wait()
                    .context("Cannot poll Vector Motion Blur decoder")?;
                let encoded = encoder
                    .0
                    .try_wait()
                    .context("Cannot poll Vector Motion Blur encoder")?;
                if let Some(status) = decoded.filter(|status| !status.success()) {
                    bail!("Vector Motion Blur decoder exited with {status}");
                }
                if let Some(status) = encoded.filter(|status| !status.success()) {
                    bail!("Vector Motion Blur encoder exited with {status}");
                }
                if pump_done {
                    if decoded.is_some() && encoded.is_some() {
                        return Ok(());
                    }
                    thread::sleep(tick);
                } else {
                    match receiver.recv_timeout(tick) {
                        Ok(current) => progress(current),
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => pump_done = true,
                    }
                }
            }
        })();
        if wait_result.is_err() {
            decoder.stop();
            encoder.stop();
        }

        let pumped = pump
            .join()
            .map_err(|_| anyhow::anyhow!("Vector Motion Blur worker panicked"))?;
        let decoded_log = decoder_log
            .join()
            .map_err(|_| anyhow::anyhow!("Vector Motion Blur decoder log reader panicked"))??;
        let encoded_log = encoder_log
            .join()
            .map_err(|_| anyhow::anyhow!("Vector Motion Blur encoder log reader panicked"))??;
        let encoded_frames = frame_count
            .join()
            .map_err(|_| anyhow::anyhow!("Vector Motion Blur frame counter panicked"))??;
        canceled(cancel)?;
        if let Err(error) = wait_result {
            return Err(error).with_context(|| {
                format!(
                    "Vector Motion Blur prepass failed: decoder: {}; encoder: {}",
                    String::from_utf8_lossy(&decoded_log).trim(),
                    String::from_utf8_lossy(&encoded_log).trim(),
                )
            });
        }
        let length = fs::metadata(spool)
            .context("Lossless Vector Motion Blur intermediate was not written")?
            .len();
        ensure!(
            length > 0 && length <= spool_limit,
            "Vector Motion Blur intermediate exceeded the remaining disk budget or was empty; shorten or disable some affected clips"
        );
        ensure!(
            encoded_frames == Some(frames),
            "Vector Motion Blur intermediate contains {} of {frames} frames; reduce affected clip length or free disk space",
            encoded_frames.unwrap_or(0),
        );
        pumped.context("Cannot stream Vector Motion Blur frames into the lossless intermediate")?;
        Ok(length)
    })
}

fn canceled(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Render canceled");
    Ok(())
}

fn count_progress(input: impl Read) -> std::io::Result<Option<u64>> {
    let mut frames = None;
    for line in BufReader::new(input).lines() {
        let line = line?;
        if let Some(value) = line.strip_prefix("frame=") {
            frames = value.trim().parse().ok().or(frames);
        }
    }
    Ok(frames)
}

fn log_tail(mut input: impl Read) -> std::io::Result<Vec<u8>> {
    const LIMIT: usize = 16 * 1024;
    let mut tail = VecDeque::new();
    let mut block = [0; 4096];
    loop {
        let n = input.read(&mut block)?;
        if n == 0 {
            break;
        }
        drop(tail.drain(..(tail.len() + n).saturating_sub(LIMIT)));
        tail.extend(&block[..n]);
    }
    Ok(tail.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn practical_1080p_limits_and_unaffected_projects() {
        check_budget(1920, 1080, 30, 360).unwrap();
        assert!(check_budget(1920, 1080, 30, 362).is_err());
        assert!(check_budget(64, 64, 30, 3601).is_err());
        assert!(check_budget(64, 64, 1, 121).is_err());
        assert!(check_budget(8192, 8192, 30, 1).is_err());
        check_budget(8192, 8192, 240, 0).unwrap();
    }
}
