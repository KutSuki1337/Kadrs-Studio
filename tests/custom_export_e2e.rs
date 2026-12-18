//! Real FFmpeg custom-export regression. The independent visual oracle decodes
//! every exported frame with passthrough timestamps, never fabricating duplicates.

use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    media::MediaTools,
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    io::{Read, Write},
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::tempdir;

const SOURCE_W: usize = 1920;
const SOURCE_H: usize = 1080;
const SOURCE_FPS: usize = 60;
const SOURCE_FRAMES: usize = 30;
const OUT_W: usize = 2560;
const OUT_H: usize = 1440;
const OUT_FPS: usize = 120;

fn run(cmd: &mut Command) -> Output {
    let output = cmd
        .output()
        .unwrap_or_else(|e| panic!("start {cmd:?}: {e}"));
    assert!(
        output.status.success(),
        "{cmd:?}: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut cmd = Command::new(tools.ffmpeg());
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
    cmd
}

fn fixture(tools: &MediaTools, dst: &Path) {
    // A genuinely changing high-entropy source makes the target rate observable.
    // The test writes a lossless source via one reusable frame, not a raw movie.
    let mut child = ffmpeg(tools)
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            "1920x1080",
            "-framerate",
            "60",
            "-i",
            "pipe:0",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=910:sample_rate=48000:duration=0.5",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "ffv1",
            "-threads:v",
            "4",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(dst)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut frame = vec![0u8; SOURCE_W * SOURCE_H * 3 / 2];
    let mut state = 0x7d13_5a80u32;
    let write = (|| {
        for n in 0..SOURCE_FRAMES {
            for p in &mut frame {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                *p = 16 + (state >> 25) as u8 + ((state >> 10) & 63) as u8;
            }
            // Five bits and their complements.
            for y in 40..122 {
                let row = &mut frame[y * SOURCE_W..(y + 1) * SOURCE_W];
                row.fill(34);
                for bit in 0..5 {
                    let one = (n & (1 << bit)) != 0;
                    let level = |v| if v { 219 } else { 31 };
                    let x = 56 + 148 * (2 * bit);
                    row[x..x + 86].fill(level(one));
                    row[x + 148..x + 234].fill(level(!one));
                }
            }
            // A second independent ID locates a stripe. Interpolation also
            // moves/broadens it or makes a second stripe, even if a bit rounds.
            let marker_x = 48 + n * 59;
            for y in 210..281 {
                let row = &mut frame[y * SOURCE_W..(y + 1) * SOURCE_W];
                row.fill(30);
                row[marker_x..marker_x + 48].fill(221);
            }
            input.write_all(&frame)?;
        }
        Ok::<(), std::io::Error>(())
    })();
    drop(input);
    let status = child.wait_with_output().unwrap();
    assert!(
        write.is_ok() && status.status.success(),
        "write fixture {write:?}: {}",
        String::from_utf8_lossy(&status.stderr)
    );
}

fn json_probe(tools: &MediaTools, path: &Path, args: &[&str]) -> Value {
    let sibling = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let mut ffprobe = if sibling.is_file() {
        Command::new(sibling)
    } else {
        Command::new("ffprobe")
    };
    let output = run(ffprobe
        .args(["-v", "error"])
        .args(args)
        .args(["-of", "json"])
        .arg(path));
    serde_json::from_slice(&output.stdout).unwrap()
}

fn number(value: &Value) -> f64 {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or_else(|| panic!("expected numeric ffprobe field, got {value}"))
}

fn packet_bytes_and_check_clock(
    tools: &MediaTools,
    path: &Path,
    frames: usize,
    fps: usize,
    time_tolerance_s: f64,
) -> u64 {
    let result = json_probe(
        tools,
        path,
        &[
            "-select_streams",
            "v:0",
            "-show_packets",
            "-show_entries",
            "packet=pts_time,duration_time,size",
        ],
    );
    let packets = result["packets"].as_array().unwrap();
    assert_eq!(packets.len(), frames, "{path:?}");
    let mut by_pts: Vec<_> = packets
        .iter()
        .map(|p| (number(&p["pts_time"]), number(&p["duration_time"])))
        .collect();
    by_pts.sort_by(|a, b| a.0.total_cmp(&b.0)); // B-frames arrive in decode order.
    let step = 1.0 / fps as f64;
    for (n, (pts, duration)) in by_pts.into_iter().enumerate() {
        assert!(
            (pts - n as f64 * step).abs() <= time_tolerance_s
                && (duration - step).abs() <= time_tolerance_s,
            "{path:?} packet {n}: {pts:.6}s + {duration:.6}s, expected {:.6}s + {step:.6}s",
            n as f64 * step
        );
    }
    packets
        .iter()
        .map(|p| p["size"].as_str().unwrap().parse::<u64>().unwrap())
        .sum()
}

fn decode_all_marker_pairs(tools: &MediaTools, path: &Path) -> Vec<usize> {
    let mut decoder = ffmpeg(tools)
        .args(["-threads", "2", "-i"])
        .arg(path)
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
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = decoder.stdout.take().unwrap();
    let mut frame = vec![0u8; OUT_W * OUT_H];
    let px = |x: usize| x * OUT_W / SOURCE_W;
    let py = |y: usize| y * OUT_H / SOURCE_H;
    let mut ids = Vec::new();
    let mut errors = Vec::new();
    for index in 0..SOURCE_FRAMES * 2 {
        if let Err(e) = out.read_exact(&mut frame) {
            errors.push(format!("raw decode stopped at frame {index}: {e}"));
            break;
        }
        let row = &frame[py(80) * OUT_W..(py(80) + 1) * OUT_W];
        let strong = |center: usize| {
            let at = px(center);
            let area = &row[at - 14..at + 15];
            u32::from(area.iter().copied().map(u16::from).sum::<u16>()) / area.len() as u32
        };
        let mut id = 0;
        for bit in 0..5 {
            let first = strong(99 + 296 * bit);
            let second = strong(247 + 296 * bit);
            if first > 180 && second < 65 {
                id |= 1 << bit;
            } else if !(first < 65 && second > 180) {
                errors.push(format!(
                    "frame {index}, bit {bit}: non-complementary or mixed {first}/{second}"
                ));
            }
        }
        ids.push(id);
        let moving = &frame[py(244) * OUT_W..(py(244) + 1) * OUT_W];
        let bright: Vec<_> = moving
            .iter()
            .enumerate()
            .filter_map(|(x, &luma)| (luma >= 160).then_some(x))
            .collect();
        let marker_x = 48 + (index / 2) * 59;
        let expected_left = px(marker_x);
        let expected_right = px(marker_x + 48) - 1;
        if bright.len().abs_diff(expected_right - expected_left + 1) > 4
            || bright.first().is_none_or(|x| x.abs_diff(expected_left) > 2)
            || bright.last().is_none_or(|x| x.abs_diff(expected_right) > 2)
        {
            errors.push(format!(
                "frame {index}: moving stripe {:?}..{:?}, {} white pixels, expected {expected_left}..{expected_right}",
                bright.first(), bright.last(), bright.len()
            ));
        }
    }
    let excess = std::io::copy(&mut out, &mut std::io::sink()).unwrap();
    drop(out);
    let decode = decoder.wait_with_output().unwrap();
    assert!(
        errors.is_empty() && excess == 0 && decode.status.success(),
        "{}; {excess} extra decoded bytes; FFmpeg: {}",
        errors.join("\n"),
        String::from_utf8_lossy(&decode.stderr)
    );
    ids
}

fn pcm(tools: &MediaTools, path: &Path) -> Vec<u8> {
    run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:a:0",
        "-ac",
        "1",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))
    .stdout
}

#[test]
fn export_upsamples_by_ordered_frame_pairs_and_applies_actual_target_rate() {
    let tools = MediaTools::discover().expect("FFmpeg/ffprobe with FFV1, x264 and AAC");
    let dir = tempdir().unwrap();
    let path = dir.path().join("high entropy frame ids 1080p60.mkv");
    fixture(&tools, &path);
    let _ = packet_bytes_and_check_clock(&tools, &path, SOURCE_FRAMES, SOURCE_FPS, 0.0007);

    let mut project = Timeline::default();
    project.base.width = SOURCE_W as u32;
    project.base.height = SOURCE_H as u32;
    project.base.fps = SOURCE_FPS as u32;
    project.append_video(tools.probe(&path).unwrap()).unwrap();
    assert_eq!(project.duration_ms(), 500);
    project.validate().unwrap();
    let unchanged = project.clone();

    let requested = ExportSettings {
        width: OUT_W as u32,
        height: OUT_H as u32,
        fps: OUT_FPS as u32,
        video_rate: VideoRate::TargetKbps(100_000),
        audio_kbps: 320,
    };
    let high = dir.path().join("custom 1440p120 target 100 Mbps.mp4");
    let low = dir.path().join("custom 1440p120 target 12 Mbps.mp4");
    render_with_settings(&tools, &project, &high, &requested, |_| {}).unwrap();
    let low_settings = ExportSettings {
        video_rate: VideoRate::TargetKbps(12_000),
        ..requested
    };
    render_with_settings(&tools, &project, &low, &low_settings, |_| {}).unwrap();
    assert_eq!(project, unchanged, "render mutated the authored project");
    for path in [&high, &low] {
        let info = json_probe(
            &tools,
            path,
            &[
                "-show_streams",
                "-show_entries",
                "stream=codec_name,codec_type,width,height,r_frame_rate,nb_frames,duration,pix_fmt",
            ],
        );
        let streams = info["streams"].as_array().unwrap();
        assert_eq!(streams.len(), 2);
        let video = &streams[0];
        let audio = &streams[1];
        assert_eq!(video["codec_name"], "h264");
        assert_eq!(video["pix_fmt"], "yuv420p");
        assert_eq!(video["width"], OUT_W as u64);
        assert_eq!(video["height"], OUT_H as u64);
        assert_eq!(video["r_frame_rate"], "120/1");
        assert_eq!(number(&video["nb_frames"]) as usize, SOURCE_FRAMES * 2);
        assert!((number(&video["duration"]) - 0.5).abs() < 0.00001);
        assert_eq!(audio["codec_name"], "aac");
        assert!((number(&audio["duration"]) - 0.5).abs() < 0.001);
    }
    let ids = decode_all_marker_pairs(&tools, &high);
    let expected: Vec<_> = (0..SOURCE_FRAMES).flat_map(|id| [id, id]).collect();
    assert_eq!(
        ids, expected,
        "every exact source picture must appear twice, in order"
    );

    let high_bytes =
        packet_bytes_and_check_clock(&tools, &high, SOURCE_FRAMES * 2, OUT_FPS, 0.000002);
    let low_bytes =
        packet_bytes_and_check_clock(&tools, &low, SOURCE_FRAMES * 2, OUT_FPS, 0.000002);
    let kbps = |payload_bytes| payload_bytes as f64 * 8.0 / (0.5 * 1000.0);
    eprintln!(
        "real 1080p60→1440p120 IDs: {ids:?}; measured video payload rate on changing texture:          target 100000 → {:.1} kbps ({high_bytes} B), target 12000 → {:.1} kbps ({low_bytes} B)",
        kbps(high_bytes), kbps(low_bytes),
    );
    assert!(
        high_bytes * 4 > low_bytes * 5,
        "high request failed to materially increase video bitrate"
    );
    // Broad fixture-specific anti-burst regression, not a hard-cap promise.
    for (target, observed) in [(100_000.0, kbps(high_bytes)), (12_000.0, kbps(low_bytes))] {
        assert!(
            observed <= target * 1.6,
            "short fixture target {target} overshot excessively: {observed:.1} kbit/s"
        );
    }

    let high_pcm = pcm(&tools, &high);
    assert_eq!(
        high_pcm,
        pcm(&tools, &low),
        "only video bitrate was changed"
    );
    assert!(
        high_pcm
            .chunks_exact(2)
            .any(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > 2000),
        "decoded input tone became silent"
    );
}
