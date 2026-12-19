//! Measure a real anamorphic original and a true display-matrix rotation.
//! The extent oracle derives from authored geometry, not the decoder helper.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    media::{command, MediaTools},
    motion_dna::{
        analyze_similarity_background_pts, analyze_similarity_background_pts_with_extent,
        analyze_similarity_pts, analyze_similarity_pts_with_extent, MotionProfile, MotionQuality,
    },
};
use serde_json::Value;
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const WIDTH: usize = 160;
const HEIGHT: usize = 128;
const FPS: usize = 24;
const TIMESCALE: i64 = 120_000;
const FROM_MS: u64 = 137;
const LENGTH_MS: u64 = 750;

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut c = command(tools.ffmpeg());
    c.args(["-nostdin", "-v", "error", "-filter_threads", "1"]);
    c
}

fn read_output(c: &mut Command) -> Result<Vec<u8>> {
    let result = c.output().with_context(|| format!("start {c:?}"))?;
    ensure!(
        result.status.success(),
        "{c:?} failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(result.stdout)
}

fn texture(x: usize, y: usize) -> u8 {
    // An irregular two-scale high-contrast field with texture on all four
    // borders. The picture is stationary on purpose: a measured identity
    // is different from a flat frame rejected for lack of evidence.
    let cell = |i: usize, j: usize, seed: u32| {
        let v =
            seed ^ (i as u32).wrapping_mul(1_444_103_219) ^ (j as u32).wrapping_mul(2_202_501_003);
        let v = (v ^ (v >> 14)).wrapping_mul(3_398_400_679);
        (v ^ (v >> 15)) % 157
    };
    (25 + cell(x / 4, y / 4, 33) + cell(x / 11, y / 11, 79) / 3) as u8
}

fn original(tools: &MediaTools, path: &Path) -> Result<()> {
    let mut child = ffmpeg(tools)
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            "160x128",
            "-framerate",
            "24",
            "-color_range",
            "tv",
            "-i",
            "pipe:0",
            "-an",
            "-vf",
            "setsar=3/2",
            "-c:v",
            "libx264",
            "-qp",
            "0",
            "-threads:v",
            "1",
            "-preset",
            "ultrafast",
            "-bf",
            "0",
            "-video_track_timescale",
            "120000",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let write = (|| -> Result<()> {
        let mut f = vec![128; WIDTH * HEIGHT * 3 / 2];
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                f[y * WIDTH + x] = texture(x, y);
            }
        }
        let mut input = child.stdin.take().context("missing raw input pipe")?;
        for _ in 0..FPS {
            input.write_all(&f)?;
        }
        Ok(())
    })();
    let result = child.wait_with_output()?;
    ensure!(
        result.status.success(),
        "source generation: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    write
}

fn rot90(tools: &MediaTools, original: &Path, rotated: &Path) -> Result<()> {
    read_output(
        ffmpeg(tools)
            .args(["-display_rotation:v:0", "90", "-i"])
            .arg(original)
            .args([
                "-map",
                "0:v:0",
                "-c:v",
                "copy",
                "-video_track_timescale",
                "120000",
            ])
            .arg(rotated),
    )?;
    Ok(())
}

fn source_clock(
    tools: &MediaTools,
    source: &Path,
    rotated: bool,
    coded: (usize, usize, &str),
    frames: usize,
) -> Result<Vec<i64>> {
    let sibling = tools.ffmpeg().with_file_name("ffprobe");
    let probe_path = if sibling.is_file() {
        sibling.as_path()
    } else {
        Path::new("ffprobe")
    };
    let stdout = read_output(
        command(probe_path)
            .args([
                "-v", "error", "-select_streams", "v:0", "-show_frames", "-show_streams",
                "-show_entries",
                "stream=width,height,sample_aspect_ratio,time_base:stream_side_data=side_data_type,rotation:frame=pts,best_effort_timestamp",
                "-of", "json",
            ])
            .arg(source),
    )?;
    let data: Value = serde_json::from_slice(&stdout)?;
    let v = &data["streams"][0];
    ensure!(
        v["width"] == coded.0 as u64
            && v["height"] == coded.1 as u64
            && v["sample_aspect_ratio"] == coded.2
            && v["time_base"] == "1/120000",
        "incorrect coded fixture geometry/clock: {v}"
    );
    let rotation = v["side_data_list"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|row| row["side_data_type"] == "Display Matrix")
        })
        .and_then(|row| row["rotation"].as_i64());
    ensure!(
        rotation.map(i64::abs) == rotated.then_some(90),
        "wrong display matrix {rotation:?}"
    );
    let rows = data["frames"].as_array().context("no decoded source PTS")?;
    ensure!(rows.len() == frames);
    let mut pts = Vec::new();
    for (n, row) in rows.iter().enumerate() {
        let at = row["pts"].as_i64().context("missing physical source PTS")?;
        ensure!(
            at * FPS as i64 == n as i64 * TIMESCALE
                && row["best_effort_timestamp"].as_i64() == Some(at)
        );
        pts.push(at);
    }
    Ok(pts)
}

fn compare_profile(
    old: &MotionProfile,
    new: &MotionProfile,
    extent: [u32; 2],
    want: [u32; 2],
    absolute_pts: &[i64],
    label: &str,
) -> Result<()> {
    ensure!(extent == want, "{label}: {extent:?} != {want:?}");
    ensure!(
        old == new && serde_json::to_vec(old)? == serde_json::to_vec(new)?,
        "{label}: the public pre-existing profile was changed"
    );
    let clock = new
        .source_clock()
        .context("observed v3 source clock missing")?;
    ensure!((clock.time_base_num, clock.time_base_den) == (1, TIMESCALE as u32));
    ensure!(clock.first_pts == absolute_pts[0]);
    ensure!(
        clock
            .ticks
            .iter()
            .map(|&x| clock.first_pts + x as i64)
            .collect::<Vec<_>>()
            == absolute_pts,
        "{label}: physical relative PTS changed: {clock:?}"
    );
    ensure!(new.samples.len() == absolute_pts.len());
    eprintln!(
        "{label}: actual square extent={extent:?}, {} exact physical PTS from {}, {} measured pairs; unchanged profile",
        absolute_pts.len(), clock.first_pts,
        new.samples.iter().filter(|s| s.quality == MotionQuality::Measured).count()
    );
    Ok(())
}

#[test]
fn observed_extent_includes_sar_and_rotation_without_changing_either_pts_profile() -> Result<()> {
    let tools = MediaTools::discover().context("stock FFmpeg/FFprobe required")?;
    let temp = tempfile::tempdir()?;
    let a = temp.path().join("anamorphic.mp4");
    let b = temp.path().join("anamorphic rotation 90.mp4");
    original(&tools, &a)?;
    rot90(&tools, &a, &b)?;
    let token = AtomicBool::new(false);
    // Coded 160/128 × 3/2 = 15/8; rotation inverts it.
    // Contain the displayed rectangle: 320×round(320*8/15) for
    // landscape, and round(180*8/15)×180 for rotated portrait.
    for (path, rotated, want) in [(&a, false, [320, 171]), (&b, true, [96, 180])] {
        let physical = source_clock(&tools, path, rotated, (WIDTH, HEIGHT, "3:2"), FPS)?;
        let m = tools.probe(path)?;
        let seek_ticks = FROM_MS as i64 * TIMESCALE / 1_000;
        // First source picture at/after .137 s is native F4. The selected
        // physical frames are 4,6,..,20, with nonzero first post-seek PTS.
        let expected: Vec<_> = (4..=20)
            .step_by(2)
            .map(|i| physical[i] - seek_ticks)
            .collect();
        ensure!(expected[0] == 3_560);

        let old = analyze_similarity_pts(&tools, &m, FROM_MS, LENGTH_MS, &token)?;
        let (new, extent) =
            analyze_similarity_pts_with_extent(&tools, &m, FROM_MS, LENGTH_MS, &token)?;
        compare_profile(
            &old,
            &new,
            extent,
            want,
            &expected,
            &format!("full rotated={rotated}"),
        )?;
        ensure!(new.samples.iter().all(|s| s.x == 0.0 && s.y == 0.0));

        let old = analyze_similarity_background_pts(&tools, &m, FROM_MS, LENGTH_MS, &token);
        let new =
            analyze_similarity_background_pts_with_extent(&tools, &m, FROM_MS, LENGTH_MS, &token);
        match (old, new) {
            (Ok(old), Ok((new, extent))) => {
                compare_profile(
                    &old,
                    &new,
                    extent,
                    want,
                    &expected,
                    &format!("perimeter rotated={rotated}"),
                )?;
                ensure!(new.has_measurement());
                ensure!(new.samples.iter().all(|s| s.x == 0.0 && s.y == 0.0));
            }
            (Err(old), Err(new)) => {
                let reason = format!("{old:#}");
                ensure!(
                    reason == format!("{new:#}")
                        && reason.starts_with("Недостаточно согласованных краёв: подтверждено ")
                        && reason.contains(" из 8 пар."),
                    "not the same documented perimeter-consensus refusal: {old:#} / {new:#}"
                );
                eprintln!(
                    "static perimeter rotated={rotated}: unchanged coverage refusal: {reason}"
                );
            }
            (old, new) => anyhow::bail!("perimeter success/refusal changed: {old:?} / {new:?}"),
        }
        let canceled = AtomicBool::new(true);
        assert!(
            analyze_similarity_pts_with_extent(&tools, &m, FROM_MS, LENGTH_MS, &canceled).is_err()
        );
        assert!(analyze_similarity_background_pts_with_extent(
            &tools, &m, FROM_MS, LENGTH_MS, &canceled
        )
        .is_err());
    }
    Ok(())
}

const MOVING_W: usize = 320;
const MOVING_H: usize = 180;
const GRID_W: usize = MOVING_W / 8 + 2;
const GRID_H: usize = MOVING_H / 8 + 2;

// Fixed authored palette control grid from the independent moving-picture
// oracle (PCG64 seed 20261219, integer controls 30..203). Baking the tiny
// source grid keeps the test deterministic without Python or external files.
const GRID: [u8; GRID_W * GRID_H] = [
    163, 66, 148, 152, 170, 32, 113, 49, 38, 107, 130, 196, 79, 102, 86, 195, 162, 81, 81, 193,
    109, 182, 135, 81, 72, 178, 117, 165, 63, 183, 100, 34, 82, 166, 46, 77, 74, 104, 82, 127, 36,
    60, 149, 135, 124, 123, 133, 110, 115, 196, 147, 96, 196, 80, 63, 45, 156, 147, 42, 129, 111,
    41, 128, 150, 92, 114, 64, 106, 186, 81, 76, 99, 45, 113, 182, 193, 184, 85, 202, 168, 58, 137,
    43, 90, 190, 45, 39, 60, 147, 150, 58, 56, 34, 159, 190, 148, 42, 186, 116, 167, 86, 135, 31,
    133, 66, 42, 143, 76, 48, 158, 157, 44, 127, 113, 122, 109, 168, 73, 149, 201, 34, 121, 69, 97,
    161, 160, 34, 131, 39, 38, 162, 79, 190, 90, 82, 137, 66, 46, 182, 194, 145, 198, 113, 102,
    142, 171, 97, 84, 32, 64, 176, 37, 92, 179, 181, 65, 153, 41, 75, 154, 77, 160, 122, 74, 142,
    78, 107, 169, 81, 149, 151, 121, 125, 54, 55, 169, 150, 128, 187, 57, 132, 49, 59, 165, 55,
    179, 147, 196, 197, 147, 108, 153, 83, 64, 157, 164, 54, 118, 86, 175, 61, 196, 123, 49, 67,
    189, 197, 80, 118, 49, 119, 137, 47, 87, 45, 143, 153, 105, 121, 156, 56, 198, 56, 35, 74, 47,
    110, 152, 51, 201, 156, 151, 92, 194, 159, 139, 35, 48, 137, 94, 199, 132, 157, 39, 192, 148,
    68, 34, 32, 109, 120, 160, 184, 43, 118, 43, 192, 110, 119, 190, 106, 44, 182, 144, 41, 52,
    196, 54, 90, 65, 94, 133, 85, 78, 105, 43, 122, 79, 96, 109, 159, 47, 101, 98, 118, 149, 35,
    175, 50, 70, 154, 134, 139, 51, 142, 177, 54, 178, 115, 52, 163, 99, 32, 121, 117, 54, 115, 34,
    114, 86, 152, 161, 135, 108, 161, 193, 155, 105, 54, 123, 56, 192, 199, 32, 201, 150, 50, 68,
    118, 160, 54, 102, 175, 82, 152, 37, 96, 66, 139, 140, 181, 157, 126, 160, 60, 202, 135, 112,
    91, 71, 143, 98, 124, 161, 200, 181, 141, 140, 65, 140, 200, 117, 164, 53, 140, 200, 69, 88,
    120, 143, 194, 200, 50, 194, 201, 115, 184, 46, 144, 54, 96, 46, 37, 57, 86, 67, 196, 35, 137,
    59, 56, 78, 130, 146, 98, 120, 146, 60, 61, 46, 46, 98, 34, 97, 98, 126, 160, 99, 155, 179,
    120, 43, 50, 78, 95, 79, 133, 74, 193, 117, 57, 67, 121, 101, 48, 92, 147, 95, 177, 63, 141,
    200, 41, 66, 157, 53, 129, 80, 106, 106, 93, 159, 200, 167, 58, 168, 169, 148, 143, 71, 89, 41,
    86, 171, 144, 165, 185, 66, 76, 171, 102, 173, 184, 134, 148, 173, 107, 132, 112, 151, 153,
    191, 45, 106, 95, 135, 172, 130, 59, 154, 170, 112, 61, 120, 89, 165, 68, 95, 166, 189, 169,
    81, 93, 101, 170, 103, 149, 139, 152, 187, 99, 77, 41, 33, 69, 82, 146, 89, 39, 101, 148, 185,
    96, 109, 110, 162, 123, 49, 89, 173, 62, 199, 74, 120, 84, 194, 37, 91, 54, 36, 93, 186, 120,
    174, 56, 132, 191, 34, 150, 78, 30, 46, 125, 127, 34, 94, 135, 83, 196, 179, 185, 182, 113,
    170, 196, 77, 193, 69, 154, 94, 162, 94, 45, 48, 115, 65, 64, 154, 158, 104, 153, 145, 91, 73,
    60, 113, 83, 98, 101, 120, 118, 146, 109, 60, 106, 183, 61, 118, 132, 167, 119, 122, 49, 51,
    174, 202, 146, 76, 43, 121, 148, 46, 91, 188, 105, 115, 97, 69, 195, 131, 97, 39, 97, 107, 76,
    33, 31, 168, 112, 66, 65, 96, 97, 35, 162, 111, 201, 58, 35, 79, 75, 57, 38, 156, 158, 116,
    148, 74, 111, 185, 46, 39, 44, 164, 158, 54, 186, 75, 46, 131, 192, 190, 148, 153, 72, 101,
    163, 180, 77, 116, 36, 110, 107, 114, 39, 42, 30, 108, 150, 187, 107, 89, 140, 103, 123, 169,
    131, 40, 136, 172, 56, 180, 198, 93, 191, 38, 73, 70, 40, 91, 172, 148, 190, 108, 124, 110, 80,
    123, 51, 167, 119, 105, 30, 136, 107, 139, 150, 192, 68, 163, 173, 151, 171, 175, 199, 165, 85,
    171, 93, 174, 134, 41, 34, 176, 143, 165, 104, 133, 175, 41, 168, 65, 44, 70, 75, 141, 194,
    138, 191, 157, 163, 182, 179, 120, 143, 73, 122, 34, 49, 54, 140, 181, 74, 44, 119, 37, 45,
    170, 51, 112, 72, 70, 44, 162, 45, 161, 150, 133, 185, 168, 39, 167, 175, 96, 121, 49, 61, 76,
    84, 61, 166, 181, 133, 87, 67, 104, 30, 140, 115, 118, 65, 113, 107, 39, 188, 123, 171, 56,
    121, 101, 166, 136, 195, 132, 139, 135, 38, 129, 141, 50, 166, 188, 115, 78, 84, 120, 66, 112,
    130, 178, 126, 52, 115, 185, 64, 175, 55, 105, 82, 42, 176, 66, 142, 150, 196, 116, 101, 181,
    64, 63, 81, 150, 80, 148, 129, 103, 87, 140, 149, 54, 165, 157, 182, 187, 54, 90, 91, 198, 60,
    79, 47, 171, 150, 154, 170, 114, 198, 181, 42, 152, 130, 68, 156, 46, 98, 194, 159, 189, 190,
    60, 193, 111, 188, 174, 173, 180, 68, 95, 200, 183, 201, 95, 194, 187, 85, 42, 113, 146, 115,
    90, 153, 144, 179, 104, 92, 72, 190, 180, 64, 106, 70, 131, 161, 162, 184, 59, 177, 108, 158,
    47, 191, 89, 52, 173, 166, 142, 32, 159, 78, 191, 134, 149, 147, 165, 100, 197, 104, 145, 202,
    39, 179, 103, 199, 147, 166, 141, 117, 39, 146, 106, 191, 73, 32, 160, 158, 31, 45, 199, 143,
    161, 189, 93, 140, 38, 106, 191, 120, 101, 52, 198, 33, 66, 92, 164, 167, 201, 140, 106, 129,
    144, 167, 157, 119, 187, 62, 143, 195, 193, 189, 74, 92, 158, 33, 74, 164, 72, 183, 178, 157,
    192, 74, 168, 128, 126, 160, 135, 176, 108,
];

fn moving_original(tools: &MediaTools, path: &Path) -> Result<()> {
    let mut child = ffmpeg(tools)
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            "320x180",
            "-framerate",
            "24",
            "-i",
            "pipe:0",
            "-an",
            "-vf",
            "setsar=1",
            "-c:v",
            "libx264",
            "-crf",
            "15",
            "-threads:v",
            "1",
            "-preset",
            "veryfast",
            "-bf",
            "2",
            "-x264-params",
            "colorprim=bt709:transfer=bt709:colormatrix=bt709:fullrange=off",
            "-video_track_timescale",
            "120000",
            "-movflags",
            "+write_colr",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let write = (|| -> Result<()> {
        const AREA: usize = MOVING_W * MOVING_H;
        let mut plate = vec![0_u8; AREA];
        for y in 0..MOVING_H {
            for x in 0..MOVING_W {
                let (u, v) = ((x % 8) as i32, (y % 8) as i32);
                let top = y / 8 * GRID_W + x / 8;
                let [a, b, c, d] =
                    [top, top + 1, top + GRID_W, top + GRID_W + 1].map(|i| i32::from(GRID[i]));
                let value =
                    (a * (8 - u) * (8 - v) + b * u * (8 - v) + c * (8 - u) * v + d * u * v + 32)
                        / 64;
                let grain = (((x * 17 + y * 13) % 7) as i32 - 3) * 2;
                plate[y * MOVING_W + x] = (value + grain).clamp(16, 220) as u8;
            }
        }
        let mut f = vec![128_u8; AREA * 3 / 2];
        let mut input = child.stdin.take().context("missing moving source pipe")?;
        for n in 0..2 * FPS {
            let k = 2 * (n / 2);
            // Cyclic shift of textured original, exactly +2px / -2px per
            // selected frame, so all four sides carry coherent information.
            for y in 0..MOVING_H {
                let source_y = (y + k) % MOVING_H;
                for x in 0..MOVING_W {
                    let source_x = (MOVING_W + x - k) % MOVING_W;
                    f[y * MOVING_W + x] = plate[source_y * MOVING_W + source_x];
                }
            }
            f[AREA..AREA * 5 / 4].fill(128);
            for y in (5..9).chain(MOVING_H / 2 - 9..MOVING_H / 2 - 5) {
                for group in 0..20 {
                    let high = match group {
                        0 | 19 => true,
                        1 | 18 => false,
                        2..=9 => n >> (group - 2) & 1 != 0,
                        _ => n >> (group - 10) & 1 == 0,
                    };
                    let pos = AREA + y * (MOVING_W / 2) + 4 + group * 3;
                    f[pos..pos + 3].fill(if high { 221 } else { 35 });
                }
            }
            input.write_all(&f)?;
        }
        Ok(())
    })();
    let result = child.wait_with_output()?;
    ensure!(
        result.status.success(),
        "moving source generation: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    write
}

#[test]
fn real_coherent_background_reports_extent_with_the_exact_unmodified_moving_profile() -> Result<()>
{
    let tools = MediaTools::discover().context("stock FFmpeg/FFprobe required")?;
    let tmp = tempfile::tempdir()?;
    let file = tmp.path().join("coherently moving background.mov");
    moving_original(&tools, &file)?;
    let physical = source_clock(&tools, &file, false, (MOVING_W, MOVING_H, "1:1"), 2 * FPS)?;
    let expected: Vec<_> = (6..=28)
        .step_by(2)
        .map(|i| physical[i] - physical[6])
        .collect();
    let m = tools.probe(&file)?;
    let cancel = AtomicBool::new(false);
    let old = analyze_similarity_background_pts(&tools, &m, 250, 1_000, &cancel)
        .context("legacy moving perimeter analysis must succeed")?;
    let (new, extent) =
        analyze_similarity_background_pts_with_extent(&tools, &m, 250, 1_000, &cancel)
            .context("extent-bearing moving perimeter analysis must succeed")?;
    compare_profile(
        &old,
        &new,
        extent,
        [320, 180],
        &expected,
        "moving perimeter",
    )?;
    let good = new
        .samples
        .iter()
        .skip(1)
        .filter(|s| s.quality == MotionQuality::Measured);
    ensure!(
        good.clone().count() >= 9,
        "test requires reliably measured background path"
    );
    for (i, s) in new.samples.iter().enumerate().skip(1) {
        if s.quality == MotionQuality::Measured {
            let error = (f64::from(s.x) * MOVING_W as f64 - 2.0 * i as f64)
                .hypot(f64::from(s.y) * MOVING_H as f64 + 2.0 * i as f64);
            ensure!(
                error < 3.0,
                "source picture {i} displacement missed authored path: {error:.3}px"
            );
        }
    }
    Ok(())
}
