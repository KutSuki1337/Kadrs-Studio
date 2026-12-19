//! Job-local still compositor for the S1 scene lane.
//! A scene document is immutable for a render job. Rasterize each used
//! document revision once at the effective canvas, then hold those pixels
//! through each authored interval without encoding an intermediate movie.
//! Opaque and animated production routes stay separate from straight alpha.

use super::scene3d_stream::{MotionSource, MotionSpan};
use crate::scene3d::SceneId;
use crate::scene3d_motion::{render_scene_rgb_at, render_scene_rgba_at, SceneTime};
use crate::scene3d_render::{mesh_render_work, render_scene_rgba};
use crate::timeline::Timeline;
use anyhow::{ensure, Context, Result};
use std::collections::{btree_map::Entry, BTreeMap};
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;

const MAX_SIDE: u32 = 3_840;
const MAX_CANVAS_PIXELS: u128 = 2_560 * 1_440;
const MAX_RASTER_PIXELS: u128 = 32_000_000;
const MAX_STATIC_PAYLOAD_BYTES: u128 = 96_000_000;
const MAX_ACTIVE_PIXEL_FRAMES: u128 = 1_000_000_000;
const MAX_MOTION_ACTIVE: u128 = 240_000_000;
const MAX_MOTION_WINDOW: u128 = 360_000_000;
// Same 1,080,000,000-byte window as legacy RGB, including any gaps.
const MAX_RGBA_MOTION_WINDOW: u128 = 270_000_000;
// Additional mesh-specific estimate, independent of the existing pixel/pipe caps.
const MAX_MESH_JOB_WORK: u128 = 1_000_000_000;

const MAX_SKIN_EVAL_FRAMES: u128 = 3_600;
const MAX_SKIN_WEIGHT_SLOTS: u128 = 16_777_216;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RasterFormat {
    Ppm,
    Pam,
}

impl RasterFormat {
    fn channels(self) -> usize {
        match self {
            Self::Ppm => 3,
            Self::Pam => 4,
        }
    }

    fn codec(self) -> &'static str {
        match self {
            Self::Ppm => "ppm",
            Self::Pam => "pam",
        }
    }

    fn filename(self, i: usize) -> String {
        format!("s1-scene-{i:02}.{}", self.codec())
    }
}

struct Raster {
    id: SceneId,
    format: RasterFormat,
    slots: Vec<usize>,
}

struct Interval {
    start: u64,
    end: u64,
    straight_alpha: bool,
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
        let mut static_payload = 0_u128;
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
            // The motion pipe must never silently discard a requested A.
            ensure!(
                !doc.transparent_background || doc.supports_transparent_background(),
                "Эта 3D-сцена не поддерживает прозрачный фон S1"
            );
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
                // Storage v60 counts authored camera/object keys. The
                // actual timed renderer also owns active imported rig motion.
                plan.motion.push(MotionSpan {
                    clip: *clip,
                    start,
                    end,
                    straight_alpha: doc.transparent_background,
                });
                continue;
            }
            let format = if doc.transparent_background {
                RasterFormat::Pam
            } else {
                RasterFormat::Ppm
            };
            let slot = match raster_slots.entry(clip.scene_id) {
                Entry::Occupied(entry) => *entry.get(),
                Entry::Vacant(entry) => {
                    let slot = plan.rasters.len();
                    ensure!(
                        (slot as u128 + 1) * area <= MAX_RASTER_PIXELS,
                        "S1 exceeds the 32 million unique scene raster pixels; use fewer distinct scenes or lower the output canvas"
                    );
                    static_payload += area * format.channels() as u128;
                    ensure!(
                        static_payload <= MAX_STATIC_PAYLOAD_BYTES,
                        "Статичные сцены S1 превышают 96 МБ растров: уменьшите холст или число разных сцен"
                    );
                    plan.rasters.push(Raster {
                        id: clip.scene_id,
                        format,
                        slots: vec![],
                    });
                    *entry.insert(slot)
                }
            };
            plan.rasters[slot].slots.push(plan.intervals.len());
            plan.intervals.push(Interval {
                start,
                end,
                straight_alpha: format == RasterFormat::Pam,
            });
        }
        if let (Some(first), Some(last)) = (plan.motion.first(), plan.motion.last()) {
            let window = area * u128::from(last.end - first.start);
            if plan.motion.iter().any(|span| span.straight_alpha) {
                ensure!(
                    window <= MAX_RGBA_MOTION_WINDOW,
                    "Окно анимированных S1 с прозрачностью превышает 270 млн пиксель-кадров RGBA; сблизьте клипы или уменьшите холст либо частоту кадров"
                );
            } else {
                ensure!(
                    window <= MAX_MOTION_WINDOW,
                    "Animated S1 spans exceed the 360 million pixel-frame pipe window; bring the animated clips closer, shorten them, or lower output canvas/FPS"
                );
            }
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
            let pixels = match raster.format {
                RasterFormat::Ppm => {
                    render_scene_rgb_at(doc, SceneTime::at_ms(0), self.width, self.height, cancel)
                }
                // A zero-motion or uninstanced rig still owns its authored
                // v61 asset. Use the evaluated bind raster, never raw skin
                // coordinates. The existing v59 unrigged path is unchanged.
                RasterFormat::Pam if doc.has_rigged_transparent_background() => {
                    render_scene_rgba_at(doc, SceneTime::at_ms(0), self.width, self.height, cancel)
                }
                RasterFormat::Pam => render_scene_rgba(doc, self.width, self.height, cancel),
            }
            .with_context(|| format!("Cannot rasterize S1 scene {:?}", raster.id))?;
            let expected = raster.format.channels() * self.width as usize * self.height as usize;
            ensure!(
                pixels.len() == expected,
                "S1 raster has an invalid pixel layout"
            );
            super::check_cancel(cancel)?;
            let file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(workspace.join(raster.format.filename(i)))
                .context("Cannot reserve a private S1 raster")?;
            let mut out = BufWriter::new(file);
            match raster.format {
                RasterFormat::Ppm => write!(out, "P6\n{} {}\n255\n", self.width, self.height),
                RasterFormat::Pam => write!(
                    out,
                    "P7\nWIDTH {}\nHEIGHT {}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n",
                    self.width, self.height
                ),
            }
            .context("Cannot write S1 raster header")?;
            for chunk in pixels.chunks(64 * 1024) {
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

    /// S1 is above composed V1/V2, before Impact and text. Every secondary
    /// has a finite frame count on the exact shared project clock. The PAM
    /// branch keeps straight alpha until this overlay; only the secondary is
    /// converted to YUVA420. With 4:2:0, edge cells can share chroma samples.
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
                    raster.format.codec(),
                    "-threads",
                    "1",
                    "-max_pixels",
                    &MAX_CANVAS_PIXELS.to_string(),
                    "-i",
                ])
                .arg(raster.format.filename(i));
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
            let format = match raster.format {
                RasterFormat::Ppm => "yuv420p",
                RasterFormat::Pam => "yuva420p",
            };
            graph.push(format!(
                "[{input}:v:0]format={format},setsar=1{split}{labels}"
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
            let alpha = if interval.straight_alpha {
                "alpha=straight:"
            } else {
                ""
            };
            graph.push(format!(
                "[{picture}][s1hold{i}]overlay=shortest=0:format=yuv420:eof_action=pass:repeatlast=0:\
                 {alpha}enable='gte(t*{fps},{start}-0.25)*lt(t*{fps},{end}-0.25)'[{output}]"
            ));
            *picture = output;
        }
    }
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
            let ppm = fs::read(held.path().join(RasterFormat::Ppm.filename(0))).unwrap();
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

    fn make_transparent(timeline: &mut Timeline, id: SceneId) {
        let mut scene = timeline.scenes3d[&id].clone();
        scene.transparent_background = true;
        timeline.update_scene_3d(id, scene).unwrap();
    }

    #[test]
    fn transparent_scene_has_one_tight_pam_for_two_plain_intervals_and_keeps_opaque_ppm() {
        let mut timeline = Timeline::default();
        timeline.base.width = 128;
        timeline.base.height = 72;
        timeline.base.fps = 24;
        let transparent = flat(&mut timeline, "Uncovered camera", [122, 33, 241]);
        make_transparent(&mut timeline, transparent);
        let opaque = flat(&mut timeline, "Legacy RGB", [191, 55, 33]);
        timeline.add_scene_clip(transparent, 0, 40, 165).unwrap();
        timeline.add_scene_clip(opaque, 125, 10, 135).unwrap();
        timeline.add_scene_clip(transparent, 250, 400, 525).unwrap();
        let plan = Plan::from_timeline(&timeline).unwrap();
        assert_eq!(plan.input_count(), 2);
        assert!(plan.motion_source(&timeline).is_none());
        let staging = tempfile::tempdir().unwrap();
        let mut rasterized = 0;
        plan.stage(&timeline, staging.path(), &AtomicBool::new(false), || {
            rasterized += 1
        })
        .unwrap();
        assert_eq!(rasterized, 2);
        assert_eq!(fs::read_dir(staging.path()).unwrap().count(), 2);
        let pam = fs::read(staging.path().join("s1-scene-00.pam")).unwrap();
        let header = b"P7\nWIDTH 128\nHEIGHT 72\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n";
        assert_eq!(&pam[..header.len()], header);
        let pixels = &pam[header.len()..];
        assert_eq!(pixels.len(), 128 * 72 * 4);
        assert!(pixels.iter().all(|&x| x == 0));
        let ppm = fs::read(staging.path().join("s1-scene-01.ppm")).unwrap();
        let header = b"P6\n128 72\n255\n";
        assert_eq!(&ppm[..header.len()], header);
        assert!(ppm[header.len()..]
            .chunks_exact(3)
            .all(|p| p == [191, 55, 33]));

        let mut child = Command::new("ffmpeg");
        let mut next = 4;
        let mut graph = vec![];
        let mut picture = "existing-underlay".to_owned();
        plan.append(&mut child, &mut next, &mut graph, &mut picture);
        assert_eq!(next, 6);
        assert_eq!(picture, "s1out2");
        let argv = child
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            argv.windows(2)
                .filter(|pair| pair[0] == "-protocol_whitelist")
                .count(),
            2
        );
        assert_eq!(
            argv.windows(2)
                .filter(|pair| *pair == ["-protocol_whitelist", "file"])
                .count(),
            2
        );
        assert!(argv.windows(2).any(|p| p == ["-c:v", "pam"]));
        assert!(argv.windows(2).any(|p| p == ["-c:v", "ppm"]));
        assert_eq!(
            graph[0],
            "[4:v:0]format=yuva420p,setsar=1,split=2[s1raw0][s1raw2]"
        );
        assert_eq!(graph[1], "[5:v:0]format=yuv420p,setsar=1[s1raw1]");
        assert!(graph[2].contains("setpts=N+0"));
        assert!(graph[4].contains("setpts=N+3"));
        assert!(graph[6].contains("setpts=N+6"));
        assert!(graph[3].contains("alpha=straight:enable='gte(t*24,0-0.25)*lt(t*24,3-0.25)'"));
        assert_eq!(graph[5], "[s1out0][s1hold1]overlay=shortest=0:format=yuv420:eof_action=pass:repeatlast=0:enable='gte(t*24,3-0.25)*lt(t*24,6-0.25)'[s1out1]");
        assert!(graph[7].contains("alpha=straight:enable='gte(t*24,6-0.25)*lt(t*24,9-0.25)'"));

        let canceled = tempfile::tempdir().unwrap();
        assert!(plan
            .stage(
                &timeline,
                canceled.path(),
                &AtomicBool::new(true),
                || panic!("canceled stage")
            )
            .is_err());
        assert_eq!(fs::read_dir(canceled.path()).unwrap().count(), 0);
    }

    #[test]
    fn mixed_static_raster_payload_counts_both_formats_and_only_unique_scenes() {
        let mut timeline = Timeline::default();
        timeline.base.width = 2_560;
        timeline.base.height = 1_440;
        timeline.base.fps = 24;
        let scenes: Vec<_> = (0..7)
            .map(|i| {
                let id = flat(&mut timeline, &format!("Budget {i}"), [1, 2, 3]);
                if i < 5 {
                    make_transparent(&mut timeline, id);
                }
                timeline.add_scene_clip(id, 50 * i, 0, 50).unwrap();
                id
            })
            .collect();
        // 5×4+2×3 bytes per pixel = 95,846,400 total. Another placement
        // of a used scene needs no private raster. No actual large allocation.
        timeline.add_scene_clip(scenes[0], 350, 50, 100).unwrap();
        let accepted = Plan::from_timeline(&timeline).unwrap();
        assert_eq!(accepted.raster_count(), 7);
        assert_eq!(accepted.intervals.len(), 8);
        make_transparent(&mut timeline, scenes[5]);
        // 6×4+1×3 = 99,532,800 bytes but still only 25,804,800 unique pixels.
        assert!(Plan::from_timeline(&timeline)
            .err()
            .unwrap()
            .to_string()
            .contains("96 МБ"));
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
