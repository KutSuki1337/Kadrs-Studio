//! A single cancellable RGB24 pipe for the dynamic part of the S1 lane.
//! Own at most one live rendered raster plus a reusable blank gap raster;
//! FFmpeg receives a fixed-rate ordinal window, never per-frame files.

use crate::scene3d::{SceneClip, SceneId, ScenePrimitive};
use crate::scene3d_motion::{render_scene_rgb_at, SceneFrameCache, SceneTime};
use crate::timeline::Timeline;
use anyhow::{anyhow, bail, ensure, Context, Result};
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::thread;
use std::time::Duration;

#[derive(Clone, Copy)]
pub(super) struct MotionSpan {
    pub(super) clip: SceneClip,
    pub(super) start: u64,
    pub(super) end: u64,
}

#[derive(Clone, Copy)]
pub(super) struct MotionSource<'a> {
    pub(super) timeline: &'a Timeline,
    pub(super) spans: &'a [MotionSpan],
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) fps: u32,
}

impl MotionSource<'_> {
    pub(super) fn append(
        &self,
        command: &mut Command,
        next_input: &mut usize,
        graph: &mut Vec<String>,
        picture: &mut String,
    ) {
        let input = *next_input;
        *next_input += 1;
        let fps = self.fps;
        command.args([
            "-protocol_whitelist",
            "pipe",
            "-format_whitelist",
            "rawvideo",
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgb24",
            "-video_size",
            &format!("{}x{}", self.width, self.height),
            "-framerate",
            &fps.to_string(),
            "-thread_queue_size",
            "2",
            "-probesize",
            "32",
            "-threads",
            "1",
            "-i",
            "pipe:0",
        ]);
        let first = self.spans[0].start;
        graph.push(format!(
            "[{input}:v:0]format=yuv420p,setsar=1,settb=expr=1/{fps},setpts=N+{first}[s1motion]"
        ));
        let coverage = self
            .spans
            .iter()
            .map(|span| {
                format!(
                    "gte(t*{fps},{}-0.25)*lt(t*{fps},{}-0.25)",
                    span.start, span.end
                )
            })
            .collect::<Vec<_>>()
            .join("+");
        // Gap frames make a single sequential rawvideo input possible;
        // the coverage test makes those placeholder pixels invisible.
        graph.push(format!(
            "[{picture}][s1motion]overlay=shortest=0:format=yuv420:eof_action=pass:repeatlast=0:\
             enable='{coverage}'[s1motionout]"
        ));
        *picture = "s1motionout".to_owned();
    }

    fn count(&self) -> u64 {
        self.spans.last().expect("nonempty motion").end - self.spans[0].start
    }

    fn write(self, mut destination: impl Write, stop: &AtomicBool) -> Result<u64> {
        let bytes = 3 * self.width as usize * self.height as usize;
        let mut blank = Vec::<u8>::new();
        let mut next = self.spans[0].start;
        let mut count = 0;
        // Preserve only the active scene's immutable geometry acceleration.
        // Moving rig surfaces/BVHs live for one frame; nothing caches a raw
        // animation sequence or the prior clip's deformed frame.
        let mut prepared: Option<(SceneId, SceneFrameCache)> = None;
        let mut send = |frame: &[u8]| -> Result<()> {
            ensure!(
                frame.len() == bytes,
                "Animated S1 raster has an invalid RGB layout"
            );
            for chunk in frame.chunks(64 * 1024) {
                super::check_cancel(stop)?;
                destination
                    .write_all(chunk)
                    .context("Cannot write an animated S1 RGB24 frame")?;
            }
            count += 1;
            Ok(())
        };
        for span in self.spans {
            if next < span.start {
                if blank.is_empty() {
                    super::check_cancel(stop)?;
                    blank
                        .try_reserve_exact(bytes)
                        .context("Cannot reserve bounded animated S1 gap frame")?;
                    blank.resize(bytes, 0);
                }
                while next < span.start {
                    send(&blank)?;
                    next += 1;
                }
            }
            let doc = self
                .timeline
                .scenes3d
                .get(&span.clip.scene_id)
                .context("Animated S1 scene disappeared")?;
            if !doc
                .objects
                .iter()
                .any(|object| matches!(object.primitive, ScenePrimitive::Mesh(_)))
            {
                prepared = None;
            } else if prepared.as_ref().is_none_or(|(id, _)| *id != doc.id) {
                // Drop the former allocation before constructing the next.
                drop(prepared.take());
                prepared = Some((doc.id, SceneFrameCache::new(doc, stop)?));
            }
            for ordinal in span.start..span.end {
                super::check_cancel(stop)?;
                let time = SceneTime::for_clip_frame(&span.clip, ordinal, self.fps)?;
                let raster = (|| {
                    if let Some((_, cache)) = &prepared {
                        cache.render_at(doc, time, self.width, self.height, stop)
                    } else {
                        render_scene_rgb_at(doc, time, self.width, self.height, stop)
                    }
                })()
                .with_context(|| format!("Cannot render animated S1 frame {ordinal}"))?;
                send(&raster)?;
            }
            next = span.end;
        }
        // Dropping the sole stdin writer gives FFmpeg a finite EOF.
        Ok(count)
    }
}

const TICK: Duration = Duration::from_millis(32);
const LOG_BYTES: usize = 24 * 1024;

struct ChildGuard<'a> {
    child: Child,
    stop: &'a AtomicBool,
}

impl ChildGuard<'_> {
    fn abort(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ChildGuard<'_> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if self.child.try_wait().ok().flatten().is_none() {
            self.abort();
        }
    }
}

/// A child failure retains FFmpeg's own diagnostics (including the old
/// filter option check). Early broken pipe therefore never masks the one
/// permitted CLI compatibility retry. Any running child is killed before
/// joining a possibly blocked writer, including on unwinding.
pub(super) fn run(
    command: &mut Command,
    source: MotionSource<'_>,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64),
) -> Result<()> {
    super::check_cancel(cancel)?;
    let stop = AtomicBool::new(false);
    let latest = AtomicU64::new(0);
    thread::scope(|scope| {
        let mut guard = ChildGuard {
            child: command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("Cannot start FFmpeg animated S1 composition")?,
            stop: &stop,
        };
        let stdin = guard
            .child
            .stdin
            .take()
            .context("Missing animated S1 input pipe")?;
        let stdout = guard
            .child
            .stdout
            .take()
            .context("Missing composition progress pipe")?;
        let stderr = guard
            .child
            .stderr
            .take()
            .context("Missing composition diagnostics")?;
        let log = thread::Builder::new()
            .name("kadrs-scene-log".into())
            .spawn_scoped(scope, move || log_tail(stderr))
            .context("Cannot read FFmpeg diagnostics")?;
        let read_progress = thread::Builder::new()
            .name("kadrs-scene-progress".into())
            .spawn_scoped(scope, || -> io::Result<()> {
                for line in BufReader::new(stdout).lines() {
                    if let Some(us) = line?
                        .strip_prefix("out_time_us=")
                        .and_then(|v| v.parse::<u64>().ok())
                    {
                        latest.fetch_max(us, Ordering::Relaxed);
                    }
                }
                Ok(())
            })
            .context("Cannot read animated S1 progress")?;
        let (sender, receiver) = mpsc::sync_channel(1);
        let producer_stop = &stop;
        let writer = thread::Builder::new()
            .name("kadrs-scene-rgb".into())
            .spawn_scoped(scope, move || {
                let _ = sender.send(source.write(stdin, producer_stop));
            })
            .context("Cannot start animated S1 frame producer")?;
        let mut writer_result = None;
        let mut reported = 0;
        let status = (|| loop {
            super::check_cancel(cancel)?;
            if let Some(status) = guard
                .child
                .try_wait()
                .context("Cannot poll animated S1 FFmpeg")?
            {
                break Ok(status);
            }
            if writer_result.is_none() {
                match receiver.try_recv() {
                    Ok(Err(err)) if !broken_pipe(&err) => {
                        break Err(err).context("Animated S1 producer stopped early");
                    }
                    Ok(result) => writer_result = Some(result),
                    Err(TryRecvError::Disconnected) => {
                        bail!("Animated S1 producer did not report a result")
                    }
                    Err(TryRecvError::Empty) => (),
                }
            }
            let current = latest.load(Ordering::Relaxed);
            if current > reported {
                reported = current;
                progress(current);
            }
            thread::sleep(TICK);
        })();
        if status.as_ref().map_or(true, |s| !s.success()) {
            guard.abort();
        }
        // If a child publishes early, its closed stdin has already woken
        // the writer. Cancel any last raster and reject a short result.
        stop.store(true, Ordering::Relaxed);
        let writer_join = writer.join();
        let progress_join = read_progress.join();
        let logs = log.join();
        let status = status?;
        let logs = logs.map_err(|_| anyhow!("Animated S1 diagnostics thread stopped"))??;
        ensure!(
            status.success(),
            "FFmpeg composition exited with {status}: {}",
            String::from_utf8_lossy(&logs)
        );
        writer_join.map_err(|_| anyhow!("Animated S1 frame producer stopped"))?;
        progress_join.map_err(|_| anyhow!("Animated S1 progress thread stopped"))??;
        let written = writer_result.unwrap_or_else(|| {
            receiver
                .recv()
                .context("Animated S1 has no producer completion")?
        })?;
        ensure!(
            written == source.count(),
            "Animated S1 pipe supplied {written} frames instead of {}",
            source.count()
        );
        super::check_cancel(cancel)?;
        let current = latest.load(Ordering::Relaxed);
        if current > reported {
            progress(current);
        }
        Ok(())
    })
}

fn broken_pipe(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|err| err.kind() == io::ErrorKind::BrokenPipe)
}

fn log_tail(mut input: impl Read) -> io::Result<Vec<u8>> {
    let mut tail = VecDeque::new();
    let mut buffer = [0; 4096];
    loop {
        let size = input.read(&mut buffer)?;
        if size == 0 {
            return Ok(tail.into_iter().collect());
        }
        let drop_count = (tail.len() + size).saturating_sub(LOG_BYTES);
        drop(tail.drain(..drop_count));
        tail.extend(&buffer[..size]);
    }
}
