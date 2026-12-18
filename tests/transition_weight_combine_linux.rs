//! Independent physical scanner through the real Linux timeline compositor.
//! The expected A/B pictures use published source raster truth, not any
//! interpretation of the production graph or the renderer's filter string.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    foundation::graph::{GraphNodeKind, TransitionPreset, WeightCombineOp},
    media::{command, MediaTools},
    timeline::{Timeline, TransitionKind},
};
use serde_json::Value;
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const W: usize = 160;
const H: usize = 96;
const LUMA: usize = W * H;
const FRAME: usize = LUMA * 3 / 2;
const NATIVE: usize = 120;
const SEAM_MS: u64 = 500;
const CHROMA: [[u8; 2]; 2] = [[80, 167], [161, 101]];
const RAIL_X: [usize; 2] = [6, 94];
const RAIL_Y: [usize; 2] = [5, 89];

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut c = command(tools.ffmpeg());
    c.args(["-v", "error", "-nostdin", "-filter_threads", "1"]);
    c
}

fn ok(c: &mut Command) -> Result<Vec<u8>> {
    let out = c.output().with_context(|| format!("launch {c:?}"))?;
    ensure!(
        out.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

// Independent picture IDs read at both axes in all four quadrants.
fn expected_luma(side: usize, ordinal: usize, x: usize, y: usize) -> u8 {
    if RAIL_Y.into_iter().any(|j| y.abs_diff(j) <= 2) {
        for x0 in RAIL_X {
            if (x0..x0 + 4 * 13).contains(&x) {
                let n = (x - x0) / 4;
                let bit = match n {
                    0 => true,
                    1 => side == 1,
                    2..=10 => ((ordinal >> (n - 2)) & 1) == 1,
                    11 => side == 0,
                    _ => false,
                };
                return if bit { 231 } else { 24 };
            }
        }
    }
    let texture = ((x / 13) * 7 + (y / 11) * 3 + (ordinal / 4) * 5) % 23;
    if side == 0 {
        (45 + texture + ordinal % 32) as u8
    } else {
        (155 + texture + ordinal % 32) as u8
    }
}

fn authored_movie(tools: &MediaTools, path: &Path, side: usize) -> Result<()> {
    let freq = if side == 0 { (347, 631) } else { (887, 1277) };
    let audio = format!(
        "aevalsrc=0.21*sin(2*PI*{}*t)|0.17*sin(2*PI*{}*t):s=48000:d=2",
        freq.0, freq.1
    );
    let mut proc = ffmpeg(tools)
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            "160x96",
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
            "-qp",
            "0",
            "-preset",
            "ultrafast",
            "-threads:v",
            "1",
            "-bf",
            "0",
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-video_track_timescale",
            "120000",
            "-c:a",
            "aac",
            "-b:a",
            "192k",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut writer = proc.stdin.take().context("authored frame pipe")?;
    let mut image = vec![0; FRAME];
    image[LUMA..LUMA * 5 / 4].fill(CHROMA[side][0]);
    image[LUMA * 5 / 4..].fill(CHROMA[side][1]);
    for i in 0..2 * NATIVE {
        for y in 0..H {
            for x in 0..W {
                image[y * W + x] = expected_luma(side, i, x, y);
            }
        }
        writer.write_all(&image)?;
    }
    drop(writer);
    let result = proc.wait_with_output()?;
    ensure!(
        result.status.success(),
        "source encode: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}

fn probe(tools: &MediaTools, path: &Path, args: &[&str]) -> Result<Value> {
    let bin = tools.ffmpeg().with_file_name("ffprobe");
    let mut c = command(if bin.is_file() {
        &bin
    } else {
        Path::new("ffprobe")
    });
    Ok(serde_json::from_slice(&ok(c
        .args(["-v", "error"])
        .args(args)
        .args(["-of", "json"])
        .arg(path))?)?)
}

fn clock(tools: &MediaTools, path: &Path, fps: usize) -> Result<Value> {
    let j = probe(
        tools,
        path,
        &[
            "-select_streams",
            "v:0",
            "-show_streams",
            "-show_frames",
            "-show_entries",
            "stream=time_base,nb_frames,duration_ts:frame=pts,best_effort_timestamp",
        ],
    )?;
    let s = &j["streams"][0];
    assert_eq!(s["time_base"], format!("1/{fps}"));
    assert_eq!(s["nb_frames"], format!("{}", 2 * fps));
    assert_eq!(s["duration_ts"], 2 * fps);
    let frames = j["frames"].as_array().unwrap();
    assert_eq!(frames.len(), 2 * fps);
    for (i, f) in frames.iter().enumerate() {
        assert_eq!(f["pts"], i);
        assert_eq!(f["best_effort_timestamp"], i);
    }
    Ok(probe(
        tools,
        path,
        &[
            "-select_streams",
            "a:0",
            "-show_streams",
            "-show_packets",
            "-show_data_hash",
            "sha256",
            "-show_entries",
            "stream=codec_name,time_base,channels,duration_ts:packet=pts,duration,data_hash",
        ],
    )?)
}

fn video(tools: &MediaTools, path: &Path, frames: usize) -> Result<Vec<u8>> {
    let b = ok(ffmpeg(tools).arg("-i").arg(path).args([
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
    ]))?;
    assert_eq!(b.len(), frames * FRAME);
    Ok(b)
}

fn audio(tools: &MediaTools, path: &Path) -> Result<Vec<u8>> {
    let b = ok(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))?;
    assert!(b.len() >= 96_000 * 4 && b.len() % 4 == 0);
    assert!(b
        .chunks_exact(2)
        .any(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > 2000));
    Ok(b)
}

fn render(tools: &MediaTools, timeline: &Timeline, p: &Path) -> Result<()> {
    let settings = ExportSettings {
        video_rate: VideoRate::Crf(0),
        audio_kbps: 192,
        ..ExportSettings::from_timeline(timeline)
    };
    Ok(render_with_settings(tools, timeline, p, &settings, |_| {})?)
}

fn standalone_weight(progress: f64, center_distance: f64, feather_half_extent: f64) -> f64 {
    if feather_half_extent == 0.0 {
        if progress > 0.0 && progress >= center_distance {
            1.0
        } else {
            0.0
        }
    } else {
        let a = ((progress + 2.0 * progress * feather_half_extent - center_distance)
            / (2.0 * feather_half_extent))
            .clamp(0.0, 1.0);
        // Hermite interpolation implemented as two simple bounded terms.
        3.0 * a * a - 2.0 * a * a * a
    }
}

fn independently_blend(modes: [f64; 2], take_min: bool) -> f64 {
    let which = if take_min {
        modes[1] < modes[0]
    } else {
        modes[1] > modes[0]
    };
    modes[usize::from(which)]
}

fn decode_rail(frame: &[u8], x0: usize, row: usize) -> (usize, usize) {
    let bits: Vec<_> = (0..13)
        .map(|i| frame[row * W + x0 + i * 4 + 2] > 128)
        .collect();
    assert!(bits[0] && !bits[12] && bits[1] != bits[11]);
    (
        usize::from(bits[1]),
        bits[2..11]
            .iter()
            .enumerate()
            .map(|(i, b)| usize::from(*b) << i)
            .sum(),
    )
}

#[derive(Default)]
struct Counts {
    hard_rails: usize,
    soft: usize,
    max_luma: u8,
    max_cb_cr: u8,
}

fn verify_picture(
    raw: &[u8],
    dissolve: &[u8],
    source_basis: [&[u8]; 2],
    fps: usize,
    take_min: bool,
    soft: bool,
) -> Counts {
    let n0 = fps * 3 / 4;
    let n1 = n0 + fps / 2;
    let feather = if soft { [0.08, 0.12] } else { [0.0, 0.0] };
    let mut stats = Counts::default();
    for (i, frame) in raw.chunks_exact(FRAME).enumerate() {
        let a = 30 + i * NATIVE / fps;
        let b = 60 + i.saturating_sub(n0) * NATIVE / fps;
        let s = (i as i64 - n0 as i64) as f64 / (fps / 2) as f64;
        if i < n0 || i >= n1 || i == n0 || (!soft && i == n0 + fps / 4) {
            for (q, row) in RAIL_Y.into_iter().enumerate() {
                for (c, x) in RAIL_X.into_iter().enumerate() {
                    let choose_b = if i < n0 || i == n0 {
                        false
                    } else if i >= n1 {
                        true
                    } else if take_min {
                        q == 0 && c == 0
                    } else {
                        q == 0 || c == 0
                    };
                    let want = if choose_b { (1, b) } else { (0, a) };
                    assert_eq!(
                        decode_rail(frame, x, row),
                        want,
                        "frame {i} quadrant {q},{c}"
                    );
                    stats.hard_rails += 1;
                }
            }
        }
        if i <= n0 || i >= n1 {
            // Byte-exact decoded exterior and first A overlap sample, using
            // the older Dissolve only outside its actual mixed support.
            assert_eq!(
                frame,
                &dissolve[i * FRAME..(i + 1) * FRAME],
                "unchanged exterior {fps} frame {i}"
            );
            continue;
        }
        let a_basis = &source_basis[0][i * FRAME..(i + 1) * FRAME];
        let j = i - n0;
        let b_basis = &source_basis[1][j * FRAME..(j + 1) * FRAME];
        for y in 0..H {
            for x in 0..W {
                let alpha = independently_blend(
                    [
                        standalone_weight(s, (x as f64 + 0.5) / W as f64, feather[0]),
                        standalone_weight(s, (y as f64 + 0.5) / H as f64, feather[1]),
                    ],
                    take_min,
                );
                let a = a_basis[y * W + x] as f64;
                let b = b_basis[y * W + x] as f64;
                let want = (a + (b - a) * alpha).round() as u8;
                let error = frame[y * W + x].abs_diff(want);
                if alpha == 0.0 || alpha == 1.0 {
                    assert_eq!(
                        error, 0,
                        "hard y frame {i} {x},{y}, min={take_min} soft={soft}"
                    );
                } else {
                    stats.soft += 1;
                    assert!(error <= 1, "soft y frame {i} {x},{y}: {error}");
                }
                stats.max_luma = stats.max_luma.max(error);
            }
        }
        // Both clip chroma surfaces are uniform, so only the independent
        // weight field plus the final 4:4:4→4:2:0 resampler matter. Sample
        // four interior points away from frame edges and hard mask bands.
        if i == n0 + fps / 4 {
            for (x, y) in [(20, 14), (58, 14), (20, 34), (58, 34)] {
                let alpha = independently_blend(
                    [
                        standalone_weight(s, (x as f64 + 0.5) / (W / 2) as f64, feather[0]),
                        standalone_weight(s, (y as f64 + 0.5) / (H / 2) as f64, feather[1]),
                    ],
                    take_min,
                );
                for ch in 0..2 {
                    let at = LUMA + ch * (LUMA / 4) + y * (W / 2) + x;
                    let ac = a_basis[at] as f64;
                    let bc = b_basis[at] as f64;
                    let expect = (ac + (bc - ac) * alpha).round() as u8;
                    let d = frame[at].abs_diff(expect);
                    assert!(
                        d <= 3,
                        "Cb/Cr frame {i} plane {ch} {x},{y} expected {expect}, got {}",
                        frame[at]
                    );
                    stats.max_cb_cr = stats.max_cb_cr.max(d);
                }
            }
        }
    }
    stats
}

fn load_pair(tools: &MediaTools, dir: &Path) -> Result<[PathBuf; 2]> {
    let a = dir.join("A lamp with stereo.mp4");
    let b = dir.join("B night with stereo.mp4");
    authored_movie(tools, &a, 0)?;
    authored_movie(tools, &b, 1)?;
    Ok([a, b])
}

#[test]
fn triangle_of_proof_two_masks_real_render_source_ids_color_and_audio() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let tools = MediaTools::discover()?;
    let files = load_pair(&tools, tmp.path())?;
    for fps in [24_usize, 60, 120] {
        let mut base = Timeline::default();
        (base.base.width, base.base.height, base.base.fps) = (W as u32, H as u32, fps as u32);
        let left = base.append_video(tools.probe(&files[0])?)?;
        base.append_video(tools.probe(&files[1])?)?;
        base.base.trim(0, 250, 1500)?;
        base.base.trim(1, 500, 1750)?;
        base.set_transition(left, Some((TransitionKind::Dissolve, SEAM_MS)))?;
        let old = tmp.path().join(format!("{fps}-old-dissolve.mp4"));
        render(&tools, &base, &old)?;
        let clocks = clock(&tools, &old, fps)?;
        let pcm = audio(&tools, &old)?;
        let dry_pixels = video(&tools, &old, 2 * fps)?;
        // Separately obtain the normalized color basis of each real clip,
        // without any transition graph or mask. Using input YUV byte values
        // directly is wrong after the app's common limited-range conversion.
        let mut bases = Vec::new();
        for (side, (from, to)) in [(250, 1500), (500, 1750)].into_iter().enumerate() {
            let mut one = Timeline::default();
            (one.base.width, one.base.height, one.base.fps) = (W as u32, H as u32, fps as u32);
            one.append_video(tools.probe(&files[side])?)?;
            one.base.trim(0, from, to)?;
            let solo = tmp.path().join(format!("{fps}-basis-{side}.mp4"));
            render(&tools, &one, &solo)?;
            bases.push(video(&tools, &solo, 5 * fps / 4)?);
        }
        let info = &clocks["streams"][0];
        assert_eq!(info["codec_name"], "aac");
        assert_eq!(info["time_base"], "1/48000");
        assert_eq!(info["channels"], 2);
        assert_eq!(info["duration_ts"], 96_000);
        for soft in [false, true] {
            for take_min in [true, false] {
                let op = if take_min {
                    WeightCombineOp::Min
                } else {
                    WeightCombineOp::Max
                };
                let mut effect = TransitionPreset::weight_combine(op);
                assert_eq!(effect.version, 4);
                let mut shapes = 0;
                for n in &mut effect.graph.nodes {
                    if let GraphNodeKind::Reveal { feather, .. } = &mut n.kind {
                        if !soft {
                            *feather = 0.0;
                        }
                        shapes += 1;
                    }
                }
                assert_eq!(shapes, 2);
                let mut candidate = base.clone();
                candidate.set_transition_graph(left, SEAM_MS, effect)?;
                assert_eq!(candidate.video_spans(), base.video_spans());
                assert_eq!(candidate.duration_ms(), 2000);
                let output = tmp.path().join(format!("{fps}-{soft}-{take_min}.mp4"));
                render(&tools, &candidate, &output)?;
                assert_eq!(clock(&tools, &output, fps)?, clocks);
                assert_eq!(audio(&tools, &output)?, pcm);
                let bytes = video(&tools, &output, 2 * fps)?;
                let got = verify_picture(
                    &bytes,
                    &dry_pixels,
                    [&bases[0], &bases[1]],
                    fps,
                    take_min,
                    soft,
                );
                assert!(got.hard_rails >= fps * 4 && (!soft || got.soft > 800));
                eprintln!("REAL {fps}p {op:?} soft={soft} physical rails={} feather={} max Y={} max CbCr={} PTS/96k stereo pairs/AAC exact",got.hard_rails,got.soft,got.max_luma,got.max_cb_cr);
            }
        }
    }
    Ok(())
}
