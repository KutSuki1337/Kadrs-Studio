//! Original procedural fixtures for the 1440p Native/Portable acceptance.
//! Each raw frame is filled in one reused YUV buffer and immediately
//! streamed into CPU FFmpeg. No player capture or packaged test media.

#![allow(dead_code)]

use anyhow::{ensure, Context, Result};
use kadrs::media::MediaTools;
use std::{
    io::{BufWriter, Write},
    path::Path,
    process::{Command, Stdio},
};

pub const WIDTH: u32 = 2560;
pub const HEIGHT: u32 = 1440;
pub const NATIVE_FPS: u32 = 120;
pub const CONTROL_FPS: u32 = 60;
pub const NATIVE_FRAMES: u32 = 180;
pub const CONTROL_FRAMES: u32 = 60;

pub const RAIL_X: u32 = 384;
pub const RAIL_YS: [u32; 2] = [96, 1280];
pub const RAIL_CELL_WIDTH: u32 = 64;
pub const RAIL_CELL_HEIGHT: u32 = 64;
pub const RAIL_CELLS: u32 = 28;
pub const RAIL_BITS: u32 = 12;
pub const RAIL_LUMA_LOW: u8 = 24;
pub const RAIL_LUMA_HIGH: u8 = 220;
pub const RAIL_LUMA_THRESHOLD: u8 = 128;

pub const SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_FRAMES: u32 = 2 * SAMPLE_RATE;
pub const MARKER_SAMPLES: [u32; 2] = [28_041, 50_537];
pub const MARKER_LENGTHS: [u32; 2] = [1_200, 1_536];

fn stage_parent(path: &Path) -> Result<&Path> {
    let parent = path
        .parent()
        .context("fixture output needs a parent directory")?;
    Ok(if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    })
}

pub fn make_video(tools: &MediaTools, path: &Path, fps: u32, frames: u32) -> Result<()> {
    ensure!(
        matches!(fps, CONTROL_FPS | NATIVE_FPS) && (1..=240).contains(&frames),
        "1440p fixture requires 60/120 FPS and 1–240 physical frames"
    );
    let staged = tempfile::NamedTempFile::new_in(stage_parent(path)?)?;
    let size = format!("{WIDTH}x{HEIGHT}");
    let rate = fps.to_string();
    let gop = (fps / 2).to_string();
    let frame_count = frames.to_string();
    let mut buffer = vec![0u8; (WIDTH * HEIGHT * 3 / 2) as usize];
    let mut ffmpeg = Command::new(tools.ffmpeg())
        .args([
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-xerror",
            "-y",
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            &size,
            "-framerate",
            &rate,
            "-i",
            "pipe:0",
            "-map",
            "0:v:0",
            "-an",
            "-frames:v",
            &frame_count,
            "-vf",
            "setsar=1",
            "-fps_mode",
            "passthrough",
            "-c:v",
            "libx264",
            "-threads:v",
            "1",
            "-preset",
            "ultrafast",
            "-crf",
            "14",
            "-pix_fmt",
            "yuv420p",
            "-g",
            &gop,
            "-bf",
            "0",
            "-x264-params",
            "ref=1:rc-lookahead=0:sync-lookahead=0:scenecut=0",
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-color_trc",
            "bt709",
            "-color_primaries",
            "bt709",
            "-video_track_timescale",
            "120000",
            "-movflags",
            "+faststart",
            "-f",
            "mp4",
        ])
        .arg(staged.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not start FFmpeg for physical 1440p fixture")?;
    let mut pipe = ffmpeg
        .stdin
        .take()
        .context("video fixture encoder has no input pipe")?;
    let write = (|| -> Result<()> {
        for frame in 0..frames {
            paint_frame(frame, &mut buffer);
            pipe.write_all(&buffer)?;
        }
        Ok(())
    })();
    drop(pipe);
    let status = ffmpeg.wait_with_output()?;
    ensure!(
        status.status.success(),
        "video fixture encoder failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    write.context("could not stream physical frames to the fixture encoder")?;
    staged.as_file().sync_all()?;
    staged
        .persist_noclobber(path)
        .context("could not publish video fixture without clobber")?;
    Ok(())
}

fn mix32(mut n: u32) -> u32 {
    n ^= n >> 16;
    n = n.wrapping_mul(0x7feb_352d);
    n ^= n >> 15;
    n = n.wrapping_mul(0x846c_a68b);
    n ^ (n >> 16)
}

fn paint_frame(frame: u32, image: &mut [u8]) {
    let w = WIDTH as usize;
    let h = HEIGHT as usize;
    let (luma, chroma) = image.split_at_mut(w * h);
    let (u, v) = chroma.split_at_mut(w * h / 4);
    let vx = (frame as usize * 17) % 1616 + 90;
    let vy = (frame as usize * 11) % 752 + 228;
    let phase = frame as usize;
    for (y, row) in luma.chunks_exact_mut(w).enumerate() {
        for (x, tile) in row.chunks_exact_mut(32).enumerate() {
            let tx = (x + phase / 3) % 80;
            let ty = (y + phase * 2) / 32;
            let hash = mix32(
                (tx as u32).wrapping_mul(0x9e37_79b9)
                    ^ (ty as u32).wrapping_mul(0x102_317)
                    ^ 0x8446_1c30,
            );
            let band = (y + phase * 3) % 24;
            let fill = (50 + (hash as usize % 102) + band) as u8;
            tile.fill(fill);
        }
        // Two moving overlaid, striped rectangles provide an independently
        // visible foreground, not just changing telemetry bars.
        if (vy..vy + 256).contains(&y) {
            for (i, stripe) in row[vx..vx + 448].chunks_exact_mut(16).enumerate() {
                stripe.fill((110 + (i % 6) * 14 + ((y - vy) / 16 % 2) * 18) as u8);
            }
        }
        let bx = WIDTH as usize - 410 - (phase * 9) % 1296;
        let by = 310 + (phase * 7) % 456;
        if (by..by + 160).contains(&y) {
            for (i, stripe) in row[bx..bx + 320].chunks_exact_mut(16).enumerate() {
                stripe.fill((39 + (i % 7) * 7 + ((y - by) / 8 % 2) * 11) as u8);
            }
        }
    }
    for (plane, offset) in [(u, 0usize), (v, 51usize)] {
        for (y, row) in plane.chunks_exact_mut(w / 2).enumerate() {
            for (x, tile) in row.chunks_exact_mut(32).enumerate() {
                let fill = (72 + ((x * 13 + y / 16 * 9 + offset + phase) % 109)) as u8;
                tile.fill(fill);
            }
        }
    }
    for y0 in RAIL_YS {
        for y in y0..y0 + RAIL_CELL_HEIGHT {
            let start = (y as usize) * w + RAIL_X as usize;
            let stop = start + (RAIL_CELLS * RAIL_CELL_WIDTH) as usize;
            for (i, cell) in luma[start..stop]
                .chunks_exact_mut(RAIL_CELL_WIDTH as usize)
                .enumerate()
            {
                let i = i as u32;
                let one = match i {
                    0 | 27 => true,
                    1 | 26 => false,
                    2..=13 => ((frame >> (i - 2)) & 1) != 0,
                    14..=25 => ((frame >> (i - 14)) & 1) == 0,
                    _ => unreachable!(),
                };
                cell.fill(if one { RAIL_LUMA_HIGH } else { RAIL_LUMA_LOW });
            }
        }
    }
}

fn sign_flip(t: u32, period_half: u32, signed: i32) -> i32 {
    if (t / period_half) % 2 == 0 {
        signed
    } else {
        -signed
    }
}

fn authored_pair(i: u32) -> [i16; 2] {
    if let Some(t) = i
        .checked_sub(MARKER_SAMPLES[0])
        .filter(|t| *t < MARKER_LENGTHS[0])
    {
        let scale = [100, 85, 65, 95][(t / 300) as usize];
        return [
            (sign_flip(t, 23, 10_000) * scale / 100) as i16,
            (sign_flip(t, 37, -5_300) * scale / 100) as i16,
        ];
    }
    if let Some(t) = i
        .checked_sub(MARKER_SAMPLES[1])
        .filter(|t| *t < MARKER_LENGTHS[1])
    {
        let scale = [90, 60, 100, 80][(t / 384) as usize];
        return [
            (sign_flip(t, 31, -4_100) * scale / 100) as i16,
            (sign_flip(t, 17, 11_200) * scale / 100) as i16,
        ];
    }
    [0, 0]
}

pub fn make_audio(path: &Path) -> Result<()> {
    let mut staged = tempfile::NamedTempFile::new_in(stage_parent(path)?)?;
    let data_bytes = AUDIO_FRAMES * 4;
    {
        let mut out = BufWriter::new(staged.as_file_mut());
        out.write_all(b"RIFF")?;
        out.write_all(&(36 + data_bytes).to_le_bytes())?;
        out.write_all(b"WAVEfmt ")?;
        out.write_all(&16u32.to_le_bytes())?;
        out.write_all(&1u16.to_le_bytes())?; // integer PCM
        out.write_all(&2u16.to_le_bytes())?;
        out.write_all(&SAMPLE_RATE.to_le_bytes())?;
        out.write_all(&(4 * SAMPLE_RATE).to_le_bytes())?;
        out.write_all(&4u16.to_le_bytes())?;
        out.write_all(&16u16.to_le_bytes())?;
        out.write_all(b"data")?;
        out.write_all(&data_bytes.to_le_bytes())?;
        for i in 0..AUDIO_FRAMES {
            let [l, r] = authored_pair(i);
            out.write_all(&l.to_le_bytes())?;
            out.write_all(&r.to_le_bytes())?;
        }
        out.flush()?;
    }
    staged.as_file().sync_all()?;
    staged
        .persist_noclobber(path)
        .context("could not publish audio fixture without clobber")?;
    Ok(())
}
