//! Real MP4 pixel/count/clock oracle for the first Temporal Brush. The
//! authored images carry native source-frame IDs, a moving foreground bar,
//! and separate time-varying background/chroma. No production brush planner,
//! geometry helper or donor selector is used to calculate the expectations.
use anyhow::{anyhow, ensure, Context, Result};
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    media::MediaTools,
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

const W: usize = 256;
const H: usize = 144;
const SH: usize = 96;
const PAD: usize = (H - SH) / 2;
const NATIVE_FPS: usize = 120;
const SOURCE_FRAMES: usize = 2 * NATIVE_FPS;
const Y: usize = W * H;
const FRAME_BYTES: usize = Y * 3 / 2;
const SOURCE_Y: usize = W * SH;
const CODE_X: usize = 121;
const CODE_ROW: usize = PAD + 71;
const CELL: usize = 10;
const INNER_X: usize = 52;
const INNER_CELL: usize = 3;
const INNER_ROW: usize = PAD + 16;
const TRIM_IN: usize = 250;
const TRIM_OUT: usize = 1_250;

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut command = Command::new(tools.ffmpeg());
    command.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-filter_threads",
        "1",
    ]);
    command
}

fn run(command: &mut Command) -> Result<Output> {
    let output = command
        .output()
        .with_context(|| format!("starting {command:?}"))?;
    ensure!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn plane_y(index: usize, scene_b: bool) -> u8 {
    if scene_b {
        (190 - index * 2 / 3) as u8
    } else {
        (45 + index * 3 / 4) as u8
    }
}

fn plane_uv(index: usize, scene_b: bool) -> (u8, u8) {
    if scene_b {
        ((169 - index / 3) as u8, (89 + index / 4) as u8)
    } else {
        ((87 + index / 3) as u8, (171 - index / 4) as u8)
    }
}

fn bar_x(index: usize, scene_b: bool) -> usize {
    48 + (index / 5 % 8) * 5 + 2 * usize::from(scene_b)
}

fn bar_y(index: usize) -> u8 {
    (232 - (index / 8 % 8) * 5) as u8
}

fn make_source(tools: &MediaTools, output: &Path, scene_b: bool) -> Result<()> {
    let mut child = ffmpeg(tools)
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            "256x96",
            "-framerate",
            "120",
            "-i",
            "pipe:0",
            "-map",
            "0:v:0",
            "-an",
            "-c:v",
            "libx264",
            "-crf",
            "0",
            "-preset",
            "ultrafast",
            "-bf",
            "0",
            "-threads:v",
            "1",
            "-video_track_timescale",
            "120000",
        ])
        .arg(output)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let result = (|| -> Result<()> {
        let mut writer = child
            .stdin
            .take()
            .context("missing raw synthetic source pipe")?;
        let mut frame = vec![0_u8; SOURCE_Y * 3 / 2];
        for index in 0..SOURCE_FRAMES {
            frame[..SOURCE_Y].fill(plane_y(index, scene_b));
            let (u, v) = plane_uv(index, scene_b);
            frame[SOURCE_Y..SOURCE_Y * 5 / 4].fill(u);
            frame[SOURCE_Y * 5 / 4..].fill(v);
            let x = bar_x(index, scene_b);
            for y in 29..49 {
                frame[y * W + x..y * W + x + 12].fill(bar_y(index));
            }
            // A second source-ID barcode lies within the inner mask. Its
            // contrast permits reading the exact donor ID even at B's 72%
            // blend, unlike almost-equal neighboring gray plate levels.
            for bit in 0..8 {
                let x = INNER_X + bit * INNER_CELL;
                let luma = if (index >> bit) & 1 == 1 { 219 } else { 32 };
                for y in 13..20 {
                    frame[y * W + x..y * W + x + INNER_CELL].fill(luma);
                }
            }
            // Two guards around a scene bit, 8-bit little-endian source ID,
            // and inverted scene bit. These pixels never lie under a brush.
            for cell in 0..12 {
                let bit = match cell {
                    0 => true,
                    1 => scene_b,
                    2..=9 => (index >> (cell - 2)) & 1 == 1,
                    10 => !scene_b,
                    _ => false,
                };
                let x = CODE_X + cell * CELL;
                for y in 62..80 {
                    frame[y * W + x..y * W + x + CELL].fill(if bit { 222 } else { 23 });
                }
            }
            writer.write_all(&frame)?;
        }
        Ok(())
    })();
    let status = child.wait_with_output()?;
    ensure!(
        status.status.success(),
        "source encode: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    result
}

fn sequence(tools: &MediaTools, a: &Path, b: &Path) -> Result<(Timeline, Timeline)> {
    let mut edited = Timeline::default();
    edited.base.width = W as u32;
    edited.base.height = H as u32;
    edited.base.fps = 30;
    let clip_a = edited.append_video(tools.probe(a)?)?;
    let clip_b = edited.append_video(tools.probe(b)?)?;
    edited.set_temporal_strokes(
        clip_a,
        vec![TemporalStroke {
            id: 101,
            // Absolute source PTS. A non-frame-aligned activation forces ceil
            // at every output cadence; the deactivation is exactly 3/4 second
            // into the *trimmed* clip. Author a future Freeze point first.
            start_ms: 501,
            end_ms: 1_000,
            mode: TemporalMode::Freeze { anchor_ms: 1_550 },
            points: vec![BrushPoint { x: 0.25, y: 0.3125 }],
            radius: 0.25,
            feather: 0.50,
            strength: 1.0,
        }],
    )?;
    edited.set_temporal_strokes(
        clip_b,
        vec![TemporalStroke {
            id: 102,
            start_ms: TRIM_IN as u64,
            end_ms: 1_000,
            mode: TemporalMode::Delay { delay_ms: 250 },
            points: vec![
                BrushPoint { x: 0.25, y: 0.3125 },
                BrushPoint { x: 0.34, y: 0.3125 },
            ],
            radius: 0.25,
            feather: 0.50,
            strength: 0.72,
        }],
    )?;
    // Shorten both sources after storing the strokes. A's anchor is now past
    // OUT and must select its final visible frame, never B or hidden media.
    for index in 0..2 {
        edited.base.trim(index, TRIM_IN as u64, TRIM_OUT as u64)?;
    }
    edited.repair_transitions();
    edited.validate()?;
    ensure!(
        edited.duration_ms() == 2_000,
        "brush metadata changed cut duration"
    );
    let mut clean = edited.clone();
    clean.set_temporal_strokes(clip_a, Vec::new())?;
    clean.set_temporal_strokes(clip_b, Vec::new())?;
    Ok((clean, edited))
}

fn number(value: &Value) -> Result<i128> {
    if let Some(v) = value.as_str() {
        Ok(v.parse()?)
    } else {
        value
            .as_i64()
            .map(i128::from)
            .ok_or_else(|| anyhow!("expected FFprobe integer, got {value}"))
    }
}

fn verify_clock(tools: &MediaTools, path: &Path, fps: usize) -> Result<()> {
    let sibling = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let executable = if sibling.is_file() {
        sibling.as_os_str()
    } else {
        std::ffi::OsStr::new("ffprobe")
    };
    let probe = |mode: &str, fields: &str| -> Result<Value> {
        let out = run(Command::new(executable)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                mode,
                "-show_entries",
                fields,
                "-of",
                "json",
            ])
            .arg(path))?;
        Ok(serde_json::from_slice(&out.stdout)?)
    };
    let streams = probe(
        "-show_streams",
        "stream=time_base,r_frame_rate,avg_frame_rate,duration_ts,nb_frames,width,height",
    )?;
    let stream = &streams["streams"][0];
    ensure!(
        stream["r_frame_rate"] == format!("{fps}/1")
            && stream["avg_frame_rate"] == format!("{fps}/1")
    );
    ensure!(number(&stream["width"])? == W as i128 && number(&stream["height"])? == H as i128);
    ensure!(number(&stream["nb_frames"])? == (2 * fps) as i128);
    let time_base = stream["time_base"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("missing stream time base")?;
    let (a, b) = (time_base.0.parse::<i128>()?, time_base.1.parse::<i128>()?);
    ensure!(
        a > 0 && b > 0 && number(&stream["duration_ts"])? * a == 2 * b,
        "not an exact two-second clock: {stream}"
    );
    let frames = probe("-show_frames", "frame=pts,best_effort_timestamp")?;
    let decoded = frames["frames"].as_array().context("missing frame list")?;
    let packets = probe("-show_packets", "packet=pts")?;
    let mut pts: Vec<i128> = packets["packets"]
        .as_array()
        .context("missing packet list")?
        .iter()
        .map(|p| number(&p["pts"]))
        .collect::<Result<_>>()?;
    pts.sort_unstable();
    ensure!(decoded.len() == 2 * fps && pts.len() == decoded.len());
    for (i, (frame, packet)) in decoded.iter().zip(pts).enumerate() {
        for tick in [
            number(&frame["pts"])?,
            number(&frame["best_effort_timestamp"])?,
            packet,
        ] {
            ensure!(
                tick * a * fps as i128 == i as i128 * b,
                "{fps} fps frame {i}: incorrect presentation PTS {tick} × {a}/{b}"
            );
        }
    }
    Ok(())
}

fn decode(tools: &MediaTools, path: &Path, fps: usize) -> Result<Vec<u8>> {
    verify_clock(tools, path, fps)?;
    let raw = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "yuv420p",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?
    .stdout;
    ensure!(raw.len() == 2 * fps * FRAME_BYTES);
    Ok(raw)
}

struct Frame<'a>(&'a [u8]);

impl<'a> Frame<'a> {
    fn at(raw: &'a [u8], index: usize) -> Self {
        Self(&raw[index * FRAME_BYTES..(index + 1) * FRAME_BYTES])
    }

    fn y(&self, x: usize, y: usize) -> f64 {
        f64::from(self.0[y * W + x])
    }

    fn uv(&self, x: usize, y: usize) -> (f64, f64) {
        let at = (y / 2) * (W / 2) + x / 2;
        (f64::from(self.0[Y + at]), f64::from(self.0[Y * 5 / 4 + at]))
    }

    fn spot(&self, x: usize, y: usize) -> f64 {
        (self.y(x, y) + self.y(x + 1, y) + self.y(x, y + 1) + self.y(x + 1, y + 1)) / 4.0
    }

    fn inner_code(&self) -> Result<usize> {
        let mut code = 0;
        for bit in 0..8 {
            let y = self.spot(INNER_X + bit * INNER_CELL + 1, INNER_ROW);
            ensure!(y < 105.0 || y > 148.0, "ambiguous donor ID bit {bit}: {y}");
            code |= usize::from(y > 148.0) << bit;
        }
        Ok(code)
    }

    fn code(&self) -> Result<(bool, usize)> {
        let mut bits = [false; 12];
        for (i, bit) in bits.iter_mut().enumerate() {
            let code = self.spot(CODE_X + CELL * i + CELL / 2, CODE_ROW);
            ensure!(
                code <= 48.0 || code >= 191.0,
                "unreadable barcode cell {i}: {code}"
            );
            *bit = code >= 191.0;
        }
        ensure!(
            bits[0] && !bits[11] && bits[1] != bits[10],
            "source frame ID guards damaged"
        );
        let index = bits[2..10]
            .iter()
            .enumerate()
            .fold(0, |acc, (i, &v)| acc | (usize::from(v) << i));
        Ok((bits[1], index))
    }
}

fn check_mix(
    plane: &str,
    fps: usize,
    frame: usize,
    current: f64,
    donor: f64,
    actual: f64,
    weight: f64,
    tolerance: f64,
) -> Result<()> {
    let expected = current + weight * (donor - current);
    ensure!(
        (expected - actual).abs() <= tolerance,
        "{fps} fps frame {frame} {plane}: got {actual:.2}, expected {expected:.2} (unpainted {current:.2}, donor {donor:.2}, weight {weight})"
    );
    Ok(())
}

#[test]
fn absolute_source_freeze_and_delay_respect_trim_feather_and_native_24_60_120_clock() -> Result<()>
{
    let tools = MediaTools::discover().context("FFmpeg/FFprobe required for brush pixel oracle")?;
    let dir = tempfile::tempdir()?;
    let a = dir.path().join("scene A.mp4");
    let b = dir.path().join("scene B.mp4");
    make_source(&tools, &a, false)?;
    make_source(&tools, &b, true)?;
    let (clean, paint) = sequence(&tools, &a, &b)?;
    for fps in [24_usize, 60, 120] {
        let settings = ExportSettings {
            width: W as u32,
            height: H as u32,
            fps: fps as u32,
            video_rate: VideoRate::Crf(4),
            audio_kbps: 96,
        };
        let plain_path = dir.path().join(format!("reference-{fps}.mp4"));
        let paint_path = dir.path().join(format!("brush-{fps}.mp4"));
        render_with_settings(&tools, &clean, &plain_path, &settings, |_| {})
            .with_context(|| format!("unpainted {fps} fps render"))?;
        render_with_settings(&tools, &paint, &paint_path, &settings, |_| {})
            .with_context(|| format!("painted {fps} fps render"))?;
        let plain = decode(&tools, &plain_path, fps)?;
        let edit = decode(&tools, &paint_path, fps)?;
        let mut previous = [None; 2];
        let mut flags = [0; 5];
        for frame in 0..2 * fps {
            let local = frame % fps;
            let is_b = frame >= fps;
            let current = Frame::at(&plain, frame);
            let actual = Frame::at(&edit, frame);
            let (scene, source_id) = current.code()?;
            ensure!(
                scene == is_b && actual.code()? == (scene, source_id),
                "{fps} fps frame {frame} altered an outside-mask source code"
            );
            let ideal = NATIVE_FPS * TRIM_IN / 1_000 + local * NATIVE_FPS / fps;
            ensure!(
                source_id == ideal,
                "{fps} fps frame {frame}/local {local}: auth source ID {source_id} not at {ideal}"
            );
            if let Some(prior) = previous[usize::from(is_b)] {
                ensure!(
                    source_id > prior,
                    "{fps} fps source progression duplicated/reversed before brush"
                );
            }
            previous[usize::from(is_b)] = Some(source_id);
            ensure!(
                (current.spot(110, 45) - f64::from(plane_y(source_id, is_b))).abs() <= 4.0,
                "baseline plate does not match authored coded source"
            );
            ensure!(
                (current.spot(bar_x(source_id, is_b) + 5, PAD + 37) - f64::from(bar_y(source_id)))
                    .abs()
                    <= 5.0,
                "baseline moving foreground missing"
            );

            // Compare integer time products, not rounded milliseconds. The
            // reference donor is a read of the unpainted MP4 and therefore
            // independent of the brush renderer/prepass.
            let (active, donor_index, strength) = if is_b {
                (
                    local * 1_000 < 750 * fps,
                    fps + local.saturating_sub(fps / 4),
                    0.72,
                )
            } else {
                (
                    local * 1_000 >= 251 * fps && local * 1_000 < 750 * fps,
                    fps - 1,
                    1.0,
                )
            };
            let weight = if active { strength } else { 0.0 };
            let donor = Frame::at(&plain, donor_index);
            ensure!(
                current.inner_code()? == source_id,
                "fixture inner/outside IDs diverged"
            );
            let found_donor = actual.inner_code()?;
            let expected_donor = if active { donor.code()?.1 } else { source_id };
            ensure!(found_donor == expected_donor,
                "{fps} fps frame {frame}: inside brush sourced exact native {found_donor}; expected {expected_donor}");
            let plate = current.spot(64, 45);
            let donor_plate = donor.spot(64, 45);
            check_mix(
                "core Y",
                fps,
                frame,
                plate,
                donor_plate,
                actual.spot(64, 45),
                weight,
                4.3,
            )?;
            let (u, v) = current.uv(65, 41);
            let (authored_u, authored_v) = plane_uv(source_id, is_b);
            ensure!(
                (u - f64::from(authored_u)).abs() <= 4.0
                    && (v - f64::from(authored_v)).abs() <= 4.0,
                "fixture chroma does not match authored coded source"
            );
            let (du, dv) = donor.uv(65, 41);
            let (au, av) = actual.uv(65, 41);
            check_mix("core U", fps, frame, u, du, au, weight, 5.2)?;
            check_mix("core V", fps, frame, v, dv, av, weight, 5.2)?;
            for x in [57, 64, 71] {
                check_mix(
                    "moving bar",
                    fps,
                    frame,
                    current.spot(x, PAD + 34),
                    donor.spot(x, PAD + 34),
                    actual.spot(x, PAD + 34),
                    weight,
                    6.0,
                )?;
                if active && (donor.spot(x, PAD + 34) - current.spot(x, PAD + 34)).abs() >= 17.0 {
                    flags[4] += 1;
                }
            }
            // Near the top of actual 256x96 content, this point is inside
            // the fully painted radius on the WHOLE 256x144 canvas. If
            // centers are incorrectly defined over just unpadded input,
            // the point would fall well into the feather or outside it.
            check_mix(
                "whole-canvas inner",
                fps,
                frame,
                current.spot(64, 28),
                donor.spot(64, 28),
                actual.spot(64, 28),
                weight,
                5.0,
            )?;
            ensure!(
                (actual.spot(64, 12) - 16.0).abs() <= 3.0,
                "brush modified black letterbox"
            );
            if is_b {
                check_mix(
                    "right polyline core",
                    fps,
                    frame,
                    current.spot(94, 45),
                    donor.spot(94, 45),
                    actual.spot(94, 45),
                    weight,
                    4.3,
                )?;
            }
            let outside = if is_b { 133 } else { 109 };
            ensure!(
                (actual.spot(outside, 45) - current.spot(outside, 45)).abs() <= 3.0,
                "brush modified outside canvas radius"
            );
            if active {
                if is_b && local < fps / 4 {
                    ensure!(
                        donor.code()?.0,
                        "delay donor crossed into the previous clip"
                    );
                    flags[1] += 1;
                }
                if !is_b {
                    let donor_id = donor.code()?.1;
                    ensure!(
                        donor_id < NATIVE_FPS * TRIM_OUT / 1_000
                            && donor_id >= NATIVE_FPS * TRIM_OUT / 1_000 - (NATIVE_FPS / fps)
                    );
                    flags[0] += 1;
                }
                // Independent mask control: radius 36 pixels, full inner
                // radius ~18, then a soft rolloff. Sample leftwards, away
                // from B's line extension, so both reduce to the same disc.
                let difference = donor_plate - plate;
                if difference.abs() >= 19.0 {
                    let mut alpha = [0.0_f64; 3];
                    for (n, x) in [42, 37, 32].into_iter().enumerate() {
                        let base = current.spot(x, 45);
                        let d = donor.spot(x, 45) - base;
                        alpha[n] = (actual.spot(x, 45) - base) / (d * strength);
                    }
                    ensure!(
                        (0.50..=1.16).contains(&alpha[0]) &&
                            (0.22..=0.88).contains(&alpha[1]) &&
                            (-0.03..=0.57).contains(&alpha[2]) &&
                            alpha[0] >= alpha[1] + 0.11 &&
                            alpha[1] >= alpha[2] + 0.11,
                        "{fps} fps frame {frame}: not a monotone feather over measured donor coverage: {alpha:?}"
                    );
                    flags[2] += 1;
                }
            } else {
                flags[3] += 1;
            }
        }
        ensure!(
            flags[0] >= fps / 3
                && flags[1] == fps / 4
                && flags[2] >= 4
                && flags[3] >= fps / 2
                && flags[4] >= 3,
            "insufficient freeze/start-clamp/feather/outside/moving-bar coverage: {flags:?}"
        );
        eprintln!("{fps} fps exact frame/packet PTS and source barcodes; freeze/clamped delay/feather/inactive/changed-bar samples {flags:?}");
    }
    Ok(())
}
