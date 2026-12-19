//! Physical stock Reverse proof, independent of the PTS used by the app.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{compose, media::MediaTools, retime::Retime, timeline::Timeline};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::Command,
};

const WIDTH: usize = 320;
const HEIGHT: usize = 180;
const RATE: u32 = 24;
const FRAMES: usize = 48;
const FRAME_BYTES: usize = WIDTH * HEIGHT * 3 / 2;

fn run(command: &mut Command) -> Result<Vec<u8>> {
    let output = command
        .output()
        .with_context(|| format!("Start {command:?}"))?;
    ensure!(
        output.status.success(),
        "{command:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut command = Command::new(tools.ffmpeg());
    command.args([
        "-nostdin",
        "-v",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    command
}

fn make_source(tools: &MediaTools, path: &Path) -> Result<()> {
    // Each rail repeats [white, black, 6 ID bits LSB first, complements,
    // black, white]. Independent chroma detail exercises a normal video input.
    let cell = "floor((X-32)/16)";
    let rail = format!(
        "if(eq({cell},0)+eq({cell},15),219,if(eq({cell},1)+eq({cell},14),26,\
         if(lt({cell},8),26+193*mod(floor(N/pow(2,{cell}-2)),2),\
         219-193*mod(floor(N/pow(2,{cell}-8)),2))))"
    );
    let generator = format!(
        "nullsrc=s={WIDTH}x{HEIGHT}:r={RATE}:d=2,\
         geq=lum='if((between(Y,12,27)+between(Y,152,167))*between(X,32,287),\
         {rail},42+mod(37*floor(X/9)+13*floor(Y/7)+7*N,155))':\
         cb='78+97*mod(floor(X/24)+floor(Y/12)+floor(N/3),2)':\
         cr='85+85*mod(floor(X/23)+floor(Y/16)+floor(N/5),2)',\
         setsar=1,format=yuv420p,\
         setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709"
    );
    run(ffmpeg(tools)
        .args([
            "-n",
            "-f",
            "lavfi",
            "-i",
            &generator,
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=0.07*sin(2*PI*317*t)|0.04*sin(2*PI*509*t):s=48000:d=2",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "11",
            "-threads:v",
            "1",
            "-profile:v",
            "high",
            "-pix_fmt",
            "yuv420p",
            "-x264-params",
            "keyint=24:min-keyint=24:scenecut=0:bframes=2:b-adapt=0",
            "-field_order",
            "progressive",
            "-video_track_timescale",
            "120000",
            "-movie_timescale",
            "48000",
            "-movflags",
            "+faststart+write_colr",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(path))?;
    Ok(())
}

fn rail_id(frame: &[u8], row: usize) -> Result<usize> {
    let mut bits = [false; 16];
    for (column, bit) in bits.iter_mut().enumerate() {
        let start = 32 + column * 16;
        let mut sum = 0_u32;
        for y in row + 4..row + 12 {
            for x in start + 4..start + 12 {
                sum += u32::from(frame[y * WIDTH + x]);
            }
        }
        let mean = sum / 64;
        ensure!(
            mean < 80 || mean > 170,
            "Ambiguous rail cell {column}: {mean}"
        );
        *bit = mean > 170;
    }
    ensure!(
        bits[..2] == [true, false] && bits[14..] == [false, true],
        "Wrong rail orientation"
    );
    let mut id = 0;
    for bit in 0..6 {
        ensure!(bits[2 + bit] != bits[8 + bit], "Wrong rail complement");
        id |= usize::from(bits[2 + bit]) << bit;
    }
    Ok(id)
}

fn physical_ids(tools: &MediaTools, path: &Path, count: usize) -> Result<Vec<usize>> {
    let frames = run(ffmpeg(tools).args(["-i"]).arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "yuv420p",
        "-threads:v",
        "1",
        "-frames:v",
        &(count + 1).to_string(),
        "-f",
        "rawvideo",
        "-",
    ]))?;
    ensure!(
        frames.len() == count * FRAME_BYTES,
        "Wrong decoded frame count for {path:?}"
    );
    frames
        .chunks_exact(FRAME_BYTES)
        .map(|frame| {
            let upper = rail_id(frame, 12)?;
            let lower = rail_id(frame, 152)?;
            ensure!(
                upper == lower,
                "Decoded rails disagree: {upper} and {lower}"
            );
            Ok(upper)
        })
        .collect()
}

fn integer(value: &Value) -> Result<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse().ok())
        .with_context(|| format!("Missing non-negative clock value: {value}"))
}

fn check_clock(tools: &MediaTools, path: &Path, count: usize, source: bool) -> Result<()> {
    let adjacent = tools.ffmpeg().with_file_name("ffprobe");
    let probe = if adjacent.is_file() {
        adjacent
    } else {
        PathBuf::from("ffprobe")
    };
    let report: Value = serde_json::from_slice(&run(Command::new(probe).args([
        "-v", "error", "-threads", "1", "-select_streams", "v:0", "-show_frames", "-show_streams",
        "-show_entries",
        concat!("stream=codec_name,width,height,avg_frame_rate,r_frame_rate,time_base,start_pts,duration_ts,",
                "pix_fmt,field_order,sample_aspect_ratio,color_range,color_space,color_transfer,color_primaries:",
                "frame=pts,best_effort_timestamp,interlaced_frame,pict_type,color_range,color_space,color_transfer,color_primaries"),
        "-of", "json",
    ]).arg(path))?)?;
    let stream = &report["streams"][0];
    ensure!(stream["codec_name"] == "h264" && stream["pix_fmt"] == "yuv420p");
    ensure!(
        integer(&stream["width"])? == WIDTH as u64 && integer(&stream["height"])? == HEIGHT as u64
    );
    ensure!(stream["avg_frame_rate"] == "24/1" && integer(&stream["start_pts"])? == 0);
    let (a, b) = stream["time_base"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("Missing presentation time base")?;
    let (num, den): (u128, u128) = (a.parse()?, b.parse()?);
    ensure!(num > 0 && den > 0);
    ensure!(
        u128::from(integer(&stream["duration_ts"])?) * num * u128::from(RATE)
            == count as u128 * den
    );
    let frames = report["frames"]
        .as_array()
        .context("Missing presented frame report")?;
    ensure!(
        frames.len() == count,
        "Wrong presented frame count for {path:?}"
    );
    for (ordinal, frame) in frames.iter().enumerate() {
        let pts = integer(&frame["pts"])?;
        ensure!(pts == integer(&frame["best_effort_timestamp"])?);
        ensure!(
            u128::from(pts) * num * u128::from(RATE) == ordinal as u128 * den,
            "Non-exact presentation tick for frame {ordinal}: {pts} × {num}/{den}"
        );
    }
    if source {
        ensure!(stream["r_frame_rate"] == "24/1" && stream["sample_aspect_ratio"] == "1:1");
        ensure!(stream["time_base"] == "1/120000" && stream["field_order"] == "progressive");
        ensure!(frames.iter().any(|frame| frame["pict_type"] == "B"));
        ensure!(frames.iter().all(|frame| frame["interlaced_frame"] == 0));
        for record in std::iter::once(stream).chain(frames) {
            ensure!(
                record["color_range"] == "tv"
                    && record["color_space"] == "bt709"
                    && record["color_transfer"] == "bt709"
                    && record["color_primaries"] == "bt709",
                "Fixture lost strict SDR signal: {record}"
            );
        }
    }
    Ok(())
}

#[test]
fn reverse24_retains_every_selected_physical_picture_including_eof() -> Result<()> {
    let tools = MediaTools::discover()?;
    let scratch = tempfile::tempdir()?;
    let path = scratch.path().join("coded-source.mov");
    make_source(&tools, &path)?;
    check_clock(&tools, &path, FRAMES, true)?;
    assert_eq!(
        physical_ids(&tools, &path, FRAMES)?,
        (0..FRAMES).collect::<Vec<_>>()
    );

    let media = tools.probe(&path)?;
    assert_eq!(media.duration_ms, 2000);
    assert!(
        media.has_audio,
        "Fixture must include its real embedded stereo source"
    );
    for (label, in_ms, out_ms, first, end) in
        [("interior", 250, 1250, 6, 30), ("eof", 1875, 2000, 45, 48)]
    {
        let mut timeline = Timeline::default();
        timeline.base.width = WIDTH as u32;
        timeline.base.height = HEIGHT as u32;
        timeline.base.fps = RATE;
        let id = timeline.append_video(media.clone())?;
        timeline.trim_video(0, in_ms, out_ms)?;
        timeline.set_primary_retime(id, Retime::Reverse { speed: 1.0 })?;
        let output = scratch.path().join(format!("{label}.mp4"));
        compose::render(&tools, &timeline, &output, |_| {})?;
        check_clock(&tools, &output, end - first, false)?;
        assert_eq!(
            physical_ids(&tools, &output, end - first)?,
            (first..end).rev().collect::<Vec<_>>(),
            "{label}: exact PTS alone are not proof of correct reverse cadence"
        );
    }
    Ok(())
}
