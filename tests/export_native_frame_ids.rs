//! Native temporal proof for high-rate export. IDs belong to the visible
//! image, not container tags, and every native video frame is checked.
use anyhow::{ensure, Context, Result};
use kadrs::compose::render_with_settings;
use kadrs::export_settings::{ExportSettings, VideoRate};
use kadrs::media::MediaTools;
use kadrs::timeline::Timeline;
use serde_json::Value;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;

const W: usize = 2_560;
const H: usize = 1_440;
const FPS: usize = 120;
const FRAMES: usize = FPS;
const Y_BYTES: usize = W * H;
const CELL: usize = 64;
const CODE_X: usize = 128;
const CODE_Y: usize = 128;
const CODE_HEIGHT: usize = 96;
const CODE_CELLS: usize = 24;
const CODE_W: usize = CELL * CODE_CELLS;
const SWEEP_Y: usize = 688;
const SWEEP_STRIP: usize = 16;
const LEFT_GUARD: [bool; 4] = [false, true, false, true];
const RIGHT_GUARD: [bool; 4] = [true, true, false, false];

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

fn ffprobe(tools: &MediaTools) -> Command {
    let adjacent = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let executable = if adjacent.is_file() {
        adjacent
    } else {
        PathBuf::from("ffprobe")
    };
    Command::new(executable)
}

fn run(command: &mut Command) -> Result<Output> {
    let output = command
        .output()
        .with_context(|| format!("Cannot start {command:?}"))?;
    ensure!(
        output.status.success(),
        "{command:?} failed with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn code(id: usize) -> [bool; CODE_CELLS] {
    assert!(id < 128);
    let mut bits = [false; CODE_CELLS];
    bits[..4].copy_from_slice(&LEFT_GUARD);
    for bit in 0..7 {
        bits[4 + bit] = id & (1 << bit) != 0;
        bits[11 + bit] = !bits[4 + bit];
    }
    bits[18] = id.count_ones() % 2 == 1;
    bits[19] = !bits[18];
    bits[20..].copy_from_slice(&RIGHT_GUARD);
    bits
}

fn rectangular_luma(plane: &mut [u8], x: usize, y: usize, width: usize, height: usize, color: u8) {
    for row in y..y + height {
        let start = row * W + x;
        plane[start..start + width].fill(color);
    }
}

fn sweep_x(id: usize) -> usize {
    256 + id * 8
}

fn write_frames(output: &mut impl Write) -> io::Result<()> {
    // One source frame and one constant background, not a raw movie on disk.
    let mut backdrop = vec![70_u8; Y_BYTES];
    for y in 0..H {
        for x in 0..W {
            backdrop[y * W + x] = 50 + ((3 * (x / 142) + 7 * (y / 96)) % 59) as u8;
        }
    }
    let mut frame = vec![128_u8; Y_BYTES + Y_BYTES / 2];
    for id in 0..FRAMES {
        let y = &mut frame[..Y_BYTES];
        y.copy_from_slice(&backdrop);
        rectangular_luma(y, sweep_x(id), SWEEP_Y - 36, 112, 112, 212);
        rectangular_luma(y, 1_850 - 5 * id, 980 - (2 * id % 120), 152, 100, 147);
        for (index, bit) in code(id).into_iter().enumerate() {
            rectangular_luma(
                y,
                CODE_X + CELL * index,
                CODE_Y,
                CELL,
                CODE_HEIGHT,
                if bit { 234 } else { 18 },
            );
        }
        output.write_all(&frame)?;
    }
    Ok(())
}

fn make_source(tools: &MediaTools, path: &Path) -> Result<()> {
    let mut encoder = ffmpeg(tools)
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            "2560x1440",
            "-framerate",
            "120",
            "-i",
            "pipe:0",
            "-map",
            "0:v:0",
            "-an",
            "-fps_mode",
            "passthrough",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "18",
            "-bf",
            "0",
            "-threads:v",
            "4",
            "-video_track_timescale",
            "120000",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("Start native 1440p120 source encoder")?;
    let mut input = encoder.stdin.take().context("Missing native input pipe")?;
    let stderr = encoder
        .stderr
        .take()
        .context("Missing native encoder stderr")?;
    let log = thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr
            .take(32 * 1024)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let written = write_frames(&mut input);
    drop(input);
    let status = encoder.wait().context("Wait for native source encoder")?;
    let diagnostic = log
        .join()
        .map_err(|_| anyhow::anyhow!("Source encoder log reader panicked"))??;
    ensure!(
        status.success(),
        "Native source encoder failed: {}",
        String::from_utf8_lossy(&diagnostic)
    );
    written.context("Stream native source frames")?;
    Ok(())
}

#[derive(Debug)]
struct VideoProbe {
    numerator: i128,
    denominator: i128,
    pts: Vec<i64>,
}

fn integer(value: &Value, label: &str) -> Result<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|v| v.parse().ok()))
        .with_context(|| format!("Missing or non-integer {label}: {value}"))
}

fn rational(value: &Value, label: &str) -> Result<(i128, i128)> {
    let (a, b) = value
        .as_str()
        .and_then(|text| text.split_once('/'))
        .with_context(|| format!("Missing {label} rational: {value}"))?;
    let numerator: i128 = a.parse()?;
    let denominator: i128 = b.parse()?;
    ensure!(numerator > 0 && denominator > 0, "Invalid {label}: {value}");
    Ok((numerator, denominator))
}

fn at_exact_tick(
    label: &str,
    position: usize,
    timestamp: i64,
    numerator: i128,
    denominator: i128,
) -> Result<()> {
    ensure!(
        i128::from(timestamp) * numerator * FPS as i128 == position as i128 * denominator,
        "{label} {position}: PTS {timestamp} × {numerator}/{denominator}, expected {position}/{FPS} seconds"
    );
    Ok(())
}

fn validate_timestamps(tools: &MediaTools, path: &Path, label: &str) -> Result<VideoProbe> {
    let result = run(ffprobe(tools)
        .args([
            "-v", "error", "-select_streams", "v:0", "-threads", "4",
            "-count_frames", "-show_frames", "-show_streams", "-show_entries",
            "stream=codec_name,width,height,avg_frame_rate,r_frame_rate,time_base,nb_frames,nb_read_frames,start_pts,duration_ts:frame=pts,best_effort_timestamp",
            "-of", "json",
        ])
        .arg(path))?;
    let data: Value = serde_json::from_slice(&result.stdout)?;
    let stream = &data["streams"][0];
    ensure!(
        integer(&stream["width"], "stream width")? == W as i64
            && integer(&stream["height"], "stream height")? == H as i64,
        "{label}: expected native {W}×{H}, got {}×{}",
        stream["width"],
        stream["height"]
    );
    ensure!(
        stream["codec_name"] == "h264",
        "{label}: expected H.264, got {stream}"
    );
    for name in ["avg_frame_rate", "r_frame_rate"] {
        let (num, den) = rational(&stream[name], name)?;
        ensure!(
            num == den * FPS as i128,
            "{label}: wrong {name} {num}/{den}"
        );
    }
    for name in ["nb_frames", "nb_read_frames"] {
        ensure!(
            integer(&stream[name], name)? == FRAMES as i64,
            "{label}: {name} {}, expected {FRAMES}",
            stream[name]
        );
    }

    let (numerator, denominator) = rational(&stream["time_base"], "time_base")?;
    let initial = integer(&stream["start_pts"], "start_pts")?;
    ensure!(
        initial == 0,
        "{label}: native video does not start at zero: {initial}"
    );
    let duration = integer(&stream["duration_ts"], "duration_ts")?;
    ensure!(
        i128::from(duration) * numerator == denominator,
        "{label}: stream duration {duration} × {numerator}/{denominator}, expected exactly 1 second"
    );
    let frames = data["frames"]
        .as_array()
        .context("Missing decoded frames in ffprobe")?;
    ensure!(
        frames.len() == FRAMES,
        "{label}: decoded {} frames, expected {FRAMES}",
        frames.len()
    );
    let mut pts = Vec::with_capacity(FRAMES);
    for (index, frame) in frames.iter().enumerate() {
        let stored_pts = integer(&frame["pts"], "frame PTS")?;
        let decoded_pts = integer(&frame["best_effort_timestamp"], "decoded frame timestamp")?;
        ensure!(
            stored_pts == decoded_pts,
            "{label}: frame {index} PTS changed in decode"
        );
        at_exact_tick(
            &format!("{label} frame"),
            index,
            decoded_pts,
            numerator,
            denominator,
        )?;
        pts.push(decoded_pts);
    }

    let packets = run(ffprobe(tools)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_packets",
            "-show_entries",
            "packet=pts,dts,duration,size",
            "-of",
            "json",
        ])
        .arg(path))?;
    let packets: Value = serde_json::from_slice(&packets.stdout)?;
    let packets = packets["packets"]
        .as_array()
        .context("Missing demuxed video packets")?;
    ensure!(
        packets.len() == FRAMES,
        "{label}: demuxed {} packets, expected {FRAMES}",
        packets.len()
    );
    let mut packet_pts = Vec::with_capacity(FRAMES);
    let mut video_packet_bytes = 0_u64;
    let first_dts = integer(&packets[0]["dts"], "initial packet DTS")?;
    for (index, packet) in packets.iter().enumerate() {
        packet_pts.push(integer(&packet["pts"], "packet PTS")?);
        let size = integer(&packet["size"], "video packet size")?;
        ensure!(size > 0, "{label}: empty video packet {index}");
        video_packet_bytes = video_packet_bytes
            .checked_add(size as u64)
            .context("Video packet size sum overflow")?;
        let dts = integer(&packet["dts"], "packet DTS")?;
        at_exact_tick(
            &format!("{label} relative DTS"),
            index,
            dts - first_dts,
            numerator,
            denominator,
        )?;
        let duration = integer(&packet["duration"], "packet duration")?;
        at_exact_tick(
            &format!("{label} packet duration"),
            1,
            duration,
            numerator,
            denominator,
        )?;
    }
    // H.264 decode order can contain B-frames. The packet PTS must form
    // exactly the presentation grid, independent of the selected timescale.
    packet_pts.sort_unstable();
    for (index, &timestamp) in packet_pts.iter().enumerate() {
        at_exact_tick(
            &format!("{label} sorted packet"),
            index,
            timestamp,
            numerator,
            denominator,
        )?;
    }
    ensure!(
        packet_pts == pts,
        "{label}: packets and decoded frames describe different PTS"
    );
    eprintln!(
        "{label}: native {W}×{H} {FPS}p, {FRAMES} demux/decode frames, time base {numerator}/{denominator}, first/last PTS {}/{}, {} video packet bytes ({:.1} kbit/s over exact 1.0 s)",
        pts[0], pts[FRAMES - 1], video_packet_bytes, video_packet_bytes as f64 * 8.0 / 1000.0
    );
    Ok(VideoProbe {
        numerator,
        denominator,
        pts,
    })
}

fn mean(code_frame: &[u8], x: usize, y: usize) -> u32 {
    let mut sum = 0_u32;
    for row in y - 8..y + 8 {
        for col in x - 8..x + 8 {
            sum += u32::from(code_frame[row * CODE_W + col]);
        }
    }
    sum / 256
}

fn read_identity(frame: &[u8]) -> Result<usize> {
    let mut digits = [false; CODE_CELLS];
    for (i, digit) in digits.iter_mut().enumerate() {
        let measured = mean(frame, i * CELL + CELL / 2, CODE_HEIGHT / 2);
        ensure!(
            measured <= 66 || measured >= 180,
            "Barcode cell {i} has weak contrast ({measured})"
        );
        *digit = measured >= 180;
    }
    ensure!(digits[..4] == LEFT_GUARD, "Left barcode guard corrupted");
    ensure!(digits[20..] == RIGHT_GUARD, "Right barcode guard corrupted");
    let mut id = 0;
    for i in 0..7 {
        ensure!(
            digits[4 + i] != digits[11 + i],
            "Barcode complement check failed at bit {i}"
        );
        id |= usize::from(digits[4 + i]) << i;
    }
    let parity = id.count_ones() % 2 == 1;
    ensure!(
        digits[18] == parity && digits[19] != parity,
        "Barcode parity check failed"
    );
    Ok(id)
}

fn validate_content(
    tools: &MediaTools,
    path: &Path,
    label: &str,
    probe: &VideoProbe,
) -> Result<()> {
    // Decode the entire source/output at native rate but emit only the
    // barcode and moving-object strip. No full-size raw output file.
    let filter = format!(
        "[0:v]split=2[a][b];[a]crop={CODE_W}:{CODE_HEIGHT}:{CODE_X}:{CODE_Y}[barcode];\
        [b]crop={CODE_W}:{SWEEP_STRIP}:{CODE_X}:{SWEEP_Y}[scene];\
        [barcode][scene]vstack=inputs=2,format=gray[check]"
    );
    let mut decoder = ffmpeg(tools)
        .args(["-threads", "4", "-i"])
        .arg(path)
        .args([
            "-filter_complex_threads",
            "1",
            "-filter_complex",
            &filter,
            "-map",
            "[check]",
            "-an",
            "-fps_mode",
            "passthrough",
            "-c:v",
            "rawvideo",
            "-threads:v",
            "1",
            "-pix_fmt",
            "gray",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Start {label} identity decoder"))?;
    let mut output = decoder
        .stdout
        .take()
        .context("Missing decoded image pipe")?;
    let errs = decoder.stderr.take().context("Missing decoder stderr")?;
    let log = thread::spawn(move || {
        let mut data = Vec::new();
        errs.take(32 * 1024).read_to_end(&mut data).map(|_| data)
    });
    let checked = (|| -> Result<()> {
        let mut frame = vec![0_u8; CODE_W * (CODE_HEIGHT + SWEEP_STRIP)];
        let mut seen = [false; FRAMES];
        for (index, &pts) in probe.pts.iter().enumerate() {
            let at = || {
                format!(
                    "{label} decoded frame {index}, PTS {pts} × {}/{}",
                    probe.numerator, probe.denominator
                )
            };
            output.read_exact(&mut frame).with_context(at)?;
            let id = read_identity(&frame).with_context(at)?;
            ensure!(id < FRAMES, "{}: invalid ID {id}", at());
            ensure!(!seen[id], "{}: repeated embedded ID {id}", at());
            ensure!(
                id == index,
                "{}: expected embedded ID {index}, got {id}",
                at()
            );
            seen[id] = true;
            let bright_x = sweep_x(id) + 56 - CODE_X;
            let row = CODE_HEIGHT + SWEEP_STRIP / 2;
            let bright = frame[row * CODE_W + bright_x];
            let background = frame[row * CODE_W + 36];
            ensure!(
                bright > 164 && background < 143,
                "{}: moving background marker inconsistent with ID {id}: {bright}/{background}",
                at()
            );
        }
        ensure!(
            seen.into_iter().all(|id| id),
            "{label}: some native content IDs were absent"
        );
        ensure!(
            output.read(&mut [0_u8; 1])? == 0,
            "{label}: unexpected trailing decoded frame data"
        );
        Ok(())
    })();
    drop(output);
    if checked.is_err() {
        let _ = decoder.kill();
    }
    let status = decoder.wait()?;
    let diagnostic = log
        .join()
        .map_err(|_| anyhow::anyhow!("Decoder log reader panicked"))??;
    checked?;
    ensure!(
        status.success(),
        "{label} content decoder failed: {}",
        String::from_utf8_lossy(&diagnostic)
    );
    Ok(())
}

// Standard test runs keep no media. QA can opt in to keep only the
// validated compressed input for reuse in the GUI, without overwriting.
fn keep_validated_source(source: &Path) -> Result<()> {
    let Some(destination) = std::env::var_os("KADRS_NATIVE_PROOF_SOURCE") else {
        return Ok(());
    };
    let destination = PathBuf::from(destination);
    let parent = destination
        .parent()
        .context("Proof source needs a destination directory")?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    io::copy(&mut std::fs::File::open(source)?, temporary.as_file_mut())?;
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(&destination)
        .with_context(|| format!("Cannot preserve {}", destination.display()))?;
    eprintln!(
        "Preserved verified compressed input: {}",
        destination.display()
    );
    Ok(())
}

#[test]
fn export_override_keeps_all_native_1440p120_frame_ids_timestamps_and_motion() -> Result<()> {
    let tools = MediaTools::discover().context("Install FFmpeg and ffprobe for render tests")?;
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("native fixture 1440p120.mp4");
    let output = dir.path().join("native export 1440p120.mp4");
    make_source(&tools, &source)?;
    let original = validate_timestamps(&tools, &source, "source")?;
    validate_content(&tools, &source, "source", &original)?;
    keep_validated_source(&source)?;

    // The edit project deliberately has the default 1080p30 settings. The
    // export override must use exactly the native 1440p120 cadence at 1x.
    let mut timeline = Timeline::default();
    let media = tools.probe(&source)?;
    ensure!(
        media.duration_ms == 1_000,
        "Incorrect source duration metadata {media:?}"
    );
    let id = timeline.append_video(media)?;
    ensure!(
        timeline.primary_retime(id).is_identity(),
        "Native fixture must be at 1x"
    );
    ensure!(
        timeline.duration_ms() == 1_000,
        "Native timeline duration changed"
    );
    let settings = ExportSettings {
        width: W as u32,
        height: H as u32,
        fps: FPS as u32,
        video_rate: VideoRate::TargetKbps(100_000),
        audio_kbps: 128,
    };
    eprintln!("Requested x264 video target: 100000 kbit/s");
    render_with_settings(&tools, &timeline, &output, &settings, |_| {})
        .context("Run actual 1440p120 Kadrs export with a 100000 kbit/s target")?;
    let exported = validate_timestamps(&tools, &output, "export")?;
    validate_content(&tools, &output, "export", &exported)?;
    Ok(())
}
