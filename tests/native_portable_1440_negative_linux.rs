//! Opt-in independent Linux negative control: a real 1440p60 source is
//! encoded by the ordinary Rust compositor at 1440p120. Read physical
//! source ordinals from two decoded luma rails, not container metadata.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    media::{command, MediaTools},
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    io::{BufReader, Read},
    path::Path,
    process::{Command, Stdio},
};

const WIDTH: u64 = 2560;
const HEIGHT: u64 = 1440;
const SOURCE_RATE: u64 = 60;
const OUTPUT_RATE: u64 = 120;

fn json(cmd: &mut Command) -> Result<Value> {
    let output = cmd.output().with_context(|| format!("start {cmd:?}"))?;
    ensure!(
        output.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).context("probe emitted malformed JSON")
}

fn integer(value: &Value, field: &str) -> Result<u64> {
    value[field]
        .as_u64()
        .or_else(|| value[field].as_str().and_then(|v| v.parse().ok()))
        .with_context(|| format!("missing/invalid {field} in probe"))
}

fn probe(tools: &MediaTools) -> Command {
    command(&tools.ffmpeg().with_file_name("ffprobe"))
}

fn verify_clock(tools: &MediaTools, path: &Path, fps: u64) -> Result<()> {
    let report = json(probe(tools)
        .args([
            "-v", "error", "-threads", "1",
            "-select_streams", "v:0", "-show_streams", "-show_frames", "-show_entries",
            "stream=codec_name,width,height,pix_fmt,field_order,start_pts,duration_ts,time_base,r_frame_rate,avg_frame_rate,nb_frames:frame=pts,best_effort_timestamp,width,height,pix_fmt,interlaced_frame,duration,pkt_duration",
            "-of", "json",
        ])
        .arg(path))?;
    let streams = report["streams"]
        .as_array()
        .context("missing video streams")?;
    ensure!(streams.len() == 1, "expected one probed video stream");
    let stream = &streams[0];
    ensure!(
        stream["codec_name"] == "h264"
            && stream["pix_fmt"] == "yuv420p"
            && integer(stream, "width")? == WIDTH
            && integer(stream, "height")? == HEIGHT,
        "unexpected video stream: {stream}"
    );
    ensure!(
        stream["field_order"] == "progressive",
        "expected progressive H.264"
    );
    let rate = format!("{fps}/1");
    ensure!(
        stream["r_frame_rate"].as_str() == Some(rate.as_str())
            && stream["avg_frame_rate"].as_str() == Some(rate.as_str()),
        "unexpected frame rates: {stream}"
    );
    let tb = stream["time_base"].as_str().context("video time_base")?;
    let (a, b) = tb.split_once('/').context("rational video time_base")?;
    let (num, den): (u128, u128) = (a.parse::<u64>()?.into(), b.parse::<u64>()?.into());
    ensure!(num > 0 && den > 0, "zero timebase");
    ensure!(
        integer(stream, "start_pts")? == 0
            && u128::from(integer(stream, "duration_ts")?) * num == den
            && integer(stream, "nb_frames")? == fps,
        "stream metadata must cover exactly one second/{fps} frames: {stream}"
    );
    let frames = report["frames"]
        .as_array()
        .context("missing decoded frame clock")?;
    ensure!(frames.len() as u64 == fps, "wrong decoded frame count");
    for (i, frame) in frames.iter().enumerate() {
        let pts = integer(frame, "pts")?;
        ensure!(
            pts == integer(frame, "best_effort_timestamp")?
                && u128::from(pts) * num * u128::from(fps) == i as u128 * den,
            "non-unit or mismatched decoded timestamp at frame {i}: {frame}"
        );
        let duration = integer(frame, "duration").or_else(|_| integer(frame, "pkt_duration"))?;
        ensure!(
            u128::from(duration) * num * u128::from(fps) == den,
            "decoded duration mismatch at {i}: {frame}"
        );
        ensure!(
            integer(frame, "interlaced_frame")? == 0
                && integer(frame, "width")? == WIDTH
                && integer(frame, "height")? == HEIGHT
                && frame["pix_fmt"] == "yuv420p",
            "unexpected decoded frame geometry or kind: {frame}"
        );
    }
    println!(
        "CLOCK {:?}: h264 yuv420p progressive 2560x1440; {fps} decoded frames; time_base={tb}; zero-origin exact 1/{fps}s PTS/duration; last PTS={}",
        path.file_name().unwrap_or_default(),
        integer(&frames[frames.len() - 1], "pts")?
    );
    Ok(())
}

#[derive(Default)]
struct Margins {
    highest_dark: Option<u8>,
    lowest_light: Option<u8>,
}
impl Margins {
    fn bit(&mut self, values: impl Iterator<Item = u8>) -> Result<bool> {
        let (mut low, mut high, mut count) = (u8::MAX, u8::MIN, 0_usize);
        for value in values {
            low = low.min(value);
            high = high.max(value);
            count += 1;
        }
        ensure!(count > 0, "empty barcode aperture");
        if high <= 80 {
            self.highest_dark = Some(self.highest_dark.unwrap_or(0).max(high));
            Ok(false)
        } else if low >= 175 {
            self.lowest_light = Some(self.lowest_light.unwrap_or(255).min(low));
            Ok(true)
        } else {
            anyhow::bail!(
                "barcode aperture failed compression guard [{low},{high}] vs dark<=80/bright>=175"
            );
        }
    }
}

fn print_margins(path: &Path, margins: &Margins) -> Result<()> {
    println!(
        "BARCODE {:?}: measured max dark={} min light={} (all aperture pixels; threshold 128; require <=80 and >=175)",
        path.file_name().unwrap_or_default(),
        margins.highest_dark.context("missing any dark cell")?,
        margins.lowest_light.context("missing any light cell")?,
    );
    Ok(())
}

// The published fixture has two physically authored luma rails. Decode both
// plus two narrow interior witness strips; do not carry full raw frames.
const STRIP_W: usize = 1792;
const STRIP_H: usize = 16;
const STRIP_BYTES: usize = STRIP_W * STRIP_H;
const STRIP_Y: [usize; 4] = [120, 1304, 400, 704];
const TEXTURE_STEP_X: usize = 12;

struct Witness {
    ordinal: u16,
    texture: Vec<u8>,
}

fn read_witness(pixels: &[u8], margins: &mut Margins) -> Result<Witness> {
    let mut ids = [0; 2];
    for (rail, id) in ids.iter_mut().enumerate() {
        let start = rail * STRIP_BYTES;
        let y_plane = &pixels[start..start + STRIP_BYTES];
        let mut cells = [false; 28];
        for (i, bit) in cells.iter_mut().enumerate() {
            let x = 32 + 64 * i;
            *bit = margins.bit((4..12).flat_map(|y| {
                y_plane[y * STRIP_W + x - 4..y * STRIP_W + x + 4]
                    .iter()
                    .copied()
            }))?;
        }
        ensure!(
            [cells[0], cells[1], cells[26], cells[27]] == [true, false, false, true],
            "rail {rail} guard bits flipped or raster moved"
        );
        for n in 0..12 {
            ensure!(
                cells[2 + n] != cells[14 + n],
                "rail {rail} bit {n} fails duplicate complement"
            );
            *id |= u16::from(cells[2 + n]) << n;
        }
    }
    ensure!(ids[0] == ids[1], "the two rails disagree: {ids:?}");
    let texture = (2..4)
        .flat_map(|strip| {
            (4..12).step_by(2).flat_map(move |y| {
                let row = strip * STRIP_BYTES + y * STRIP_W;
                (6..STRIP_W)
                    .step_by(TEXTURE_STEP_X)
                    .map(move |x| pixels[row + x])
            })
        })
        .collect();
    Ok(Witness {
        ordinal: ids[0],
        texture,
    })
}

fn decode(
    tools: &MediaTools,
    path: &Path,
    expected_frames: usize,
    mut observe: impl FnMut(usize, Witness) -> Result<()>,
) -> Result<Margins> {
    let mut graph = "[0:v]extractplanes=y,split=4[a][b][c][d];".to_owned();
    for (name, y) in ['a', 'b', 'c', 'd'].into_iter().zip(STRIP_Y) {
        use std::fmt::Write;
        write!(
            graph,
            "[{name}]crop={STRIP_W}:{STRIP_H}:384:{y}[{name}crop];"
        )?;
    }
    graph.push_str("[acrop][bcrop][ccrop][dcrop]vstack=inputs=4[p]");
    let mut child = command(tools.ffmpeg())
        .args([
            "-nostdin",
            "-v",
            "error",
            "-filter_complex_threads",
            "1",
            "-threads",
            "1",
            "-i",
        ])
        .arg(path)
        .args([
            "-filter_complex",
            &graph,
            "-map",
            "[p]",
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
        .stderr(Stdio::inherit())
        .spawn()?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        anyhow::bail!("no FFmpeg pixel pipe");
    };
    let mut reader = BufReader::new(stdout);
    let mut crop = vec![0_u8; STRIP_BYTES * STRIP_Y.len()];
    let mut margins = Margins::default();
    let result = (|| {
        for i in 0..expected_frames {
            reader
                .read_exact(&mut crop)
                .with_context(|| format!("truncated picture at {i}"))?;
            let witness = read_witness(&crop, &mut margins)
                .with_context(|| format!("independent picture scan at ordinal {i}"))?;
            observe(i, witness)?;
        }
        let mut trailing = [0];
        ensure!(
            reader.read(&mut trailing)? == 0,
            "unexpected trailing decoded pictures"
        );
        Ok::<_, anyhow::Error>(())
    })();
    drop(reader);
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    result?;
    ensure!(status.success(), "cropped physical decode failed: {status}");
    Ok(margins)
}

fn error(a: &[u8], b: &[u8]) -> u64 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b)
        .map(|(&l, &r)| u64::from(l.abs_diff(r)))
        .sum()
}

fn run() -> Result<()> {
    let source = std::env::var_os("KADRS_QA_CADENCE60_SOURCE")
        .context("Set KADRS_QA_CADENCE60_SOURCE to the authored 1s 1440p60 fixture")?;
    let source = Path::new(&source);
    ensure!(
        source.is_absolute() && source.is_file(),
        "fixture must be a local absolute file"
    );
    let dest = std::env::var_os("KADRS_QA_CADENCE120_OUTPUT")
        .context("Set KADRS_QA_CADENCE120_OUTPUT to a fresh absolute MP4 output")?;
    let dest = Path::new(&dest);
    ensure!(
        dest.is_absolute()
            && matches!(dest.symlink_metadata(), Err(err) if err.kind() == std::io::ErrorKind::NotFound),
        "output must be a fresh absolute file"
    );
    let tools = MediaTools::discover()?;
    verify_clock(&tools, source, SOURCE_RATE)?;
    let mut source_textures = Vec::with_capacity(SOURCE_RATE as usize);
    let source_margins = decode(&tools, source, SOURCE_RATE as usize, |i, witness| {
        ensure!(
            usize::from(witness.ordinal) == i,
            "source is not the expected authored sequence"
        );
        source_textures.push(witness.texture);
        Ok(())
    })?;
    print_margins(source, &source_margins)?;

    let mut timeline = Timeline::default();
    timeline.base.width = WIDTH as u32;
    timeline.base.height = HEIGHT as u32;
    timeline.base.fps = SOURCE_RATE as u32;
    let original = tools.probe(source)?;
    ensure!(
        original.duration_ms == 1_000 && !original.has_audio,
        "negative witness requires a silent physical one-second original"
    );
    timeline.append_video(original)?;
    timeline.validate()?;
    ensure!(timeline.native_v1.is_none(), "must not enter Native");
    let before = timeline.clone();
    let settings = ExportSettings {
        width: WIDTH as u32,
        height: HEIGHT as u32,
        fps: OUTPUT_RATE as u32,
        video_rate: VideoRate::TargetKbps(100_000),
        audio_kbps: 192,
    };
    render_with_settings(&tools, &timeline, dest, &settings, |_| {})?;
    ensure!(
        timeline == before,
        "export changed the authored legacy timeline"
    );

    verify_clock(&tools, dest, OUTPUT_RATE)?;
    let mut ids = Vec::with_capacity(OUTPUT_RATE as usize);
    let (mut max_expected, mut min_separation) = (0_u64, u64::MAX);
    let output_margins = decode(&tools, dest, OUTPUT_RATE as usize, |n, witness| {
        let k = n / 2;
        ensure!(
            usize::from(witness.ordinal) == k,
            "physical output ordinal {n} shows Source #{}, expected #{k}",
            witness.ordinal
        );
        ids.push(witness.ordinal);
        // Additional ordinary picture evidence, not just label luma: a
        // repeated exposure is much closer to its actual decoded original
        // than to either adjacent original in these two interior strips.
        let expected = error(&witness.texture, &source_textures[k]);
        ensure!(
            expected <= 12 * witness.texture.len() as u64,
            "excessive error in sampled interior at {n}, total {expected}"
        );
        max_expected = max_expected.max(expected);
        for neighbor in [
            k.checked_sub(1),
            (k + 1 < source_textures.len()).then_some(k + 1),
        ]
        .into_iter()
        .flatten()
        {
            let wrong = error(&witness.texture, &source_textures[neighbor]);
            ensure!(
                wrong > expected,
                "sampled interior {n} is not nearest the expected exposure: error={expected}, neighbor={neighbor}, error={wrong}"
            );
            min_separation = min_separation.min(wrong - expected);
        }
        Ok(())
    })?;
    print_margins(dest, &output_margins)?;
    let unique: BTreeSet<_> = ids.iter().copied().collect();
    ensure!(
        unique.len() == SOURCE_RATE as usize && ids.len() == OUTPUT_RATE as usize,
        "wrong unique cadence"
    );
    println!("PHYSICAL output IDs: {ids:?}");
    println!(
        "INTERIOR {} luma samples per physical frame (two cropped strips); worst correct avg error {:.4} codes; closest wrong-adjacent separation {:.4} codes",
        source_textures[0].len(),
        max_expected as f64 / source_textures[0].len() as f64,
        min_separation as f64 / source_textures[0].len() as f64
    );
    println!("PASS 120 actual coded frames, 60 distinct recorded frames, each in its adjacent pair; no synthesized 120p content in this control");
    Ok(())
}

#[test]
#[ignore = "opt-in physical Linux 1440p60 → 1440p120; authored fixture, FFmpeg and output destination required"]
fn sixty_native_exposures_become_sixty_adjacent_pairs_in_ordinary_120p_export() -> Result<()> {
    run()
}
