//! Job-local still compositor for the opaque S1 scene lane.
//! A scene document is immutable for a render job. Rasterize each used
//! document revision once at the effective canvas, then hold those pixels
//! through each authored interval without encoding an intermediate movie.

use super::scene3d_stream::{MotionSource, MotionSpan};
use crate::scene3d::SceneId;
use crate::scene3d_motion::{render_scene_rgb_at, SceneTime};
use crate::scene3d_render::mesh_render_work;
use crate::timeline::Timeline;
use anyhow::{ensure, Context, Result};
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;

const MAX_SIDE: u32 = 3_840;
const MAX_CANVAS_PIXELS: u128 = 2_560 * 1_440;
const MAX_RASTER_PIXELS: u128 = 32_000_000;
const MAX_ACTIVE_PIXEL_FRAMES: u128 = 1_000_000_000;
const MAX_MOTION_ACTIVE: u128 = 240_000_000;
const MAX_MOTION_WINDOW: u128 = 360_000_000;
// Additional mesh-specific estimate, independent of the existing pixel/pipe caps.
const MAX_MESH_JOB_WORK: u128 = 1_000_000_000;

const MAX_SKIN_EVAL_FRAMES: u128 = 3_600;
const MAX_SKIN_WEIGHT_SLOTS: u128 = 16_777_216;

struct Raster {
    id: SceneId,
    slots: Vec<usize>,
}

struct Interval {
    start: u64,
    end: u64,
}

pub(super) struct Plan {
    width: u32,
    height: u32,
    fps: u32,
    rasters: Vec<Raster>,
    intervals: Vec<Interval>,
    motion: Vec<MotionSpan>,
}

impl Plan {
    pub(super) fn from_timeline(timeline: &Timeline) -> Result<Self> {
        let (width, height, fps) = (timeline.base.width, timeline.base.height, timeline.base.fps);
        let mut plan = Self {
            width,
            height,
            fps,
            rasters: vec![],
            intervals: vec![],
            motion: vec![],
        };
        let mut raster_slots = BTreeMap::<SceneId, usize>::new();
        let mut pixel_frames = 0_u128;
        let mut motion_pixel_frames = 0_u128;
        let mut mesh_work = 0_u128;
        let mut skin_eval_frames = 0_u128;
        let mut skin_weight_slots = 0_u128;
        let area = u128::from(width) * u128::from(height);
        let mut previous_end = 0;
        for clip in &timeline.scene_clips {
            let start = super::frame(clip.start_ms, fps);
            let end = super::frame(clip.end_ms(), fps);
            if start == end {
                // On the shared frame clock there is no occupied sample.
                continue;
            }
            ensure!(
                end > start && start >= previous_end,
                "Invalid quantized S1 scene interval"
            );
            previous_end = end;
            ensure!(
                width <= MAX_SIDE && height <= MAX_SIDE && area <= MAX_CANVAS_PIXELS,
                "S1 scenes can render natively up to 3,686,400 pixels per frame and 3840 per side; lower the output canvas"
            );
            let doc = timeline
                .scenes3d
                .get(&clip.scene_id)
                .context("S1 clip refers to a missing scene")?;
            pixel_frames += area * u128::from(end - start);
            ensure!(
                pixel_frames <= MAX_ACTIVE_PIXEL_FRAMES,
                "S1 exceeds the one billion active pixel-frame budget; shorten the S1 clips or lower the output canvas/FPS"
            );
            let temporal = doc.has_temporal_content();
            if !raster_slots.contains_key(&doc.id) || temporal {
                let evaluated_frames = if temporal { end - start } else { 1 };
                // Moving instantiated rigs solve each emitted frame.
                // Count a bind once per static raster or animated placement
                // as the one active cache changes; dormant assets cost zero.
                let mut skin_frames = 0u128;
                for (id, rig) in doc.referenced_mesh_rigs() {
                    let count = if doc.rig_pose_is_temporal(id, rig) {
                        u128::from(evaluated_frames)
                    } else {
                        1
                    };
                    let mesh = doc
                        .mesh_assets
                        .get(&id)
                        .context("S1 skin has no mesh asset")?;
                    skin_frames = skin_frames.max(count);
                    skin_weight_slots = skin_weight_slots
                        .saturating_add(count.saturating_mul(4 * mesh.positions.len() as u128));
                }
                skin_eval_frames = skin_eval_frames.saturating_add(skin_frames);
                ensure!(
                    skin_eval_frames <= MAX_SKIN_EVAL_FRAMES && skin_weight_slots <= MAX_SKIN_WEIGHT_SLOTS,
                    "Skinned S1 exceeds 3,600 evaluated frames or 16,777,216 weight slots; shorten its spans, reduce FPS, or simplify the skinned meshes"
                );
                mesh_work = mesh_work.saturating_add(
                    mesh_render_work(doc, width, height)?
                        .saturating_mul(u128::from(evaluated_frames)),
                );
                ensure!(
                    mesh_work <= MAX_MESH_JOB_WORK,
                    "3D mesh composition exceeds the CPU work budget; shorten animated S1 spans or lower resolution/FPS"
                );
            }
            if temporal {
                motion_pixel_frames += area * u128::from(end - start);
                ensure!(
                    motion_pixel_frames <= MAX_MOTION_ACTIVE,
                    "Animated S1 exceeds 240 million active pixel-frames; shorten the animated spans or lower output canvas/FPS"
                );
                plan.motion.push(MotionSpan {
                    clip: *clip,
                    start,
                    end,
                });
                continue;
            }
            let slot = *raster_slots.entry(clip.scene_id).or_insert_with(|| {
                let slot = plan.rasters.len();
                plan.rasters.push(Raster {
                    id: clip.scene_id,
                    slots: vec![],
                });
                slot
            });
            ensure!(
                plan.rasters.len() as u128 * area <= MAX_RASTER_PIXELS,
                "S1 exceeds the 32 million unique scene raster pixels; use fewer distinct scenes or lower the output canvas"
            );
            plan.rasters[slot].slots.push(plan.intervals.len());
            plan.intervals.push(Interval { start, end });
        }
        if let (Some(first), Some(last)) = (plan.motion.first(), plan.motion.last()) {
            ensure!(
                area * u128::from(last.end - first.start) <= MAX_MOTION_WINDOW,
                "Animated S1 spans exceed the 360 million pixel-frame pipe window; bring the animated clips closer, shorten them, or lower output canvas/FPS"
            );
        }
        Ok(plan)
    }

    pub(super) fn input_count(&self) -> usize {
        self.raster_count() + usize::from(!self.motion.is_empty())
    }

    pub(super) fn motion_source<'a>(&'a self, timeline: &'a Timeline) -> Option<MotionSource<'a>> {
        (!self.motion.is_empty()).then_some(MotionSource {
            timeline,
            spans: &self.motion,
            width: self.width,
            height: self.height,
            fps: self.fps,
        })
    }

    pub(super) fn raster_count(&self) -> usize {
        self.rasters.len()
    }

    pub(super) fn stage(
        &self,
        timeline: &Timeline,
        workspace: &Path,
        cancel: &AtomicBool,
        mut on_raster: impl FnMut(),
    ) -> Result<()> {
        for (i, raster) in self.rasters.iter().enumerate() {
            super::check_cancel(cancel)?;
            let doc = timeline
                .scenes3d
                .get(&raster.id)
                .context("S1 scene disappeared")?;
            let rgb =
                render_scene_rgb_at(doc, SceneTime::at_ms(0), self.width, self.height, cancel)
                    .with_context(|| format!("Cannot rasterize S1 scene {:?}", raster.id))?;
            let expected = 3 * self.width as usize * self.height as usize;
            ensure!(rgb.len() == expected, "S1 raster has an invalid RGB layout");
            let file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(workspace.join(name(i)))
                .context("Cannot reserve a private S1 raster")?;
            let mut out = BufWriter::new(file);
            write!(out, "P6\n{} {}\n255\n", self.width, self.height)
                .context("Cannot write S1 raster header")?;
            for chunk in rgb.chunks(64 * 1024) {
                super::check_cancel(cancel)?;
                out.write_all(chunk)
                    .context("Cannot write private S1 raster")?;
            }
            out.flush().context("Cannot finish private S1 raster")?;
            super::check_cancel(cancel)?;
            on_raster();
        }
        Ok(())
    }

    /// S1 is opaque above composed V1/V2, before Impact and text. Every
    /// secondary has a finite frame count on the exact shared project clock.
    /// No secondary label is added to the audio graph.
    pub(super) fn append(
        &self,
        command: &mut Command,
        next_input: &mut usize,
        graph: &mut Vec<String>,
        picture: &mut String,
    ) {
        let fps = self.fps;
        for (i, raster) in self.rasters.iter().enumerate() {
            let input = *next_input;
            *next_input += 1;
            command
                .args([
                    "-protocol_whitelist",
                    "file",
                    "-format_whitelist",
                    "image2",
                    "-f",
                    "image2",
                    "-pattern_type",
                    "none",
                    "-framerate",
                    &fps.to_string(),
                    "-c:v",
                    "ppm",
                    "-threads",
                    "1",
                    "-max_pixels",
                    &MAX_CANVAS_PIXELS.to_string(),
                    "-i",
                ])
                .arg(name(i));
            let labels = raster
                .slots
                .iter()
                .map(|slot| format!("[s1raw{slot}]"))
                .collect::<String>();
            let split = if raster.slots.len() > 1 {
                format!(",split={}", raster.slots.len())
            } else {
                String::new()
            };
            graph.push(format!(
                "[{input}:v:0]format=yuv420p,setsar=1{split}{labels}"
            ));
        }
        for (i, interval) in self.intervals.iter().enumerate() {
            let (start, end) = (interval.start, interval.end);
            let frames = end - start;
            graph.push(format!(
                "[s1raw{i}]tpad=stop_mode=clone:stop={},trim=end_frame={frames},\
                 settb=expr=1/{fps},setpts=N+{start}[s1hold{i}]",
                frames - 1
            ));
            // The quarter-frame guard only avoids floating-point rounding in
            // FFmpeg's enable clock; integer interval ownership is unchanged.
            let output = format!("s1out{i}");
            graph.push(format!(
                "[{picture}][s1hold{i}]overlay=shortest=0:format=yuv420:eof_action=pass:repeatlast=0:\
                 enable='gte(t*{fps},{start}-0.25)*lt(t*{fps},{end}-0.25)'[{output}]"
            ));
            *picture = output;
        }
    }
}

fn name(i: usize) -> String {
    format!("s1-scene-{i:02}.ppm")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export_settings::{ExportSettings, VideoRate};
    use crate::media::{command, MediaTools};
    use std::{fs, path::PathBuf};

    fn flat(timeline: &mut Timeline, name: &str, rgb: [u8; 3]) -> SceneId {
        let id = timeline.new_scene_3d(name.into()).unwrap();
        let mut scene = timeline.scenes3d[&id].clone();
        scene.objects.clear();
        scene.background = rgb;
        timeline.update_scene_3d(id, scene).unwrap();
        id
    }

    fn ffmpeg(command: &mut Command) -> Vec<u8> {
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{command:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn pixels(tools: &MediaTools, path: &Path) -> Vec<u8> {
        ffmpeg(
            command(tools.ffmpeg())
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-filter_threads",
                    "1",
                    "-threads",
                    "1",
                    "-i",
                ])
                .arg(path)
                .args([
                    "-map",
                    "0:v:0",
                    "-an",
                    "-vf",
                    "scale=2:2,format=rgb24",
                    "-fps_mode",
                    "passthrough",
                    "-f",
                    "rawvideo",
                    "-c:v",
                    "rawvideo",
                    "-threads:v",
                    "1",
                    "pipe:1",
                ]),
        )
    }

    fn sound(tools: &MediaTools, path: &Path) -> Vec<u8> {
        ffmpeg(
            command(tools.ffmpeg())
                .args(["-nostdin", "-v", "error", "-i"])
                .arg(path)
                .args([
                    "-map",
                    "0:a:0",
                    "-f",
                    "s16le",
                    "-c:a",
                    "pcm_s16le",
                    "pipe:1",
                ]),
        )
    }

    fn export(tools: &MediaTools, timeline: &Timeline, output: &Path) -> Result<()> {
        let mut settings = ExportSettings::from_timeline(timeline);
        settings.video_rate = VideoRate::Crf(0);
        super::super::render_with_settings(tools, timeline, output, &settings, |_| {})
    }

    #[test]
    fn one_rgb_still_per_document_and_exact_composed_intervals_at_24_60_120() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for S1 tests");
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("Ordinary V1 and PCM source.mkv");
        ffmpeg(
            command(tools.ffmpeg())
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-filter_threads",
                    "1",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=white:size=128x72:rate=120:duration=1",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=f=507:r=48000:d=1",
                    "-map",
                    "0:v:0",
                    "-map",
                    "1:a:0",
                    "-c:v",
                    "ffv1",
                    "-threads:v",
                    "1",
                    "-c:a",
                    "pcm_s16le",
                ])
                .arg(&source),
        );
        for fps in [24, 60, 120] {
            let mut timeline = Timeline::default();
            timeline.base.width = 128;
            timeline.base.height = 72;
            timeline.base.fps = fps;
            timeline
                .append_video(tools.probe(&source).unwrap())
                .unwrap();
            let baseline = dir.path().join(format!("baseline-{fps}.mp4"));
            export(&tools, &timeline, &baseline).unwrap();
            let first = flat(&mut timeline, "Red", [244, 12, 12]);
            let second = flat(&mut timeline, "Blue", [12, 12, 244]);
            // Same red asset on two different source trims. The S1 V1
            // milestone is a static editable scene, not a time simulation.
            timeline.add_scene_clip(first, 101, 200, 406).unwrap();
            timeline.add_scene_clip(second, 307, 10, 195).unwrap();
            timeline.add_scene_clip(first, 600, 982, 1181).unwrap();
            let plan = Plan::from_timeline(&timeline).unwrap();
            assert_eq!(plan.raster_count(), 2);
            let held = tempfile::tempdir_in(dir.path()).unwrap();
            let mut rasterized = 0;
            plan.stage(&timeline, held.path(), &AtomicBool::new(false), || {
                rasterized += 1
            })
            .unwrap();
            assert_eq!(rasterized, 2);
            assert_eq!(fs::read_dir(held.path()).unwrap().count(), 2);
            let ppm = fs::read(held.path().join(name(0))).unwrap();
            assert!(ppm.starts_with(b"P6\n128 72\n255\n"));
            assert_eq!(ppm.len(), b"P6\n128 72\n255\n".len() + 128 * 72 * 3);
            drop(held);

            let result = dir.path().join(format!("scene-{fps}.mp4"));
            export(&tools, &timeline, &result).unwrap();
            let expected = pixels(&tools, &baseline);
            let compared = pixels(&tools, &result);
            assert_eq!(expected.len(), fps as usize * 12);
            assert_eq!(compared.len(), expected.len());
            let frame = |ms| ((ms * u64::from(fps) + 500) / 1000) as usize;
            for (i, (actual, original)) in compared
                .chunks_exact(12)
                .zip(expected.chunks_exact(12))
                .enumerate()
            {
                if (frame(101)..frame(307)).contains(&i) || (frame(600)..frame(799)).contains(&i) {
                    assert!(
                        actual[0] > 225 && actual[1] < 30 && actual[2] < 30,
                        "{fps} fps: red at {i}: {actual:?}"
                    );
                } else if (frame(307)..frame(492)).contains(&i) {
                    assert!(
                        actual[2] > 225 && actual[0] < 30 && actual[1] < 30,
                        "{fps} fps: blue at {i}: {actual:?}"
                    );
                } else {
                    assert_eq!(actual, original, "{fps} fps: background at {i}");
                }
            }
            let original = sound(&tools, &baseline);
            assert!(original.iter().any(|b| *b != 0));
            assert_eq!(
                sound(&tools, &result),
                original,
                "{fps} fps: decoded stereo PCM"
            );
        }
    }

    #[test]
    fn scene_only_native_1440_has_black_lead_in_silent_audio_and_no_smaller_raster() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for S1 tests");
        let dir = tempfile::tempdir().unwrap();
        let mut timeline = Timeline::default();
        timeline.base.width = 2_560;
        timeline.base.height = 1_440;
        timeline.base.fps = 120;
        let scene = timeline
            .new_scene_3d("Render at the native canvas".into())
            .unwrap();
        timeline.add_scene_clip(scene, 17, 0, 25).unwrap();
        let output = dir.path().join("native scene only.mp4");
        export(&tools, &timeline, &output).unwrap();
        let probe = tools
            .ffmpeg()
            .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
        let metadata: serde_json::Value = serde_json::from_slice(&ffmpeg(
            command(&probe)
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "stream=width,height,time_base:frame=best_effort_timestamp",
                    "-of",
                    "json",
                ])
                .arg(&output),
        ))
        .unwrap();
        assert_eq!(metadata["streams"][0]["width"], 2_560);
        assert_eq!(metadata["streams"][0]["height"], 1_440);
        assert_eq!(metadata["streams"][0]["time_base"], "1/120");
        let frames: Vec<_> = metadata["frames"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["best_effort_timestamp"].as_u64().unwrap())
            .collect();
        assert_eq!(frames, [0, 1, 2, 3, 4]);
        let visible = pixels(&tools, &output);
        assert!(
            visible[..24].iter().all(|p| *p <= 4),
            "leading S1 gap must decode black: {:?}",
            &visible[..24]
        );
        assert!(visible[24..].iter().any(|p| *p > 20));
        assert!(sound(&tools, &output).iter().all(|s| *s == 0));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn rejects_high_canvas_and_pixel_frame_budget_before_start_or_publish() {
        let tools = MediaTools::discover().expect("FFmpeg/FFprobe are required for S1 tests");
        let dir = tempfile::tempdir().unwrap();
        let mut timeline = Timeline::default();
        let scene = timeline
            .new_scene_3d("Stage resource budget".into())
            .unwrap();
        timeline.add_scene_clip(scene, 0, 0, 3_000).unwrap();
        timeline.base.fps = 120;
        let output: PathBuf = dir.path().join("existing.mp4");
        fs::write(&output, b"preserve exactly").unwrap();
        for (w, h, expected) in [(3_840, 2_160, "3,686,400"), (2_560, 1_440, "one billion")] {
            timeline.base.width = w;
            timeline.base.height = h;
            let error = export(&tools, &timeline, &output).unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
            assert_eq!(fs::read(&output).unwrap(), b"preserve exactly");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }
}
