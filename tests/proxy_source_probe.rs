//! Real MP4 probe fixtures. The variable-clock fixture lies in the same way
//! average-rate tags can: both rate fields, count and total duration match
//! the good CFR track, but the decoded composition PTS do not.

use anyhow::{ensure, Context, Result};
use kadrs::{
    media::MediaTools,
    proxy_probe::{inspect_original, inspect_proxy, ProxySource, ProxyUnsupported},
};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::AtomicBool,
};
use tempfile::TempDir;

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut command = Command::new(tools.ffmpeg());
    command.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-filter_threads",
        "1",
        "-y",
    ]);
    command
}

fn ffprobe(tools: &MediaTools) -> Command {
    let sibling = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let bin = if sibling.is_file() {
        sibling
    } else {
        PathBuf::from("ffprobe")
    };
    Command::new(bin)
}

fn run(command: &mut Command) -> Result<Output> {
    let out = command
        .output()
        .with_context(|| format!("starting {command:?}"))?;
    ensure!(
        out.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out)
}

fn source(
    tools: &MediaTools,
    file: &Path,
    fps: u32,
    duration: &str,
    sar: &str,
    audio_first: bool,
    b_frames: bool,
) -> Result<()> {
    let mut cmd = ffmpeg(tools);
    if audio_first {
        cmd.args([
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=617:sample_rate=48000:d={duration}"),
        ]);
    }
    cmd.args([
        "-f",
        "lavfi",
        "-i",
        &format!("testsrc2=s=128x72:r={fps}:d={duration}"),
    ]);
    if audio_first {
        cmd.args(["-map", "0:a:0", "-map", "1:v:0", "-c:a", "aac"]);
    }
    cmd.args([
        "-vf",
        &format!("setsar={sar}"),
        "-pix_fmt",
        "yuv420p",
        "-c:v",
        "libx264",
        "-threads:v",
        "1",
        "-preset",
        "medium",
        "-bf",
        if b_frames { "3" } else { "0" },
        "-x264-params",
        "b-adapt=0",
        "-video_track_timescale",
        "120000",
    ]);
    run(cmd.arg(file))?;
    Ok(())
}

fn make_proxy_fixture(
    tools: &MediaTools,
    original: &Path,
    file: &Path,
    timescale: &str,
    frame_count: &str,
) -> Result<()> {
    run(ffmpeg(tools)
        .arg("-i")
        .arg(original)
        .args([
            "-map",
            "0:v:0",
            "-an",
            "-sn",
            "-dn",
            "-vf",
            "scale=64:36,setsar=1",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-threads:v",
            "1",
            "-fps_mode",
            "passthrough",
            "-video_track_timescale",
            timescale,
            "-frames:v",
            frame_count,
            "-f",
            "mp4",
        ])
        .arg(file))?;
    Ok(())
}

fn metadata(tools: &MediaTools, file: &Path, fields: &str) -> Result<Value> {
    let bytes = run(ffprobe(tools)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            fields,
            "-of",
            "json",
        ])
        .arg(file))?
    .stdout;
    Ok(serde_json::from_slice(&bytes)?)
}

fn rejected(tools: &MediaTools, file: &Path, cancel: &AtomicBool, needle: &str) -> Result<()> {
    let error = inspect_original(tools, file, cancel).expect_err("inadmissible original accepted");
    ensure!(
        error.downcast_ref::<ProxyUnsupported>().is_some() && format!("{error:#}").contains(needle),
        "wanted typed refusal mentioning {needle:?}, got {error:#}"
    );
    Ok(())
}

#[test]
fn admits_real_120_cfr_b_frames_and_verifies_video_only_exact_clock() -> Result<()> {
    let tools = MediaTools::discover()?;
    let dir = TempDir::new()?;
    let original = dir.path().join("audio first, native 120.mp4");
    source(&tools, &original, 120, "0.25", "1", true, true)?;
    let packet = metadata(&tools, &original, "packet=pts")?;
    let pts = packet["packets"]
        .as_array()
        .context("missing real packet PTS")?;
    ensure!(
        pts.windows(2)
            .any(|p| p[0]["pts"].as_u64() > p[1]["pts"].as_u64()),
        "fixture failed to exercise coded B-frame packet reordering"
    );
    let cancel = AtomicBool::new(false);
    let native = inspect_original(&tools, &original, &cancel)?;
    assert_eq!(
        native,
        ProxySource {
            video_stream: 1,
            width: 128,
            height: 72,
            fps: 120,
            frames: 30,
            timescale: 120_000
        }
    );
    assert_eq!(native.proxy_dimensions(40)?, (64, 36));
    assert_eq!(native.proxy_dimensions(90)?, (128, 72));
    assert!(native
        .proxy_dimensions(17)
        .unwrap_err()
        .downcast_ref::<ProxyUnsupported>()
        .is_some());

    let plain = dir.path().join("staged proxy.part");
    make_proxy_fixture(&tools, &original, &plain, "120000", "30")?;
    inspect_proxy(&tools, &plain, &native, (64, 36), &cancel)?;
    assert!(inspect_proxy(&tools, &plain, &native, (32, 18), &cancel).is_err());
    let with_audio = inspect_proxy(&tools, &original, &native, (128, 72), &cancel).unwrap_err();
    ensure!(format!("{with_audio:#}").contains("video-only"));

    let shifted_scale = dir
        .path()
        .join("same rational fps, different seek scale.mp4");
    make_proxy_fixture(&tools, &original, &shifted_scale, "240000", "30")?;
    let error = inspect_proxy(&tools, &shifted_scale, &native, (64, 36), &cancel).unwrap_err();
    ensure!(format!("{error:#}").contains("track time base"));
    let incomplete = dir.path().join("one picture missing.mp4");
    make_proxy_fixture(&tools, &original, &incomplete, "120000", "29")?;
    let error = inspect_proxy(&tools, &incomplete, &native, (64, 36), &cancel).unwrap_err();
    ensure!(format!("{error:#}").contains("frame count"));
    Ok(())
}

#[test]
fn rejects_reported_cfr_with_irregular_decoded_pts_and_nonzero_start() -> Result<()> {
    let tools = MediaTools::discover()?;
    let dir = TempDir::new()?;
    let original = dir.path().join("true 60.mp4");
    source(&tools, &original, 60, "0.2", "1", false, false)?;
    let fake_cfr = dir
        .path()
        .join("claimed 60, irregular decoded presentation.mp4");
    run(ffmpeg(&tools)
        .arg("-i")
        .arg(&original)
        .args([
            "-map",
            "0:v:0",
            "-c",
            "copy",
            "-bsf:v",
            r"setts=pts=PTS+if(between(N\,1\,7)*mod(N\,2)\,250\,0):dts=DTS:duration=DURATION",
            "-video_track_timescale",
            "120000",
        ])
        .arg(&fake_cfr))?;

    let fields =
        "stream=avg_frame_rate,r_frame_rate,start_pts,duration_ts,time_base,nb_frames:frame=pts";
    let cfr = metadata(&tools, &original, fields)?;
    let vfr = metadata(&tools, &fake_cfr, fields)?;
    assert_eq!(
        cfr["streams"], vfr["streams"],
        "fixture must fool a header-only CFR check"
    );
    assert_eq!(cfr["frames"][1]["pts"], 2_000);
    assert_eq!(vfr["frames"][1]["pts"], 2_250);
    let cancel = AtomicBool::new(false);
    assert_eq!(inspect_original(&tools, &original, &cancel)?.frames, 12);
    rejected(
        &tools,
        &fake_cfr,
        &cancel,
        "presentation timestamp on decoded frame 1",
    )?;

    let shifted = dir.path().join("not zero origin.mp4");
    run(ffmpeg(&tools)
        .args(["-itsoffset", "0.1", "-i"])
        .arg(&original)
        .args([
            "-map",
            "0:v:0",
            "-c",
            "copy",
            "-video_track_timescale",
            "120000",
        ])
        .arg(&shifted))?;
    rejected(&tools, &shifted, &cancel, "zero presentation origin")?;
    Ok(())
}

#[test]
fn refuses_real_rotation_non_square_and_hdr_without_reinterpreting_geometry() -> Result<()> {
    let tools = MediaTools::discover()?;
    let dir = TempDir::new()?;
    let plain = dir.path().join("source for rotated copy.mp4");
    source(&tools, &plain, 24, "0.25", "1", false, false)?;
    let rotation = dir.path().join("actual ninety-degree display matrix.mp4");
    let modern = ffmpeg(&tools)
        .args(["-display_rotation:v:0", "90", "-i"])
        .arg(&plain)
        .args(["-c", "copy"])
        .arg(&rotation)
        .output()?;
    if !modern.status.success() {
        // Older FFmpeg exposed the equivalent metadata setter on output.
        run(ffmpeg(&tools)
            .arg("-i")
            .arg(&plain)
            .args(["-c", "copy", "-metadata:s:v:0", "rotate=90"])
            .arg(&rotation))?;
    }
    let report = metadata(
        &tools,
        &rotation,
        "stream_side_data=side_data_type,rotation",
    )?;
    assert_eq!(
        report["streams"][0]["side_data_list"][0]["rotation"]
            .as_i64()
            .map(i64::abs),
        Some(90)
    );
    let cancel = AtomicBool::new(false);
    rejected(&tools, &rotation, &cancel, "display transform")?;

    let nonsquare = dir.path().join("stretched display geometry.mp4");
    source(&tools, &nonsquare, 24, "0.25", "4/3", false, false)?;
    rejected(&tools, &nonsquare, &cancel, "square pixels")?;

    let hdr = dir.path().join("PQ tagged video.mp4");
    run(ffmpeg(&tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=128x72:r=24:d=0.25",
            "-vf",
            "setsar=1",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-threads:v",
            "1",
            "-color_trc",
            "smpte2084",
            "-color_primaries",
            "bt2020",
            "-colorspace",
            "bt2020nc",
            "-video_track_timescale",
            "120000",
        ])
        .arg(&hdr))?;
    rejected(&tools, &hdr, &cancel, "SDR color")?;

    let foreign_container = dir.path().join("matroska media with MP4 extension.mp4");
    run(ffmpeg(&tools)
        .arg("-i")
        .arg(&plain)
        .args(["-c", "copy", "-f", "matroska"])
        .arg(&foreign_container))?;
    rejected(&tools, &foreign_container, &cancel, "only local MP4/MOV")?;

    let stopped = AtomicBool::new(true);
    let error = inspect_original(&tools, &plain, &stopped).unwrap_err();
    assert!(error.downcast_ref::<ProxyUnsupported>().is_none());
    ensure!(format!("{error:#}").contains("canceled"));
    Ok(())
}
