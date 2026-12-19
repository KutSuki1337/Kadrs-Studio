//! A single cancellable raw pipe for the dynamic part of the S1 lane.
//! Legacy RGB24 remains unchanged. Animated alpha uses RGBA for the same
//! finite ordinal window, at most one full raster plus reusable small scratch.

use crate::scene3d::{SceneClip, SceneDocument, SceneId, ScenePrimitive};
use crate::scene3d_motion::{
    render_scene_rgb_at, render_scene_rgba_at, SceneFrameCache, SceneTime,
};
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
    pub(super) straight_alpha: bool,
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
    fn has_alpha(&self) -> bool {
        self.spans.iter().any(|span| span.straight_alpha)
    }

    fn coverage(&self, filter: impl Fn(&MotionSpan) -> bool) -> String {
        let fps = self.fps;
        self.spans
            .iter()
            .filter(|span| filter(span))
            .map(|span| {
                format!(
                    "gte(t*{fps},{}-0.25)*lt(t*{fps},{}-0.25)",
                    span.start, span.end
                )
            })
            .collect::<Vec<_>>()
            .join("+")
    }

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
        let has_alpha = self.has_alpha();
        command.args([
            "-protocol_whitelist",
            "pipe",
            "-format_whitelist",
            "rawvideo",
            "-f",
            "rawvideo",
            "-pixel_format",
            if has_alpha { "rgba" } else { "rgb24" },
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
        if has_alpha {
            self.append_alpha(input, first, graph, picture);
            return;
        }
        graph.push(format!(
            "[{input}:v:0]format=yuv420p,setsar=1,settb=expr=1/{fps},setpts=N+{first}[s1motion]"
        ));
        let coverage = self.coverage(|_| true);
        // Gap frames make a single sequential rawvideo input possible;
        // the coverage test makes those placeholder pixels invisible.
        graph.push(format!(
            "[{picture}][s1motion]overlay=shortest=0:format=yuv420:eof_action=pass:repeatlast=0:\
             enable='{coverage}'[s1motionout]"
        ));
        *picture = "s1motionout".to_owned();
    }

    fn append_alpha(
        &self,
        input: usize,
        first: u64,
        graph: &mut Vec<String>,
        picture: &mut String,
    ) {
        let fps = self.fps;
        let clock = format!("setsar=1,settb=expr=1/{fps},setpts=N+{first}");
        if self.spans.iter().any(|span| !span.straight_alpha) {
            graph.push(format!(
                "[{input}:v:0]{clock},split=2[s1motionrgb][s1motionrgba]"
            ));
            // Force the historic RGB24 -> YUV420 route for opaque scenes.
            // Straight RGBA -> YUVA420 negotiates differently with tagged
            // underlay and must not recolor a legacy opaque interval.
            graph.push("[s1motionrgb]format=rgb24,format=yuv420p[s1motionopaque]".to_owned());
            graph.push("[s1motionrgba]format=yuva420p[s1motionalpha]".to_owned());
            let opaque = self.coverage(|span| !span.straight_alpha);
            graph.push(format!(
                "[{picture}][s1motionopaque]overlay=shortest=0:format=yuv420:eof_action=pass:repeatlast=0:\
                 enable='{opaque}'[s1motionopaqueout]"
            ));
            *picture = "s1motionopaqueout".to_owned();
        } else {
            graph.push(format!(
                "[{input}:v:0]{clock},format=yuva420p[s1motionalpha]"
            ));
        }
        let alpha = self.coverage(|span| span.straight_alpha);
        graph.push(format!(
            "[{picture}][s1motionalpha]overlay=shortest=0:format=yuv420:eof_action=pass:repeatlast=0:\
             alpha=straight:enable='{alpha}'[s1motionout]"
        ));
        *picture = "s1motionout".to_owned();
    }

    fn count(&self) -> u64 {
        self.spans.last().expect("nonempty motion").end - self.spans[0].start
    }

    fn write(self, destination: impl Write, stop: &AtomicBool) -> Result<u64> {
        if self.has_alpha() {
            self.write_rgba(destination, stop)
        } else {
            self.write_rgb(destination, stop)
        }
    }

    fn write_rgb(self, mut destination: impl Write, stop: &AtomicBool) -> Result<u64> {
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
            prepare_opaque_cache(doc, &mut prepared, stop)?;
            for ordinal in span.start..span.end {
                super::check_cancel(stop)?;
                let time = SceneTime::for_clip_frame(&span.clip, ordinal, self.fps)?;
                let raster = opaque_frame(doc, time, self.width, self.height, &prepared, stop)
                    .with_context(|| format!("Cannot render animated S1 frame {ordinal}"))?;
                send(&raster)?;
            }
            next = span.end;
        }
        // Dropping the sole stdin writer gives FFmpeg a finite EOF.
        Ok(count)
    }

    fn write_rgba(self, mut destination: impl Write, stop: &AtomicBool) -> Result<u64> {
        let pixels = self.width as usize * self.height as usize;
        let mut scratch = [0_u8; RGBA_CHUNK_BYTES];
        let mut prepared: Option<(SceneId, SceneFrameCache)> = None;
        let mut next = self.spans[0].start;
        let mut count = 0;
        for span in self.spans {
            if next < span.start {
                // Shared scratch, not a second full raster. Gaps are zero
                // straight RGBA and are outside both enable predicates.
                scratch.fill(0);
                for _ in next..span.start {
                    let mut remaining = pixels * 4;
                    while remaining != 0 {
                        let amount = remaining.min(scratch.len());
                        output_rgba(&mut destination, &scratch[..amount], stop)?;
                        remaining -= amount;
                    }
                    count += 1;
                }
            }
            let doc = self
                .timeline
                .scenes3d
                .get(&span.clip.scene_id)
                .context("Animated S1 scene disappeared")?;
            ensure!(
                doc.has_animated_transparent_background() == span.straight_alpha,
                "Animated S1 coverage changed after planning"
            );
            if span.straight_alpha {
                prepared = None;
            } else {
                prepare_opaque_cache(doc, &mut prepared, stop)?;
            }
            for ordinal in span.start..span.end {
                super::check_cancel(stop)?;
                let time = SceneTime::for_clip_frame(&span.clip, ordinal, self.fps)?;
                if span.straight_alpha {
                    let raster = render_scene_rgba_at(doc, time, self.width, self.height, stop)
                        .with_context(|| format!("Cannot render transparent S1 frame {ordinal}"))?;
                    ensure!(
                        raster.len() == pixels * 4,
                        "Animated S1 raster has an invalid RGBA layout"
                    );
                    for chunk in raster.chunks(RGBA_CHUNK_BYTES) {
                        output_rgba(&mut destination, chunk, stop)?;
                    }
                } else {
                    let raster = opaque_frame(doc, time, self.width, self.height, &prepared, stop)
                        .with_context(|| format!("Cannot render animated S1 frame {ordinal}"))?;
                    ensure!(
                        raster.len() == pixels * 3,
                        "Animated S1 raster has an invalid RGB layout"
                    );
                    pack_opaque_rgba(&mut destination, &raster, &mut scratch, stop)?;
                }
                count += 1;
            }
            next = span.end;
        }
        Ok(count)
    }
}

fn prepare_opaque_cache(
    doc: &SceneDocument,
    prepared: &mut Option<(SceneId, SceneFrameCache)>,
    stop: &AtomicBool,
) -> Result<()> {
    if !doc
        .objects
        .iter()
        .any(|object| matches!(object.primitive, ScenePrimitive::Mesh(_)))
    {
        *prepared = None;
    } else if prepared.as_ref().is_none_or(|(id, _)| *id != doc.id) {
        // Drop the former allocation before constructing the next.
        drop(prepared.take());
        *prepared = Some((doc.id, SceneFrameCache::new(doc, stop)?));
    }
    Ok(())
}

fn opaque_frame(
    doc: &SceneDocument,
    time: SceneTime,
    width: u32,
    height: u32,
    prepared: &Option<(SceneId, SceneFrameCache)>,
    stop: &AtomicBool,
) -> Result<Vec<u8>> {
    if let Some((_, cache)) = prepared {
        cache.render_at(doc, time, width, height, stop)
    } else {
        render_scene_rgb_at(doc, time, width, height, stop)
    }
}

const RGBA_CHUNK_BYTES: usize = 64 * 1024;

fn pack_opaque_rgba(
    out: &mut impl Write,
    raster: &[u8],
    scratch: &mut [u8; RGBA_CHUNK_BYTES],
    stop: &AtomicBool,
) -> Result<()> {
    for chunk in raster.chunks(RGBA_CHUNK_BYTES / 4 * 3) {
        super::check_cancel(stop)?;
        let packed = &mut scratch[..chunk.len() / 3 * 4];
        for (src, dst) in chunk.chunks_exact(3).zip(packed.chunks_exact_mut(4)) {
            dst[..3].copy_from_slice(src);
            dst[3] = 255;
        }
        output_rgba(out, packed, stop)?;
    }
    Ok(())
}

fn output_rgba(out: &mut impl Write, chunk: &[u8], stop: &AtomicBool) -> Result<()> {
    super::check_cancel(stop)?;
    out.write_all(chunk)
        .context("Cannot write an animated S1 RGBA frame")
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

#[cfg(test)]
mod tests {
    use super::super::scene3d_composite::Plan;
    use super::*;
    use crate::scene3d_motion::{SceneCameraKey, SceneObjectTrack, SceneTransformKey};

    fn animated(t: &mut Timeline, alpha: bool) -> SceneId {
        let id = t.new_scene_3d(format!("Timed {}", alpha)).unwrap();
        let mut scene = t.scenes3d[&id].clone();
        scene.transparent_background = alpha;
        scene
            .objects
            .retain(|object| matches!(object.primitive, ScenePrimitive::Cube));
        let cube = &scene.objects[0];
        let mut moved = cube.transform;
        moved.translation[0] += 2.0;
        scene.animation.camera.push(SceneCameraKey {
            ms: 0,
            value: scene.camera,
        });
        scene.animation.objects.push(SceneObjectTrack {
            object_id: cube.id,
            keys: vec![
                SceneTransformKey {
                    ms: 0,
                    value: cube.transform,
                },
                SceneTransformKey {
                    ms: 800,
                    value: moved,
                },
            ],
        });
        t.update_scene_3d(id, scene).unwrap();
        id
    }

    #[test]
    fn one_rgba_pipe_has_bounded_gaps_and_independent_local_trims() {
        let mut timeline = Timeline::default();
        timeline.base.width = 64;
        timeline.base.height = 36;
        timeline.base.fps = 25; // unit test uses exact whole-ms 25p samples.
        let opaque = animated(&mut timeline, false);
        let alpha = animated(&mut timeline, true);
        timeline.add_scene_clip(opaque, 80, 123, 203).unwrap(); // Program [2,4)
        timeline.add_scene_clip(alpha, 200, 171, 251).unwrap(); // Program [5,7)
        timeline.add_scene_clip(alpha, 360, 420, 500).unwrap(); // Program [9,11)
        let plan = Plan::from_timeline(&timeline).unwrap();
        assert_eq!(plan.input_count(), 1);
        let motion = plan.motion_source(&timeline).unwrap();
        let halt = AtomicBool::new(false);
        let mut bytes = vec![];
        assert_eq!(motion.write(&mut bytes, &halt).unwrap(), 9);
        let frames: Vec<_> = bytes.chunks_exact(64 * 36 * 4).collect();
        assert_eq!(frames.len(), 9);
        assert_eq!(bytes.len(), 9 * 64 * 36 * 4);
        for (frame, time_ms) in [123, 163].into_iter().enumerate() {
            let expected = render_scene_rgb_at(
                &timeline.scenes3d[&opaque],
                SceneTime::at_ms(time_ms),
                64,
                36,
                &halt,
            )
            .unwrap();
            assert!(frames[frame]
                .chunks_exact(4)
                .zip(expected.chunks_exact(3))
                .all(|(packed, rgb)| &packed[..3] == rgb && packed[3] == 255));
        }
        for (frame, time_ms) in [(3, 171), (4, 211), (7, 420), (8, 460)] {
            let expected = render_scene_rgba_at(
                &timeline.scenes3d[&alpha],
                SceneTime::at_ms(time_ms),
                64,
                36,
                &halt,
            )
            .unwrap();
            assert_eq!(frames[frame], expected);
            assert!(expected.chunks_exact(4).any(|p| p[3] == 255));
            assert!(expected.chunks_exact(4).any(|p| p == [0, 0, 0, 0]));
        }
        assert_ne!(frames[3], frames[7], "linked trim changes the sampled pose");
        for gap in [2, 5, 6] {
            assert!(frames[gap].iter().all(|&b| b == 0));
        }

        let command = |source: MotionSource<'_>| {
            let mut program = "under".to_owned();
            let mut ffmpeg = Command::new("ffmpeg");
            let mut input = 3;
            let mut graph = vec![];
            source.append(&mut ffmpeg, &mut input, &mut graph, &mut program);
            assert_eq!(input, 4);
            assert_eq!(program, "s1motionout");
            let args = ffmpeg
                .get_args()
                .map(|arg| arg.to_str().unwrap().to_owned())
                .collect::<Vec<_>>();
            assert_eq!(
                args.iter().filter(|arg| arg.as_str() == "pipe:0").count(),
                1
            );
            (args, graph)
        };
        let (mixed, graph) = command(motion);
        assert!(mixed.windows(2).any(|arg| arg == ["-pixel_format", "rgba"]));
        assert_eq!(
            graph[0],
            "[3:v:0]setsar=1,settb=expr=1/25,setpts=N+2,split=2[s1motionrgb][s1motionrgba]"
        );
        assert_eq!(
            graph[1],
            "[s1motionrgb]format=rgb24,format=yuv420p[s1motionopaque]"
        );
        assert!(graph[3].ends_with("enable='gte(t*25,2-0.25)*lt(t*25,4-0.25)'[s1motionopaqueout]"));
        assert!(graph[4].ends_with("alpha=straight:enable='gte(t*25,5-0.25)*lt(t*25,7-0.25)+gte(t*25,9-0.25)*lt(t*25,11-0.25)'[s1motionout]"));
        let (rgb, graph) = command(MotionSource {
            spans: &motion.spans[..1],
            ..motion
        });
        assert!(rgb.windows(2).any(|arg| arg == ["-pixel_format", "rgb24"]));
        assert_eq!(graph.len(), 2);
        assert_eq!(
            graph[0],
            "[3:v:0]format=yuv420p,setsar=1,settb=expr=1/25,setpts=N+2[s1motion]"
        );
        assert_eq!(graph[1], "[under][s1motion]overlay=shortest=0:format=yuv420:eof_action=pass:repeatlast=0:enable='gte(t*25,2-0.25)*lt(t*25,4-0.25)'[s1motionout]");
        let (rgba, graph) = command(MotionSource {
            spans: &motion.spans[1..],
            ..motion
        });
        assert!(rgba.windows(2).any(|arg| arg == ["-pixel_format", "rgba"]));
        assert_eq!(graph.len(), 2);
        assert_eq!(
            graph[0],
            "[3:v:0]setsar=1,settb=expr=1/25,setpts=N+5,format=yuva420p[s1motionalpha]"
        );
        assert!(graph[1].starts_with("[under][s1motionalpha]"));
    }

    #[test]
    fn opaque_packing_does_not_duplicate_a_frame_or_ignore_cancel_between_chunks() {
        let rgb: Vec<u8> = (0..RGBA_CHUNK_BYTES / 4 * 3 + 15)
            .map(|p| (p % 251) as u8)
            .collect();
        let mut scratch = [7_u8; RGBA_CHUNK_BYTES];
        let stopped = AtomicBool::new(false);
        let mut output = vec![];
        pack_opaque_rgba(&mut output, &rgb, &mut scratch, &stopped).unwrap();
        assert_eq!(output.len(), rgb.len() / 3 * 4);
        assert!(output
            .chunks_exact(4)
            .zip(rgb.chunks_exact(3))
            .all(|(packed, rgb)| &packed[..3] == rgb && packed[3] == 255));
        struct FirstChunk<'a> {
            stop: &'a AtomicBool,
            written: usize,
        }
        impl Write for FirstChunk<'_> {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.written += data.len();
                self.stop.store(true, Ordering::Relaxed);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut sink = FirstChunk {
            stop: &stopped,
            written: 0,
        };
        assert!(pack_opaque_rgba(&mut sink, &rgb, &mut scratch, &stopped).is_err());
        assert_eq!(sink.written, RGBA_CHUNK_BYTES);
    }

    #[test]
    fn rgba_window_counts_empty_gap_bytes_while_old_rgb_cap_is_unchanged() {
        let build = |alpha, next_ms| {
            let mut timeline = Timeline::default();
            timeline.base.width = 2_560;
            timeline.base.height = 1_440;
            timeline.base.fps = 24;
            let scene = animated(&mut timeline, alpha);
            timeline.add_scene_clip(scene, 0, 140, 182).unwrap();
            timeline.add_scene_clip(scene, next_ms, 40, 82).unwrap();
            timeline
        };
        let before = build(true, 3_000);
        let bounded = Plan::from_timeline(&before).unwrap();
        assert_eq!(bounded.motion_source(&before).unwrap().count(), 73);
        let over = build(true, 3_042);
        let error = Plan::from_timeline(&over).err().unwrap().to_string();
        assert!(error.contains("270 млн"));
        let old = build(false, 3_042);
        assert_eq!(
            Plan::from_timeline(&old)
                .unwrap()
                .motion_source(&old)
                .unwrap()
                .count(),
            74
        );
    }
}
