use anyhow::{ensure, Context, Result};
use kadrs::{
    media::{command, MediaTools},
    model::Media,
    motion_dna_decode::{
        decode_motion_similarity, decode_motion_similarity_pts, DecodedMotionPts, MAX_MOTION_MS,
    },
};
use std::{fs, path::Path, sync::atomic::AtomicBool};

fn create_video(
    tools: &MediaTools,
    path: &Path,
    source: &str,
    filter: Option<&str>,
    timescale: &str,
) -> Result<()> {
    let mut ffmpeg = command(tools.ffmpeg());
    ffmpeg.args([
        "-nostdin",
        "-hide_banner",
        "-v",
        "error",
        "-filter_threads",
        "1",
        "-threads",
        "1",
        "-f",
        "lavfi",
        "-i",
        source,
    ]);
    if let Some(graph) = filter {
        ffmpeg.args(["-vf", graph]);
    }
    let output = ffmpeg
        .args([
            "-an",
            "-fps_mode",
            "passthrough",
            "-c:v",
            "libx264",
            "-qp",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-preset",
            "veryfast",
            "-threads:v",
            "1",
            "-video_track_timescale",
            timescale,
            // Keep the last VFR picture observable even when the muxer
            // cannot infer its duration from a following packet.
            "-use_editlist",
            "0",
        ])
        .arg(path)
        .output()?;
    ensure!(
        output.status.success(),
        "Fixture: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

// This oracle decodes every genuine original pixel, with zero seek, no
// resize, and no analysis-filter code. A frame's content has its own
// integer ordinal: each original is entirely a distinct constant gray.
fn original_lumas(tools: &MediaTools, source: &Path) -> Result<Vec<u8>> {
    let output = command(tools.ffmpeg())
        .args([
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-filter_threads",
            "1",
            "-i",
        ])
        .arg(source)
        .args([
            "-map",
            "0:v:0",
            "-an",
            "-fps_mode",
            "passthrough",
            "-pix_fmt",
            "gray",
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .output()?;
    ensure!(
        output.status.success(),
        "Fixture luma oracle: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let frames = output.stdout.chunks_exact(160 * 90);
    ensure!(frames.remainder().is_empty());
    let lumas: Vec<_> = frames
        .map(|frame| {
            assert!(frame.iter().all(|&v| v == frame[0]));
            frame[0]
        })
        .collect();
    assert!(lumas.windows(2).all(|pair| pair[0] < pair[1]));
    Ok(lumas)
}

fn original_pts(tools: &MediaTools, source: &Path) -> Result<Vec<i64>> {
    let sibling = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let output = command(if sibling.is_file() {
        &sibling
    } else {
        Path::new("ffprobe")
    })
    .args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "frame=pts",
        "-of",
        "csv=p=0",
    ])
    .arg(source)
    .output()?;
    ensure!(
        output.status.success(),
        "Fixture PTS oracle: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::str::from_utf8(&output.stdout)?
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            Ok(line
                .split(',')
                .next()
                .context("Missing original packet PTS")?
                .parse()?)
        })
        .collect()
}

fn expect_content(observed: &DecodedMotionPts, originals: &[u8], wanted: &[usize]) {
    assert_eq!(
        (observed.decoded.width, observed.decoded.height),
        (320, 180)
    );
    assert_eq!(observed.decoded.frames.len(), wanted.len());
    for (picture, &ordinal) in observed.decoded.frames.iter().zip(wanted) {
        assert_eq!(picture.len(), 320 * 180);
        assert!(
            picture.iter().all(|&px| px == originals[ordinal]),
            "Expected original ordinal {ordinal} (gray {}), got {}",
            originals[ordinal],
            picture[0]
        );
    }
}

#[test]
fn cfr24_30_60_exact_original_picture_and_integer_pts_not_a_synthetic_cadence() -> Result<()> {
    let tools = MediaTools::discover()?;
    let temp = tempfile::tempdir()?;
    let token = AtomicBool::new(false);
    for fps in [24, 30, 60] {
        let path = temp.path().join(format!("original {fps}p.mp4"));
        create_video(
            &tools,
            &path,
            &format!("nullsrc=s=160x90:r={fps}:d=1.4,geq=lum='32+2*N':cb=128:cr=128"),
            None,
            "120000",
        )?;
        let media = tools.probe(&path)?;
        let luma = original_lumas(&tools, &path)?;
        let pts = original_pts(&tools, &path)?;
        assert_eq!(pts.len(), luma.len());
        assert!(pts
            .iter()
            .enumerate()
            .all(|(i, &p)| p == i as i64 * (120_000 / fps)));
        let observed = decode_motion_similarity_pts(&tools, &media, 0, 1000, &token)?;
        assert_eq!(
            (observed.time_base_num, observed.time_base_den),
            (1, 120_000)
        );
        let indices: Vec<_> = (0usize..12)
            .map(|i| (i * fps as usize).div_ceil(12))
            .collect();
        expect_content(&observed, &luma, &indices);
        assert_eq!(
            observed.pts,
            indices.iter().map(|&i| pts[i]).collect::<Vec<_>>()
        );

        if fps == 24 {
            assert_eq!(indices, [0, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22]);
            let synthetic = decode_motion_similarity(&tools, &media, 0, 1000, &token)?;
            let prior_ordinals = synthetic
                .frames
                .iter()
                .map(|frame| {
                    luma.iter()
                        .position(|&px| px == frame[0])
                        .context("Legacy sample was not a real gray source picture")
                })
                .collect::<Result<Vec<_>>>()?;
            assert_ne!(prior_ordinals, indices, "Legacy CFR was unexpectedly exact");
            assert_eq!(&prior_ordinals[..4], &[0, 2, 5, 6]);
        }
    }
    Ok(())
}

#[test]
fn vfr_trim_keeps_integer_seek_origin_physical_gaps_and_no_fabricated_tail() -> Result<()> {
    let tools = MediaTools::discover()?;
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("VFR source # два.mp4");
    let physical = [
        0, 400, 440, 500, 520, 531, 601, 602, 686, 687, 737, 808, 809, 1005, 1150, 1200,
    ];
    let mut expression = physical.last().unwrap().to_string();
    for (index, ms) in physical.iter().enumerate().rev().skip(1) {
        expression = format!("if(eq(N,{index}),{ms},{expression})");
    }
    create_video(
        &tools,
        &path,
        "nullsrc=s=160x90:r=1000:d=0.016,geq=lum='32+8*N':cb=128:cr=128",
        Some(&format!("setpts='{expression}'")),
        "1000",
    )?;
    assert_eq!(original_pts(&tools, &path)?, physical);
    let media = tools.probe(&path)?;
    let observed = decode_motion_similarity_pts(&tools, &media, 437, 713, &AtomicBool::new(false))?;
    assert_eq!((observed.time_base_num, observed.time_base_den), (1, 1000));
    // Manual real output selection: [3,63,83], [94,164,165], [249],
    // [250,300] (first too close, entire bucket omitted), [371,372],
    // empty bucket, [568]; 713 is exactly at the exclusive end.
    assert_eq!(observed.pts, [3, 94, 249, 371, 568]);
    expect_content(
        &observed,
        &original_lumas(&tools, &path)?,
        &[2, 5, 8, 11, 13],
    );
    assert_eq!(observed.pts.last().unwrap() - observed.pts[3], 197);
    Ok(())
}

#[test]
fn real_budget_with_late_start_and_preflight_cancellation_or_unsafe_input() -> Result<()> {
    let tools = MediaTools::discover()?;
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("long sparse pixels.mp4");
    create_video(
        &tools,
        &path,
        "color=c=gray:s=160x90:r=24:d=11",
        None,
        "24000",
    )?;
    let media = tools.probe(&path)?;
    let active = AtomicBool::new(false);
    let observed = decode_motion_similarity_pts(&tools, &media, 1375, 8000, &active)?;
    assert_eq!(
        (observed.time_base_num, observed.time_base_den),
        (1, 24_000)
    );
    assert_eq!(observed.pts, (0..96).map(|i| i * 2000).collect::<Vec<_>>());
    assert_eq!(observed.decoded.frames.len(), 96);

    let error = decode_motion_similarity_pts(&tools, &media, 0, 1, &active).unwrap_err();
    assert!(format!("{error:#}").contains("at least two"));
    assert!(decode_motion_similarity_pts(&tools, &media, 0, MAX_MOTION_MS + 1, &active).is_err());

    let playlist = temp.path().join("not a video.m3u8");
    fs::write(&playlist, b"#EXTM3U\n#EXT-X-ENDLIST\n")?;
    for source in [
        playlist,
        Path::new("https://example.invalid/never.mp4").to_owned(),
    ] {
        let fake = Media {
            path: source,
            duration_ms: 8_000,
            has_audio: false,
        };
        assert!(decode_motion_similarity_pts(&tools, &fake, 0, 600, &active).is_err());
        let canceled = AtomicBool::new(true);
        let error = decode_motion_similarity_pts(&tools, &fake, 0, 600, &canceled).unwrap_err();
        assert!(format!("{error:#}").contains("canceled"));
    }
    Ok(())
}
