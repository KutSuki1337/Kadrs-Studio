//! Cancellable fixed-frame prepass for native perspective transitions.
//! FFmpeg decodes both normalized seams and encodes a lossless intermediate;
//! Rust holds exactly one planar frame from each source plus the result.

use crate::projection_settings::TransitionProjection;
use crate::projective_transition::render_yuv444;
use crate::timeline::TransitionKind;
use anyhow::{bail, ensure, Context, Result};
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::Duration;

const MAX_FRAME_PIXELS: u64 = 8_294_400;
const MAX_PIXEL_FRAMES: u128 = 240_000_000;
const LOG_BYTES: usize = 16 * 1024;
const TICK: Duration = Duration::from_millis(32);

#[derive(Clone, Copy)]
pub(crate) struct ProjectiveJob<'a> {
    pub width: u32,
    pub height: u32,
    pub frames: u64,
    pub kind: TransitionKind,
    pub settings: &'a TransitionProjection,
    pub spool: &'a Path,
    pub spool_limit: u64,
}

impl ProjectiveJob<'_> {
    fn frame_bytes(self) -> Result<usize> {
        ensure!(
            self.width != 0 && self.height != 0 && self.frames != 0,
            "Perspective prepass needs nonempty dimensions and an overlap"
        );
        ensure!(
            self.kind.is_projective(),
            "Expected an actual 3D transition"
        );
        self.settings.validate()?;
        let area = u64::from(self.width) * u64::from(self.height);
        ensure!(
            area <= MAX_FRAME_PIXELS && u128::from(area) * u128::from(self.frames) <= MAX_PIXEL_FRAMES,
            "Perspective prepass exceeds its normalized pixel-frame budget; shorten 3D overlaps or lower resolution"
        );
        usize::try_from(area * 3).context("Perspective frame size overflow")
    }
}

// Drop runs before scoped readers are joined, including on panic or setup
// failure. Killing the direct FFmpeg process closes its streaming pipe.
struct ChildGuard {
    process: Child,
    label: &'static str,
}

impl ChildGuard {
    fn start(command: &mut Command, label: &'static str, input: Stdio) -> Result<Self> {
        let process = command
            .stdin(input)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("Cannot start perspective {label}"))?;
        Ok(Self { process, label })
    }

    fn poll(&mut self) -> Result<Option<ExitStatus>> {
        let status = self
            .process
            .try_wait()
            .with_context(|| format!("Cannot poll perspective {}", self.label))?;
        if let Some(status) = status {
            ensure!(
                status.success(),
                "Perspective {} exited with {status}",
                self.label
            );
        }
        Ok(status)
    }

    fn stop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.process.try_wait().ok().flatten().is_none() {
            self.stop();
        }
    }
}

// We never clean up a preexisting file. The caller supplies a unique path in
// its private workspace and configures FFmpeg with -y to fill the reservation.
struct Spool<'a> {
    path: &'a Path,
    complete: bool,
}

impl<'a> Spool<'a> {
    fn reserve(path: &'a Path) -> Result<Self> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| {
                format!("Cannot reserve perspective intermediate {}", path.display())
            })?;
        Ok(Self {
            path,
            complete: false,
        })
    }

    fn bounded_size(&self, allowance: u64) -> Result<u64> {
        let metadata =
            fs::metadata(self.path).context("Cannot inspect perspective intermediate")?;
        ensure!(
            metadata.is_file() && metadata.len() <= allowance,
            "Perspective intermediate exceeds its remaining disk budget"
        );
        Ok(metadata.len())
    }
}

impl Drop for Spool<'_> {
    fn drop(&mut self) {
        if !self.complete {
            let _ = fs::remove_file(self.path);
        }
    }
}

/// Each decoder must emit exactly N packed-planar yuv444p frames on stdout.
/// The encoder reads the same layout on stdin, writes FFV1 to the reserved
/// spool, and supplies its frame count on stdout via -progress pipe:1.
pub(crate) fn render(
    a: &mut Command,
    b: &mut Command,
    encoder: &mut Command,
    job: ProjectiveJob<'_>,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64),
) -> Result<u64> {
    check_cancel(cancel)?;
    ensure!(
        job.spool_limit != 0,
        "Perspective intermediates exceed the remaining disk budget"
    );
    let frame_bytes = job.frame_bytes()?;
    let mut spool = Spool::reserve(job.spool)?;
    let processed = AtomicU64::new(0);
    // The supervisor signals this on both caller cancellation and local failure.
    // The latter must not modify the caller's independent cancellation flag.
    let abort = AtomicBool::new(false);

    let size = thread::scope(|scope| {
        let mut a = ChildGuard::start(a, "outgoing decoder", Stdio::null())?;
        let mut b = ChildGuard::start(b, "incoming decoder", Stdio::null())?;
        let mut encoder = ChildGuard::start(encoder, "FFV1 encoder", Stdio::piped())?;
        let input_a = a
            .process
            .stdout
            .take()
            .context("Missing outgoing frame pipe")?;
        let input_b = b
            .process
            .stdout
            .take()
            .context("Missing incoming frame pipe")?;
        let output = encoder
            .process
            .stdin
            .take()
            .context("Missing encoder frame pipe")?;
        let progress_pipe = encoder
            .process
            .stdout
            .take()
            .context("Missing encoder progress pipe")?;
        let err_a = a
            .process
            .stderr
            .take()
            .context("Missing outgoing decoder stderr")?;
        let err_b = b
            .process
            .stderr
            .take()
            .context("Missing incoming decoder stderr")?;
        let err_encoder = encoder
            .process
            .stderr
            .take()
            .context("Missing encoder stderr")?;

        let log_a = thread::Builder::new()
            .name("kadrs-3d-outgoing-log".into())
            .spawn_scoped(scope, move || log_tail(err_a))
            .context("Cannot start perspective outgoing log reader")?;
        let log_b = thread::Builder::new()
            .name("kadrs-3d-incoming-log".into())
            .spawn_scoped(scope, move || log_tail(err_b))
            .context("Cannot start perspective incoming log reader")?;
        let log_encoder = thread::Builder::new()
            .name("kadrs-3d-encoder-log".into())
            .spawn_scoped(scope, move || log_tail(err_encoder))
            .context("Cannot start perspective encoder log reader")?;
        let frame_count = thread::Builder::new()
            .name("kadrs-3d-count".into())
            .spawn_scoped(scope, move || count_progress(progress_pipe))
            .context("Cannot start perspective frame count reader")?;

        let (done_sender, done_receiver) = mpsc::sync_channel(1);
        let abort_ref = &abort;
        let processed_ref = &processed;
        let pump = thread::Builder::new()
            .name("kadrs-3d-pump".into())
            .spawn_scoped(scope, move || {
                let result = pump_frames(
                    input_a,
                    input_b,
                    output,
                    job,
                    frame_bytes,
                    abort_ref,
                    processed_ref,
                );
                let _ = done_sender.send(result);
            })
            .context("Cannot start perspective frame worker")?;

        let result = supervise(
            [&mut a, &mut b, &mut encoder],
            &spool,
            job.spool_limit,
            &done_receiver,
            &processed,
            cancel,
            &mut progress,
        );
        if result.is_err() {
            abort.store(true, Ordering::Relaxed);
            a.stop();
            b.stop();
            encoder.stop();
        }

        let pumped = pump.join();
        let errors_a = log_a.join();
        let errors_b = log_b.join();
        let errors_encoder = log_encoder.join();
        let counted = frame_count.join();
        check_cancel(cancel)?;
        if let Err(error) = result {
            return Err(error).with_context(|| {
                format!(
                    "Perspective prepass failed (outgoing: {}; incoming: {}; encoder: {})",
                    log_text(&errors_a),
                    log_text(&errors_b),
                    log_text(&errors_encoder),
                )
            });
        }
        ensure!(pumped.is_ok(), "Perspective frame worker panicked");
        let frames_written = counted
            .map_err(|_| anyhow::anyhow!("Perspective frame count reader panicked"))?
            .context("Cannot read perspective encoder progress")?;
        let length = spool.bounded_size(job.spool_limit)?;
        ensure!(length > 0, "Perspective intermediate is empty");
        ensure!(
            frames_written == Some(job.frames),
            "Perspective encoder reported {} of {} frames at EOF",
            frames_written.map_or_else(|| "no final count".into(), |frames| frames.to_string()),
            job.frames
        );
        Ok(length)
    })?;
    check_cancel(cancel)?;
    spool.complete = true;
    Ok(size)
}

fn supervise(
    mut children: [&mut ChildGuard; 3],
    spool: &Spool<'_>,
    limit: u64,
    done: &Receiver<Result<()>>,
    processed: &AtomicU64,
    cancel: &AtomicBool,
    progress: &mut impl FnMut(u64),
) -> Result<()> {
    let mut pump_done = false;
    let mut reported = 0;
    loop {
        check_cancel(cancel)?;
        spool.bounded_size(limit)?;
        let current = processed.load(Ordering::Acquire);
        if current > reported {
            reported = current;
            progress(current);
            check_cancel(cancel)?;
        }
        let mut all_exited = true;
        for child in &mut children {
            all_exited &= child.poll()?.is_some();
        }
        if pump_done && all_exited {
            return Ok(());
        }
        if pump_done {
            thread::sleep(TICK);
        } else {
            match done.recv_timeout(TICK) {
                Ok(result) => {
                    result?;
                    pump_done = true;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => bail!("Perspective frame worker stopped"),
            }
        }
    }
}

fn pump_frames(
    mut a: impl Read,
    mut b: impl Read,
    mut output: impl Write,
    job: ProjectiveJob<'_>,
    frame_bytes: usize,
    abort: &AtomicBool,
    processed: &AtomicU64,
) -> Result<()> {
    let mut left = allocate_frame(frame_bytes)?;
    let mut right = allocate_frame(frame_bytes)?;
    let mut mixed = allocate_frame(frame_bytes)?;
    for index in 0..job.frames {
        check_cancel(abort)?;
        a.read_exact(&mut left).with_context(|| {
            format!(
                "Cannot read outgoing perspective frame {} of {}",
                index + 1,
                job.frames
            )
        })?;
        b.read_exact(&mut right).with_context(|| {
            format!(
                "Cannot read incoming perspective frame {} of {}",
                index + 1,
                job.frames
            )
        })?;
        // The seam ends before t=1: the compositor keeps B's standalone
        // next frame outside of this intermediate rather than duplicating it.
        render_yuv444(
            job.kind,
            job.settings,
            index as f64 / job.frames as f64,
            job.width,
            job.height,
            &left,
            &right,
            &mut mixed,
            abort,
        )?;
        output
            .write_all(&mixed)
            .with_context(|| format!("Cannot send perspective frame {} to FFV1", index + 1))?;
        processed.store(index + 1, Ordering::Release);
    }
    drop(output);
    exact_eof(&mut a)
        .context("Outgoing perspective decoder did not end after its expected frames")?;
    exact_eof(&mut b)
        .context("Incoming perspective decoder did not end after its expected frames")?;
    Ok(())
}

fn allocate_frame(size: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .context("Cannot allocate a perspective frame")?;
    bytes.resize(size, 0);
    Ok(bytes)
}

fn exact_eof(input: &mut impl Read) -> Result<()> {
    loop {
        match input.read(&mut [0_u8; 1]) {
            Ok(0) => return Ok(()),
            Ok(_) => bail!("Decoder wrote excess raw frame data"),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Render canceled");
    Ok(())
}

// FFmpeg emits small key=value records from -progress. The last *completed*
// block must contain the final count. Unexpected long lines stay bounded.
fn count_progress(mut input: impl Read) -> io::Result<Option<u64>> {
    let mut block = [0_u8; 4096];
    let mut line = [0_u8; 512];
    let mut length = 0;
    let mut excessive = false;
    let mut block_frames = None;
    let mut final_frames = None;
    loop {
        let n = input.read(&mut block)?;
        if n == 0 {
            return Ok(final_frames);
        }
        for &byte in &block[..n] {
            if byte == b'\n' {
                if !excessive {
                    if let Ok(value) = std::str::from_utf8(&line[..length]) {
                        let value = value.trim_end_matches('\r');
                        if let Some(frames) = value.strip_prefix("frame=") {
                            block_frames = frames.trim().parse::<u64>().ok();
                        } else if let Some(end) = value.strip_prefix("progress=") {
                            if end == "end" {
                                final_frames = block_frames;
                            }
                            block_frames = None;
                        }
                    }
                }
                length = 0;
                excessive = false;
            } else if length < line.len() {
                line[length] = byte;
                length += 1;
            } else {
                excessive = true;
            }
        }
    }
}

fn log_tail(mut input: impl Read) -> io::Result<Vec<u8>> {
    let mut tail = VecDeque::with_capacity(LOG_BYTES);
    let mut block = [0_u8; 4096];
    loop {
        let n = input.read(&mut block)?;
        if n == 0 {
            return Ok(tail.into_iter().collect());
        }
        let excess = (tail.len() + n).saturating_sub(LOG_BYTES);
        drop(tail.drain(..excess));
        tail.extend(&block[..n]);
    }
}

fn log_text(joined: &thread::Result<io::Result<Vec<u8>>>) -> String {
    match joined {
        Ok(Ok(bytes)) => String::from_utf8_lossy(bytes).trim().to_owned(),
        Ok(Err(error)) => error.to_string(),
        Err(_) => "log reader panicked".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{command, MediaTools};
    use std::time::Instant;

    const W: u32 = 64;
    const H: u32 = 36;
    const LIMIT: u64 = 2_000_000;

    fn ffmpeg(tools: &MediaTools) -> Command {
        let mut cmd = command(tools.ffmpeg());
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-filter_threads",
            "1",
        ]);
        cmd
    }

    fn decoder(tools: &MediaTools, color: &str, frames: u64, slow: bool) -> Command {
        let mut cmd = ffmpeg(tools);
        if slow {
            cmd.arg("-re");
        }
        let fps = if slow { 1 } else { 20 };
        cmd.args([
            "-f",
            "lavfi",
            "-i",
            &format!("color=c={color}:s={W}x{H}:r={fps}"),
            "-frames:v",
            &frames.to_string(),
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-pix_fmt",
            "yuv444p",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
        cmd
    }

    fn encoder(tools: &MediaTools, spool: &Path) -> Command {
        let mut cmd = ffmpeg(tools);
        cmd.args([
            "-y",
            "-nostats",
            "-progress",
            "pipe:1",
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv444p",
            "-video_size",
            &format!("{W}x{H}"),
            "-framerate",
            "20",
            "-i",
            "pipe:0",
            "-c:v",
            "ffv1",
            "-threads:v",
            "1",
            "-pix_fmt",
            "yuv444p",
            "-fs",
            &LIMIT.to_string(),
            "-f",
            "matroska",
        ])
        .arg(spool);
        cmd
    }

    fn job<'a>(
        spool: &'a Path,
        settings: &'a TransitionProjection,
        frames: u64,
    ) -> ProjectiveJob<'a> {
        ProjectiveJob {
            width: W,
            height: H,
            frames,
            kind: TransitionKind::PerspectiveSwing,
            settings,
            spool,
            spool_limit: LIMIT,
        }
    }

    #[test]
    fn bounded_progress_requires_final_frame_count() {
        let mut data = b"frame= 3\r\nprogress=continue\r\n".to_vec();
        data.extend_from_slice(&[b'x'; 800]);
        data.extend_from_slice(b"\nframe= 7\r\nprogress=end\r\n");
        assert_eq!(count_progress(data.as_slice()).unwrap(), Some(7));
        assert_eq!(
            count_progress(&b"frame=3\nprogress=continue\nprogress=end\n"[..]).unwrap(),
            None
        );
        assert_eq!(
            count_progress(&b"frame=3\nprogress=continue\nframe=7\n"[..]).unwrap(),
            None
        );
    }

    #[test]
    fn ffv1_pipe_has_exact_frames_and_exact_outgoing_endpoint() {
        let tools = MediaTools::discover().expect("install FFmpeg and ffprobe for render tests");
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path().join("3d pass.mkv");
        let settings = TransitionProjection::default();
        let mut progress = Vec::new();
        let length = render(
            &mut decoder(&tools, "red", 5, false),
            &mut decoder(&tools, "blue", 5, false),
            &mut encoder(&tools, &spool),
            job(&spool, &settings, 5),
            &AtomicBool::new(false),
            |frames| progress.push(frames),
        )
        .unwrap_or_else(|error| panic!("{error:#}"));
        assert_eq!(fs::metadata(&spool).unwrap().len(), length);
        assert!(length > 0 && length < LIMIT);
        assert!(progress.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(progress.last(), Some(&5));

        let expected = decoder(&tools, "red", 1, false).output().unwrap();
        assert!(expected.status.success());
        let decoded = ffmpeg(&tools)
            .arg("-i")
            .arg(&spool)
            .args([
                "-an",
                "-threads:v",
                "1",
                "-pix_fmt",
                "yuv444p",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()
            .unwrap();
        assert!(
            decoded.status.success(),
            "{}",
            String::from_utf8_lossy(&decoded.stderr)
        );
        let n = usize::try_from(W * H * 3).unwrap();
        assert_eq!(decoded.stdout.len(), n * 5);
        assert_eq!(&decoded.stdout[..n], expected.stdout.as_slice());
        assert_ne!(&decoded.stdout[4 * n..], &decoded.stdout[..n]);
    }

    #[test]
    fn cancellation_and_short_or_excess_inputs_never_leave_partial_spools() {
        let tools = MediaTools::discover().expect("install FFmpeg and ffprobe for render tests");
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path().join("no partial.mkv");
        let settings = TransitionProjection::default();
        let cancel = AtomicBool::new(false);
        let start = Instant::now();
        let error = render(
            &mut decoder(&tools, "red", 20, true),
            &mut decoder(&tools, "blue", 20, true),
            &mut encoder(&tools, &spool),
            job(&spool, &settings, 20),
            &cancel,
            |_| cancel.store(true, Ordering::Relaxed),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "Render canceled");
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "decoder pipe did not cancel promptly"
        );
        assert!(!spool.exists());

        for incorrect in [4, 6] {
            let error = render(
                &mut decoder(&tools, "red", incorrect, false),
                &mut decoder(&tools, "blue", 5, false),
                &mut encoder(&tools, &spool),
                job(&spool, &settings, 5),
                &AtomicBool::new(false),
                |_| {},
            )
            .unwrap_err();
            let error = format!("{error:#}");
            assert!(
                error.contains("outgoing") || error.contains("Outgoing"),
                "{error}"
            );
            assert!(!spool.exists());
        }
    }

    #[test]
    fn output_budget_failure_cleans_its_reservation_but_never_overwrites_an_existing_file() {
        let tools = MediaTools::discover().expect("install FFmpeg and ffprobe for render tests");
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path().join("limited.mkv");
        let settings = TransitionProjection::default();
        let mut limited = job(&spool, &settings, 3);
        limited.spool_limit = 16;
        let error = render(
            &mut decoder(&tools, "red", 3, false),
            &mut decoder(&tools, "blue", 3, false),
            &mut encoder(&tools, &spool),
            limited,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("disk budget"));
        assert!(!spool.exists());

        fs::write(&spool, b"preceding job").unwrap();
        let error = render(
            &mut Command::new("not-an-executable"),
            &mut Command::new("not-an-executable"),
            &mut Command::new("not-an-executable"),
            job(&spool, &settings, 3),
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("reserve perspective intermediate"));
        assert_eq!(fs::read(&spool).unwrap(), b"preceding job");
    }
}
