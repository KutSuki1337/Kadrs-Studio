//! Cross-runtime frame/audio oracle for Transition Lab. Native frames carry
//! an authored 9-bit identity in both visible ends of a vertical wipe. The
//! radial reference comes from a scalar picture/geometry oracle, not the
//! runtime transition graph compiler, evaluator or source selection code.

use anyhow::{anyhow, ensure, Context, Result};
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    foundation::graph::{GraphNodeKind, RevealShape, TransitionPreset},
    media::MediaTools,
    retime::Retime,
    timeline::{AudioClip, Timeline, TransitionKind},
};
use serde_json::Value;
use std::{
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

const W: usize = 224;
const H: usize = 128;
const PIXELS: usize = W * H;
const FRAME_BYTES: usize = PIXELS * 3 / 2;
const NATIVE_FPS: usize = 120;
const SOURCE_COUNT: usize = NATIVE_FPS * 3;
const CODE_X: usize = 24;
const CODE_CELL: usize = 12;
const CODE_CELLS: usize = 13;
const CODE_HEIGHT: usize = 6;
const OVERLAP_MS: u64 = 500;
const FEATHER: f64 = 0.125;
const RATE: usize = 48_000;
const LEFT_FREQ: [u32; 2] = [401, 617];
const RIGHT_FREQ: [u32; 2] = [887, 1_151];
const INDEPENDENT_FREQ: u32 = 1_499;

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

fn scene_luma(right: bool, n: usize, x: usize, y: usize) -> u8 {
    if !(CODE_HEIGHT..H - CODE_HEIGHT).contains(&y)
        && (CODE_X..CODE_X + CODE_CELL * CODE_CELLS).contains(&x)
    {
        let c = (x - CODE_X) / CODE_CELL;
        let light = match c {
            0 => true,
            1 => right,
            2..=10 => (n >> (c - 2)) & 1 == 1,
            11 => !right,
            _ => false,
        };
        return if light { 224 } else { 23 };
    }
    // Two nonuniform original animated postcards: a brighter hillside with
    // cabin/traveler, and a darker harbor with skyline/boat. Sky, foreground
    // and moving object shades vary independently. This is not a two-color
    // plate or decoded-frame test that only consults metadata/tags.
    let texture = ((x / 7) * 5 + (y / 5) * 3 + n / 23) % 13;
    if right {
        let waterline = 65 + (x / 31 % 3);
        let roof = 52 - ((x / 13 * 17) % 23);
        let boat = 33 + (n / 3 % 128);
        if (boat..boat + 31).contains(&x) && (93..102).contains(&y) {
            (57 + n / 9 % 13) as u8
        } else if (boat + 7..boat + 21).contains(&x) && (85..93).contains(&y) {
            (206 - n / 11 % 19) as u8
        } else if y >= waterline {
            (128 + ((x / 4 + y / 3 + n / 5) % 22) + texture) as u8
        } else if y >= roof && !(29..61).contains(&x) {
            (59 + ((x / 9) * 5) % 27 + texture) as u8
        } else {
            (154 + y / 4 + texture + n / 12 % 15) as u8
        }
    } else {
        let crest = 68 - (x.abs_diff(161) / 8).min(20);
        let traveler = 14 + (n / 2 % 174);
        let roof_y = 63 + x.abs_diff(138) / 2;
        if (traveler..traveler + 11).contains(&x) && (88..114).contains(&y) {
            (222 - n / 8 % 28) as u8
        } else if (116..161).contains(&x) && (roof_y..101).contains(&y) {
            if (130..141).contains(&x) && (80..92).contains(&y) {
                221
            } else {
                (108 + texture) as u8
            }
        } else if y >= crest {
            (67 + (y - crest) / 2 + texture + n / 11 % 15) as u8
        } else {
            (93 + y / 3 + texture + n / 9 % 11) as u8
        }
    }
}

fn make_source(tools: &MediaTools, path: &Path, right: bool) -> Result<()> {
    let freq = if right { RIGHT_FREQ } else { LEFT_FREQ };
    let audio = format!(
        "aevalsrc=0.16*sin(2*PI*{}*t)|0.145*sin(2*PI*{}*t):s=48000:d=3",
        freq[0], freq[1]
    );
    let mut encoder = ffmpeg(tools)
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            "224x128",
            "-framerate",
            "120",
            "-i",
            "pipe:0",
            "-f",
            "lavfi",
            "-i",
            &audio,
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "0",
            "-bf",
            "0",
            "-threads:v",
            "1",
            "-video_track_timescale",
            "120000",
            "-c:a",
            "aac",
            "-b:a",
            "192k",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let write = (|| -> Result<()> {
        let mut input = encoder
            .stdin
            .take()
            .context("missing generated input pipe")?;
        let mut frame = vec![128_u8; FRAME_BYTES];
        for index in 0..SOURCE_COUNT {
            for y in 0..H {
                for x in 0..W {
                    frame[y * W + x] = scene_luma(right, index, x, y);
                }
            }
            // Chromatic surfaces give genuine YUV picture content. Keep
            // values television-range so color conversion cannot clip luma.
            for y in 0..H / 2 {
                let (u, v) = if right {
                    if y < 36 {
                        (158, 118)
                    } else {
                        (139, 108)
                    }
                } else if y < 35 {
                    (141, 118)
                } else {
                    (96, 142)
                };
                let begin = y * W / 2;
                frame[PIXELS + begin..PIXELS + begin + W / 2].fill(u);
                frame[PIXELS * 5 / 4 + begin..PIXELS * 5 / 4 + begin + W / 2].fill(v);
            }
            input.write_all(&frame)?;
        }
        Ok(())
    })();
    let result = encoder.wait_with_output()?;
    ensure!(
        result.status.success(),
        "native fixture encoding failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    write
}

fn make_timeline(tools: &MediaTools, dir: &Path) -> Result<(Timeline, u64)> {
    let a = dir.join("hillside [A] native.mp4");
    let b = dir.join("harbor [B] native.mp4");
    let c = dir.join("independent layer.wav");
    make_source(tools, &a, false)?;
    make_source(tools, &b, true)?;
    run(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            &format!("aevalsrc=0.08*sin(2*PI*{INDEPENDENT_FREQ}*t):s=48000:d=0.875"),
            "-c:a",
            "pcm_s16le",
        ])
        .arg(&c))?;
    let mut t = Timeline::default();
    t.base.width = W as u32;
    t.base.height = H as u32;
    t.base.fps = 30;
    let a = t.append_video(tools.probe(&a)?)?;
    let b = t.append_video(tools.probe(&b)?)?;
    t.base.trim(0, 250, 2_250)?;
    t.base.trim(1, 500, 2_000)?;
    t.set_primary_retime(a, Retime::Forward { speed: 2.0 })?;
    t.set_primary_retime(b, Retime::Forward { speed: 1.5 })?;
    let (path, duration) = tools.probe_audio(&c)?;
    t.audio.push(AudioClip {
        id: t.fresh_id()?,
        path,
        source_duration_ms: duration,
        in_ms: 0,
        out_ms: 875,
        start_ms: 375,
        gain: 1.0,
        track: 0,
    });
    t.validate()?;
    Ok((t, a))
}

#[derive(Clone, Copy, Debug)]
enum Shape {
    Rotated,
    Iris,
}

impl Shape {
    fn preset(self) -> Result<TransitionPreset> {
        let (mut preset, desired, width) = match self {
            Self::Rotated => (TransitionPreset::sweep(), RevealShape::TopToBottom, 0.0),
            Self::Iris => (
                TransitionPreset::iris(),
                RevealShape::Radial,
                FEATHER as f32,
            ),
        };
        let mut found = 0;
        for node in &mut preset.graph.nodes {
            if let GraphNodeKind::Reveal { shape, feather, .. } = &mut node.kind {
                *shape = desired;
                *feather = width;
                found += 1;
            }
        }
        ensure!(
            found == 1,
            "fixture expects one independently audited geometry node"
        );
        Ok(preset)
    }

    fn b_fraction(self, p: f64, x: usize, y: usize) -> f64 {
        // Independent, physical pixel-center geometry. In particular a
        // rotated reveal depends on v, not u. For the iris its progress
        // node itself eases before the feather band is applied.
        if p <= 0.0 || p >= 1.0 {
            return p;
        }
        let u = (x as f64 + 0.5) / W as f64;
        let v = (y as f64 + 0.5) / H as f64;
        match self {
            Self::Rotated => {
                if v <= p {
                    1.0
                } else {
                    0.0
                }
            }
            Self::Iris => {
                let eased = p * p * (3.0 - 2.0 * p);
                let d = (u - 0.5).hypot(v - 0.5) * 2.0_f64.sqrt();
                let t = ((eased * (1.0 + 2.0 * FEATHER) - d) / (2.0 * FEATHER)).clamp(0.0, 1.0);
                t * t * (3.0 - 2.0 * t)
            }
        }
    }
}

fn number(value: &Value) -> Result<i128> {
    if let Some(text) = value.as_str() {
        Ok(text.parse()?)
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
    let count = fps * 3 / 2;
    ensure!(number(&stream["nb_frames"])? == count as i128);
    let ratio = stream["time_base"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("missing time base")?;
    let (num, den) = (ratio.0.parse::<i128>()?, ratio.1.parse::<i128>()?);
    ensure!(
        num > 0 && den > 0 && 2 * number(&stream["duration_ts"])? * num == 3 * den,
        "not an exact 1.5-second clock: {stream}"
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
    ensure!(decoded.len() == count && pts.len() == count);
    for (i, (frame, packet)) in decoded.iter().zip(pts).enumerate() {
        for tick in [
            number(&frame["pts"])?,
            number(&frame["best_effort_timestamp"])?,
            packet,
        ] {
            ensure!(
                tick * num * fps as i128 == i as i128 * den,
                "{fps} fps frame {i}: incorrect presentation PTS {tick} × {num}/{den}"
            );
        }
    }
    Ok(())
}

fn picture(tools: &MediaTools, path: &Path, fps: usize) -> Result<Vec<u8>> {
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
    ensure!(raw.len() == fps * 3 / 2 * FRAME_BYTES);
    Ok(raw)
}

fn pcm(tools: &MediaTools, path: &Path) -> Result<Vec<u8>> {
    Ok(run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:a:0",
        "-vn",
        "-ar",
        "48000",
        "-ac",
        "2",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))?
    .stdout)
}

fn tone(pcm: &[u8], left_ms: usize, right_ms: usize, channel: usize, hz: u32) -> f64 {
    let start = left_ms * RATE / 1_000;
    let end = right_ms * RATE / 1_000;
    let mut real = 0.0;
    let mut imag = 0.0;
    for i in start..end {
        let idx = i * 4 + 2 * channel;
        let sample = f64::from(i16::from_le_bytes([pcm[idx], pcm[idx + 1]])) / 32_768.0;
        let (sin, cos) = (std::f64::consts::TAU * f64::from(hz) * i as f64 / RATE as f64).sin_cos();
        real += sample * cos;
        imag += sample * sin;
    }
    2.0 * real.hypot(imag) / (end - start) as f64
}

fn verify_nonquiet_audio(pcm: &[u8]) -> Result<[f64; 3]> {
    let sample_count = pcm.len() / 4;
    ensure!(
        pcm.len() % 4 == 0 && (71_000..=73_100).contains(&sample_count),
        "unexpected 1.5s decoded AAC sample count {sample_count}"
    );
    for channel in 0..2 {
        let a = LEFT_FREQ[channel];
        let b = RIGHT_FREQ[channel];
        ensure!(
            tone(pcm, 220, 310, channel, a) >= 0.08,
            "left source never present before first seam"
        );
        ensure!(
            tone(pcm, 220, 310, channel, b) <= 0.017,
            "right source audio leaked before the seam"
        );
        ensure!(
            tone(pcm, 1_320, 1_420, channel, b) >= 0.08,
            "right source never present after overlap"
        );
        ensure!(
            tone(pcm, 1_320, 1_420, channel, a) <= 0.017,
            "left source audio leaked after the seam"
        );
    }
    let overlap = [
        tone(pcm, 690, 810, 0, LEFT_FREQ[0]),
        tone(pcm, 690, 810, 0, RIGHT_FREQ[0]),
        tone(pcm, 690, 810, 0, INDEPENDENT_FREQ),
    ];
    ensure!(
        overlap.iter().all(|&a| a >= 0.030),
        "first seam failed to contain both real source tracks plus independent audio: {overlap:?}"
    );
    Ok(overlap)
}

fn source_code(y: &[u8], row: usize) -> Result<(bool, usize)> {
    let mut code = [false; CODE_CELLS];
    for (i, bit) in code.iter_mut().enumerate() {
        let x = CODE_X + i * CODE_CELL + CODE_CELL / 2;
        let at = row * W + x;
        let gray = u16::from(y[at]) + u16::from(y[at + 1]);
        ensure!(
            gray <= 105 || gray >= 371,
            "indeterminate native source label at row {row} cell {i}: {gray}/2"
        );
        *bit = gray >= 371;
    }
    ensure!(
        code[0] && !code[12] && code[1] != code[11],
        "source and guard bits are inconsistent"
    );
    let n = code[2..11]
        .iter()
        .enumerate()
        .fold(0, |n, (i, &v)| n | (usize::from(v) << i));
    Ok((code[1], n))
}

fn expected_a(local: usize, fps: usize) -> usize {
    // Source trims .25/.50 s; speed times a rational normalized output
    // position. Neither uses production Timeline::clip_source_ms nor fps
    // conversion filters to deduce an expected source frame identity.
    30 + local * 240 / fps
}

fn expected_b(local: usize, fps: usize) -> usize {
    60 + local * 180 / fps
}

#[derive(Debug, Default)]
struct PictureStats {
    max_frame_mae: f64,
    max_pixel_error: f64,
    feather_pixels: usize,
    native_pairs: usize,
}

fn inspect(raw: &[u8], fps: usize, shape: Shape) -> Result<PictureStats> {
    let mut stats = PictureStats::default();
    for (frame, image) in raw.chunks_exact(FRAME_BYTES).enumerate() {
        let y = &image[..PIXELS];
        let seam = fps / 2;
        let inside = (seam..fps).contains(&frame);
        let a = expected_a(frame, fps);
        let b = expected_b(frame.saturating_sub(seam), fps);
        let p = if frame < seam {
            0.0
        } else if frame >= fps {
            1.0
        } else {
            (frame - seam) as f64 / seam as f64
        };
        if !inside || p == 0.0 || matches!(shape, Shape::Rotated) {
            // At least the outermost scanline is fully in either source
            // even for the first 120-fps overlapping sample with p>0.
            let (top, bottom) = if p == 0.0 {
                ((false, a), (false, a))
            } else if p == 1.0 {
                ((true, b), (true, b))
            } else {
                stats.native_pairs += 1;
                ((true, b), (false, a))
            };
            let actual_top = source_code(y, 0)
                .with_context(|| format!("{shape:?} {fps} fps frame {frame} top"))?;
            let actual_bottom = source_code(y, H - 1)
                .with_context(|| format!("{shape:?} {fps} fps frame {frame} bottom"))?;
            ensure!(
                actual_top == top && actual_bottom == bottom,
                "{shape:?} {fps} fps frame {frame}: got top {actual_top:?}/bottom {actual_bottom:?}, expected {top:?}/{bottom:?}"
            );
        }
        let mut total = 0.0;
        let mut count = 0;
        let mut frame_max: f64 = 0.0;
        for yp in (9..H - 7).step_by(5) {
            for xp in (7..W - 5).step_by(7) {
                let alpha = shape.b_fraction(p, xp, yp);
                let expected = if alpha == 0.0 {
                    f64::from(scene_luma(false, a, xp, yp))
                } else if alpha == 1.0 {
                    f64::from(scene_luma(true, b, xp, yp))
                } else {
                    stats.feather_pixels += 1;
                    let av = f64::from(scene_luma(false, a, xp, yp));
                    let bv = f64::from(scene_luma(true, b, xp, yp));
                    av + alpha * (bv - av)
                };
                let error = (f64::from(y[yp * W + xp]) - expected).abs();
                frame_max = frame_max.max(error);
                total += error;
                count += 1;
            }
        }
        let mean = total / f64::from(count);
        let (max_mean, max_pixel) = match shape {
            Shape::Rotated => (0.0, 0.0),
            Shape::Iris => (0.35, 1.0),
        };
        ensure!(mean <= max_mean && frame_max <= max_pixel,
            "{shape:?} {fps} fps frame {frame} p={p:.4}, wrong luma blend or row/clip/time mapping: MAE {mean:.3}, max {frame_max:.2} (expect A:{a}, B:{b})");
        stats.max_frame_mae = stats.max_frame_mae.max(mean);
        stats.max_pixel_error = stats.max_pixel_error.max(frame_max);
    }
    Ok(stats)
}

#[test]
fn graph_rotated_and_radial_preserve_trimmed_retimed_source_ids_clocks_and_nonquiet_pcm(
) -> Result<()> {
    let tools =
        MediaTools::discover().context("FFmpeg/FFprobe required for graph-picture oracle")?;
    let dir = tempfile::tempdir()?;
    let (base, seam) = make_timeline(&tools, dir.path())?;
    let mut flat = base.clone();
    flat.set_transition(seam, Some((TransitionKind::Dissolve, OVERLAP_MS)))?;
    ensure!(
        flat.duration_ms() == 1_500,
        "incorrect fixture timeline duration"
    );
    for fps in [24_usize, 60, 120] {
        let settings = ExportSettings {
            width: W as u32,
            height: H as u32,
            fps: fps as u32,
            // The product's selectable lossless H.264 path isolates the
            // compositor from codec ringing on one-pixel/native-ID edges.
            video_rate: VideoRate::Crf(0),
            audio_kbps: 192,
        };
        let flat_path = dir
            .path()
            .join(format!("legacy dissolve reference {fps}.mp4"));
        render_with_settings(&tools, &flat, &flat_path, &settings, |_| {})
            .with_context(|| format!("legacy dissolve {fps} fps render"))?;
        verify_clock(&tools, &flat_path, fps)?;
        let reference_audio = pcm(&tools, &flat_path)?;
        let real_tones = verify_nonquiet_audio(&reference_audio)?;
        for shape in [Shape::Rotated, Shape::Iris] {
            let path = dir.path().join(format!("graph {shape:?} {fps}.mp4"));
            let mut t = base.clone();
            t.set_transition_graph(seam, OVERLAP_MS, shape.preset()?)?;
            ensure!(
                t.duration_ms() == 1_500 && t.video_spans() == flat.video_spans(),
                "graph changed seam clock"
            );
            render_with_settings(&tools, &t, &path, &settings, |_| {})
                .with_context(|| format!("{shape:?} graph {fps} fps render"))?;
            verify_clock(&tools, &path, fps)?;
            let raw = picture(&tools, &path, fps)?;
            let check = inspect(&raw, fps, shape)?;
            ensure!(
                pcm(&tools, &path)? == reference_audio,
                "{shape:?} incorrectly changed decoded AAC/PCM at {fps} fps"
            );
            match shape {
                Shape::Rotated => {
                    ensure!(check.native_pairs == fps / 2 - 1 && check.feather_pixels == 0);
                }
                Shape::Iris => {
                    ensure!(
                        check.feather_pixels > fps * 20,
                        "failed to actually exercise radial partial coverage"
                    );
                }
            }
            eprintln!("{fps} fps {shape:?}: exact clocks/edges and same {} non-quiet decoded stereo samples as flat Dissolve; luma MAE/max {:.3}/{:.3}, paired native test frames {}, intermediate pixels {}; overlap tones {real_tones:.3?}",
                reference_audio.len()/4, check.max_frame_mae, check.max_pixel_error, check.native_pairs, check.feather_pixels);
        }
    }
    Ok(())
}
