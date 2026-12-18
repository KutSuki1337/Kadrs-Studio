//! Real, local FFmpeg media: decoded presentation clocks (not just rate tags).

use anyhow::{ensure, Context, Result};
use kadrs::{
    foundation::clock::FrameRate, media::MediaTools, model::Media, precision_probe::verify_media,
};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::AtomicBool,
};
use tempfile::TempDir;

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut command = Command::new(tools.ffmpeg());
    command.args([
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-filter_threads",
        "1",
        "-y",
    ]);
    command
}

fn run(command: &mut Command) -> Result<Output> {
    let output = command
        .output()
        .with_context(|| format!("Starting {command:?}"))?;
    ensure!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

#[derive(Default)]
struct Fixture<'a> {
    audio_delay: Option<&'a str>,
    offset: Option<&'a str>,
    no_b_frames: bool,
    timescale: Option<u32>,
    format: Option<&'a str>,
}

fn video(
    tools: &MediaTools,
    path: &Path,
    fps: &str,
    frames: u64,
    fixture: Fixture<'_>,
) -> Result<()> {
    let mut command = ffmpeg(tools);
    command.args(["-f", "lavfi", "-i", &format!("testsrc2=s=128x72:r={fps}")]);
    if let Some(delay) = fixture.audio_delay {
        command.args([
            "-itsoffset",
            delay,
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=617:sample_rate=48000:duration=1",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:a",
            "aac",
        ]);
    } else {
        command.arg("-an");
    }
    command.args([
        "-frames:v",
        &frames.to_string(),
        "-c:v",
        "libx264",
        "-threads:v",
        "1",
        "-pix_fmt",
        "yuv420p",
        "-bf",
        if fixture.no_b_frames { "0" } else { "3" },
        "-x264-params",
        "b-adapt=0",
    ]);
    if let Some(offset) = fixture.offset {
        command.args(["-output_ts_offset", offset]);
    }
    let format = fixture.format.unwrap_or("mp4");
    if format == "mp4" {
        command.args([
            "-video_track_timescale",
            &fixture.timescale.unwrap_or(120_000).to_string(),
        ]);
    }
    run(command.args(["-f", format]).arg(path))?;
    Ok(())
}

fn inspect(tools: &MediaTools, path: &Path, selector: &str) -> Result<Value> {
    let sibling = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let binary = if sibling.is_file() {
        sibling
    } else {
        PathBuf::from("ffprobe")
    };
    let output = run(Command::new(binary)
        .args([
            "-v",
            "error",
            "-select_streams",
            selector,
            "-show_streams",
            "-show_frames",
            "-show_entries",
            "stream=index,avg_frame_rate,time_base,duration_ts,nb_frames,start_pts:frame=pts,pict_type",
            "-of",
            "json",
        ])
        .arg(path))?;
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn u(value: &Value) -> u64 {
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse().ok())
        .expect("unsigned probe value")
}

fn must_reject(tools: &MediaTools, media: &Media, fps: FrameRate, text: &str) {
    let err = verify_media(tools, media, fps, &AtomicBool::new(false))
        .expect_err("precision probe admitted an unsupported source");
    assert!(
        format!("{err:#}").contains(text),
        "expected {text:?}, got {err:#}"
    );
}

#[test]
fn admits_cfr_at_four_editor_rates_plus_fractional_and_checks_decoded_b_frames() -> Result<()> {
    let tools = MediaTools::discover()?;
    let dir = TempDir::new()?;
    for (num, den, count) in [
        (24, 1, 24),
        (25, 1, 25),
        (60, 1, 60),
        (120, 1, 120),
        (30_000, 1_001, 30),
    ] {
        let path = dir.path().join(format!("cfr-{num}-{den}.mp4"));
        video(
            &tools,
            &path,
            &format!("{num}/{den}"),
            count,
            Fixture {
                audio_delay: (num == 60).then_some("0"),
                ..Fixture::default()
            },
        )?;
        let original = fs::read(&path)?;
        let media = tools.probe(&path)?;
        assert_eq!(media.has_audio, num == 60);
        let reference = inspect(&tools, &path, "v:0")?;
        assert_eq!(reference["streams"][0]["time_base"], "1/120000");
        let frames = reference["frames"].as_array().unwrap();
        assert_eq!(frames.len() as u64, count);
        assert!(frames.iter().any(|frame| frame["pict_type"] == "B"));
        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(u(&frame["pts"]) * num, i as u64 * 120_000 * den);
        }
        let fps = FrameRate::new(num as u32, den as u32)?;
        verify_media(&tools, &media, fps, &AtomicBool::new(false))
            .with_context(|| format!("exact original at {num}/{den}"))?;
        assert_eq!(
            fs::read(path)?,
            original,
            "proof must not change its source"
        );
    }
    Ok(())
}

#[test]
fn a_vfr_track_with_correct_average_and_total_or_a_coarse_clock_is_refused() -> Result<()> {
    let tools = MediaTools::discover()?;
    let dir = TempDir::new()?;
    let rate = FrameRate::new(60, 1)?;
    let vfr = dir.path().join("late-one-frame-vfr.mp4");
    let original = dir.path().join("unmodified-clock.mp4");
    video(
        &tools,
        &original,
        "60",
        120,
        Fixture {
            no_b_frames: true,
            ..Fixture::default()
        },
    )?;
    // One nonterminal frame is 500 ticks late; leave packet durations and
    // total declared track length untouched so all popular FPS tags lie.
    run(ffmpeg(&tools)
        .arg("-i")
        .arg(&original)
        .args([
            "-map",
            "0:v:0",
            "-c",
            "copy",
            "-bsf:v",
            "setts=pts=PTS+500*not(abs(N-73)):dts=DTS:duration=DURATION",
            "-video_track_timescale",
            "120000",
        ])
        .arg(&vfr))?;
    let proof = inspect(&tools, &vfr, "v:0")?;
    let header = &proof["streams"][0];
    assert_eq!(header["avg_frame_rate"], "60/1");
    assert_eq!(u(&header["duration_ts"]), 240_000);
    assert_eq!(u(&header["nb_frames"]), 120);
    let frames = proof["frames"].as_array().unwrap();
    assert_eq!(u(&frames[72]["pts"]), 144_000);
    assert_eq!(u(&frames[73]["pts"]), 146_500);
    assert_eq!(u(&frames[74]["pts"]), 148_000);
    let media = tools.probe(&vfr)?;
    // The sample preceding the shifted PTS can already have an irregular
    // duration, so either exact-clock guard may report the first violation.
    must_reject(&tools, &media, rate, "irregular");

    let coarse = dir.path().join("millisecond-container-clock.mp4");
    video(
        &tools,
        &coarse,
        "60",
        60,
        Fixture {
            timescale: Some(1_000),
            ..Fixture::default()
        },
    )?;
    let proof = inspect(&tools, &coarse, "v:0")?;
    assert_eq!(proof["streams"][0]["time_base"], "1/1000");
    must_reject(
        &tools,
        &tools.probe(&coarse)?,
        rate,
        "time base cannot represent",
    );
    Ok(())
}

#[test]
fn stream_selection_matches_the_editor_instead_of_assuming_video_zero() -> Result<()> {
    let tools = MediaTools::discover()?;
    let dir = TempDir::new()?;
    let path = dir.path().join("two-video-streams.mp4");
    run(ffmpeg(&tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=128x72:r=25:d=1",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=128x72:r=60:d=1",
            "-map",
            "0:v",
            "-map",
            "1:v",
            "-c:v",
            "libx264",
            "-threads:v",
            "1",
            "-disposition:v:0",
            "0",
            "-disposition:v:1",
            "default",
            "-video_track_timescale",
            "120000",
        ])
        .arg(&path))?;
    assert_eq!(
        inspect(&tools, &path, "v:0")?["streams"][0]["avg_frame_rate"],
        "25/1"
    );
    assert_eq!(
        inspect(&tools, &path, "v:1")?["streams"][0]["avg_frame_rate"],
        "60/1"
    );
    let media = tools.probe(&path)?;
    verify_media(
        &tools,
        &media,
        FrameRate::new(60, 1)?,
        &AtomicBool::new(false),
    )?;
    must_reject(
        &tools,
        &media,
        FrameRate::new(25, 1)?,
        "Declared video frame count",
    );
    Ok(())
}

#[test]
fn rejects_nonzero_origins_untrusted_formats_stale_reports_long_sources_and_cancellation(
) -> Result<()> {
    let tools = MediaTools::discover()?;
    let dir = TempDir::new()?;
    let rate = FrameRate::new(25, 1)?;
    let shifted = dir.path().join("shifted-video.mp4");
    video(
        &tools,
        &shifted,
        "25",
        25,
        Fixture {
            offset: Some("0.200"),
            ..Fixture::default()
        },
    )?;
    must_reject(
        &tools,
        &tools.probe(&shifted)?,
        rate,
        "zero presentation origin",
    );

    let audio_shifted = dir.path().join("shifted-audio.mp4");
    video(
        &tools,
        &audio_shifted,
        "25",
        25,
        Fixture {
            audio_delay: Some("0.125"),
            ..Fixture::default()
        },
    )?;
    let media = tools.probe(&audio_shifted)?;
    assert!(media.has_audio);
    assert!(u(&inspect(&tools, &audio_shifted, "a:0")?["streams"][0]["start_pts"]) > 0);
    must_reject(&tools, &media, rate, "Selected embedded audio");

    let disguised = dir.path().join("mkv-with-mp4-extension.mp4");
    video(
        &tools,
        &disguised,
        "25",
        25,
        Fixture {
            format: Some("matroska"),
            ..Fixture::default()
        },
    )?;
    must_reject(&tools, &tools.probe(&disguised)?, rate, "MP4/MOV");
    let remote = Media {
        path: PathBuf::from("https://example.invalid/video.mp4"),
        duration_ms: 1000,
        has_audio: false,
    };
    must_reject(&tools, &remote, rate, "Only local");

    let ordinary = dir.path().join("reimport.mp4");
    video(&tools, &ordinary, "25", 25, Fixture::default())?;
    let mut media = tools.probe(&ordinary)?;
    media.duration_ms += 1;
    must_reject(&tools, &media, rate, "duration changed");

    let long = dir.path().join("short-test-but-long-clock.mp4");
    video(&tools, &long, "1", 121, Fixture::default())?;
    must_reject(
        &tools,
        &tools.probe(&long)?,
        FrameRate::new(1, 1)?,
        "120-second",
    );

    let stopped = AtomicBool::new(true);
    let err = verify_media(&tools, &media, rate, &stopped).unwrap_err();
    assert!(err.to_string().contains("canceled"));
    Ok(())
}
