//! Independent physical source clocks and authored texture oracle, real local FFmpeg.
//! No generated expected values use tracker output or Program estimator code.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    media::{command, MediaTools},
    motion_dna::{self, MotionQuality},
    motion_dna_roi::{analyze_subject_roi, load_subject_roi_anchor, SubjectRoi},
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};
const W: usize = 320;
const H: usize = 180;
const SCALE: i64 = 120_000;
const START: u64 = 250;
const LEN: u64 = 1125;

#[derive(Clone, Copy)]
enum Target {
    Moving,
    Still,
    Occluded,
}

fn hash_tile(x: i32, y: i32, salt: u32) -> u8 {
    let a = (x as u32).wrapping_mul(0x85eb_ca6b) ^ (y as u32).wrapping_mul(0xc2b2_ae35) ^ salt;
    let b = (a ^ (a >> 16)).wrapping_mul(0x27d4_eb2d);
    ((b ^ (b >> 13)) & 0xff) as u8
}

fn field(x: i32, y: i32, salt: u32) -> u8 {
    let a = u16::from(hash_tile(x.div_euclid(3), y.div_euclid(3), salt));
    let b = u16::from(hash_tile(x, y, salt ^ 0xfe91_21d2));
    (24 + (a * 3 + b) / 5) as u8
}

fn target_at(physical_frame: i64, fps: i64, kind: Target) -> (i32, i32) {
    let t = physical_frame * 120 / fps;
    if matches!(kind, Target::Still) {
        return (125, 52);
    }
    let dx = (t / 4) as i32;
    let dy = if t < 100 { t / 7 } else { (200 - t) / 7 } as i32;
    (125 + dx, 52 + dy)
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut cmd = command(tools.ffmpeg());
    cmd.args(["-v", "error", "-nostdin", "-filter_threads", "1"]);
    cmd
}

fn source_movie(
    tools: &MediaTools,
    path: &Path,
    fps: i64,
    kind: Target,
    frames: Option<&str>,
) -> Result<()> {
    let rate = fps.to_string();
    let mut cmd = ffmpeg(tools);
    cmd.args([
        "-f",
        "rawvideo",
        "-pixel_format",
        "gray",
        "-video_size",
        "320x180",
        "-framerate",
        &rate,
        "-i",
        "pipe:0",
    ]);
    if let Some(graph) = frames {
        cmd.args(["-vf", graph, "-fps_mode", "passthrough"]);
    }
    let mut child = cmd
        .args([
            "-an",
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
            "-pix_fmt",
            "yuv420p",
            "-video_track_timescale",
            "120000",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().context("raw source generator pipe")?;
    let mut pixels = vec![0; W * H];
    for i in 0..(fps * 3 / 2) {
        let t = i * 120 / fps;
        let (px, py) = target_at(i, fps, kind);
        for y in 0..H as i32 {
            for x in 0..W as i32 {
                let (rx, ry) = (x - px, y - py);
                let v = if (0..60).contains(&rx) && (0..64).contains(&ry) {
                    if matches!(kind, Target::Occluded) && t >= 88 {
                        // Remain fully obstructed at the old and expected new position.
                        106
                    } else {
                        field(rx + 17, ry + 9, 0x577_212d)
                    }
                } else if y >= 122 && x < 76 {
                    112
                } else {
                    // Independent, textured background, translated left and down.
                    field(x + (t / 3) as i32, y - (t / 5) as i32, 0x981_221c)
                };
                pixels[y as usize * W + x as usize] = v;
            }
        }
        input.write_all(&pixels)?;
    }
    drop(input);
    let done = child.wait_with_output()?;
    ensure!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
    Ok(())
}

fn independently_probed_pts(tools: &MediaTools, path: &Path) -> Result<Vec<i64>> {
    let bin = tools.ffmpeg().with_file_name("ffprobe");
    let local = Path::new("ffprobe");
    let p = command(if bin.is_file() { bin.as_path() } else { local })
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_streams",
            "-show_entries",
            "frame=pts:stream=time_base,start_pts",
            "-of",
            "json",
        ])
        .arg(path)
        .output()?;
    ensure!(p.status.success(), "{}", String::from_utf8_lossy(&p.stderr));
    let j: Value = serde_json::from_slice(&p.stdout)?;
    assert_eq!(j["streams"][0]["time_base"].as_str(), Some("1/120000"));
    // FFmpeg's accurate input seek is relative to recording start. Keep
    // ordinal 0 in this VFR fixture and pin that invariant independently.
    assert_eq!(j["streams"][0]["start_pts"].as_i64(), Some(0));
    Ok(j["frames"]
        .as_array()
        .context("no independent physical frame PTS")?
        .iter()
        .map(|f| f["pts"].as_i64().expect("numeric PTS"))
        .collect())
}

fn independently_select(pts: &[i64]) -> Vec<i64> {
    let offset = START as i64 * (SCALE / 1000);
    let end = offset + LEN as i64 * (SCALE / 1000);
    let mut last_bucket = None;
    let mut prev_accepted = None;
    let mut selected = Vec::new();
    for &t in pts.iter().filter(|&&t| t >= offset && t < end) {
        let bucket = (t - offset) * 12 / SCALE;
        let first = last_bucket != Some(bucket);
        last_bucket = Some(bucket);
        if first && prev_accepted.is_none_or(|prev| (t - prev) * 24 >= SCALE) {
            selected.push(t);
            prev_accepted = Some(t);
        }
    }
    selected
}

fn region(first: i64, kind: Target) -> SubjectRoi {
    let pos = target_at(first, 120, kind);
    SubjectRoi {
        x0: pos.0 as u32 + 10,
        y0: pos.1 as u32 + 10,
        x1: pos.0 as u32 + 49,
        y1: pos.1 as u32 + 48,
    }
}

#[test]
fn physical_subject_xy_is_independent_from_background_and_uses_all_real_selected_ticks(
) -> Result<()> {
    let root = tempfile::tempdir()?;
    let tools = MediaTools::discover()?;
    let keep_going = AtomicBool::new(false);
    for (label, rate, kind, filter) in [
        ("CFR24", 24, Target::Moving, None),
        ("CFR60", 60, Target::Still, None),
        ("CFR120", 120, Target::Moving, None),
        (
            "VFR",
            120,
            Target::Moving,
            Some("select=eq(n\\,0)+gt(mod(n\\,20)\\,2)"),
        ),
    ] {
        let path = root.path().join(format!("Own texture {label}.mp4"));
        source_movie(&tools, &path, rate, kind, filter)?;
        let physical = independently_probed_pts(&tools, &path)?;
        let expected = independently_select(&physical);
        assert!(expected.len() >= 12, "{label}: {expected:?}");
        if filter.is_some() {
            assert!(expected.windows(3).any(|q| q[2] - q[1] != q[1] - q[0]));
        }
        let frame_index = |p: i64| -> i64 {
            assert_eq!(p % (SCALE / rate), 0);
            p / (SCALE / rate)
        };
        let first = expected[0];
        let m = tools.probe(&path)?;
        let actual = load_subject_roi_anchor(&tools, &m, START, LEN, &keep_going)?;
        assert_eq!((actual.width, actual.height), (320, 180));
        assert_eq!((actual.time_base_num, actual.time_base_den), (1, 120000));
        assert_eq!(actual.pts, first - START as i64 * 120);
        let roi = region(first / 1000, kind);
        let fit = analyze_subject_roi(&tools, &m, START, LEN, &actual, roi, &keep_going)
            .with_context(|| {
                format!("valid physical {label} locked ROI with independent background")
            })?;
        let z = fit.source_clock().context("exact observed motion clock")?;
        assert_eq!(
            (z.first_pts, z.time_base_num, z.time_base_den),
            (actual.pts, 1, 120000)
        );
        let observed: Vec<i64> = z.ticks.iter().map(|&p| first + p as i64).collect();
        assert_eq!(
            observed, expected,
            "{label}: no synthetic or missing observation"
        );
        let start = target_at(frame_index(first), rate, kind);
        let mut largest = 0.0_f32;
        for (i, (&p, s)) in observed.iter().zip(&fit.samples).enumerate() {
            let q = target_at(frame_index(p), rate, kind);
            let dx = (s.x * W as f32 - (q.0 - start.0) as f32).abs();
            let dy = (s.y * H as f32 - (q.1 - start.1) as f32).abs();
            largest = largest.max(dx).max(dy);
            assert!(
                dx <= 1.0 && dy <= 1.0,
                "{label} physical {p}: target {q:?}, sample {s:?}"
            );
            assert_eq!(
                s.quality,
                if i == 0 {
                    MotionQuality::Anchor
                } else {
                    MotionQuality::Measured
                }
            );
            assert!(s.confidence.is_finite() && s.confidence > 0.0 && s.confidence <= 1.0);
        }
        let stage = fit.similarity.as_ref().unwrap();
        assert!(stage.translation_enabled && !stage.roll_enabled && !stage.zoom_enabled);
        let file = root.path().join(format!("{label}.kmotion"));
        motion_dna::write_new(&file, &fit)?;
        let wire: Value = serde_json::from_slice(&fs::read(&file)?)?;
        assert_eq!(wire["version"], 3);
        assert!(!fs::read_to_string(&file)?.contains("Own texture"));
        assert_eq!(motion_dna::read(&file)?, fit);
        eprintln!("REAL {label} {} independently selected original pictures, worst fitted error {largest:.8}px", observed.len());
        fs::remove_file(&path)?;
        assert_eq!(motion_dna::read(&file)?, fit);
        assert!(actual.verify_subject_roi_source(&m, START, LEN).is_err());
    }
    Ok(())
}

#[test]
fn flat_occluded_large_gap_and_stale_source_never_publish_a_new_roi_profile() -> Result<()> {
    let root = tempfile::tempdir()?;
    let tools = MediaTools::discover()?;
    let later = AtomicBool::new(false);
    let media_file = root.path().join("Own source non-destructive.mp4");
    source_movie(&tools, &media_file, 24, Target::Moving, None)?;
    let m = tools.probe(&media_file)?;
    let anchor = load_subject_roi_anchor(&tools, &m, START, LEN, &later)?;
    let stale_roi = region(30, Target::Moving);
    let flat = SubjectRoi {
        x0: 20,
        y0: 135,
        x1: 58,
        y1: 163,
    };
    assert!(analyze_subject_roi(&tools, &m, START, LEN, &anchor, flat, &later).is_err());
    assert!(analyze_subject_roi(&tools, &m, START + 1, LEN, &anchor, stale_roi, &later).is_err());
    assert!(analyze_subject_roi(
        &tools,
        &m,
        START,
        LEN,
        &anchor,
        stale_roi,
        &AtomicBool::new(true)
    )
    .is_err());
    let moved = root.path().join("Original inode kept.mp4");
    fs::rename(&media_file, &moved)?;
    fs::copy(&moved, &media_file)?;
    assert!(analyze_subject_roi(&tools, &m, START, LEN, &anchor, stale_roi, &later).is_err());
    for (label, kind, filter) in [
        ("occlusion", Target::Occluded, None),
        (
            "hard cadence gap",
            Target::Moving,
            Some("select=not(between(n\\,17\\,25))"),
        ),
    ] {
        let p = root.path().join(format!("{label}.mp4"));
        source_movie(&tools, &p, 24, kind, filter)?;
        let media = tools.probe(&p)?;
        let input = load_subject_roi_anchor(&tools, &media, START, LEN, &later)?;
        let err =
            analyze_subject_roi(&tools, &media, START, LEN, &input, stale_roi, &later).unwrap_err();
        eprintln!("REFUSED {label}: {err:#}");
    }
    Ok(())
}
