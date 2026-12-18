//! Real FFmpeg picture oracle for Kadrs Impact V1. Expectations come from a
//! hand-authored sample table and independently probed/decoded MP4s, never
//! from the production envelope evaluator or compositor graph.
use anyhow::{anyhow, ensure, Context, Result};
use kadrs::{
    caption_model::{CaptionText, TitleDecoration, TitleStyle},
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    impact::ImpactPulse,
    media::MediaTools,
    timeline::{Overlay, Timeline, Title},
};
use serde_json::Value;
use std::{
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

const W: usize = 320;
const H: usize = 180;
const SOURCE_FPS: usize = 120;
const SAMPLE_RATE: u64 = 48_000;
const LUMA: usize = W * H;
const FRAME_BYTES: usize = LUMA * 3 / 2;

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

fn run(command: &mut Command) -> Result<Output> {
    let output = command
        .output()
        .with_context(|| format!("starting {command:?}"))?;
    ensure!(
        output.status.success(),
        "{command:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn make_sources(tools: &MediaTools, main: &Path, pip: &Path) -> Result<()> {
    // Primary luma is authored directly, not sampled from the output under
    // test. A 16-pixel stripe moves two native pixels each source frame.
    let mut enc = ffmpeg(tools)
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            "320x180",
            "-framerate",
            "120",
            "-i",
            "pipe:0",
            "-an",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "0",
            "-bf",
            "0",
            "-threads:v",
            "1",
            "-video_track_timescale",
            "120000",
        ])
        .arg(main)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let write = (|| -> Result<()> {
        let mut input = enc.stdin.take().context("missing raw fixture input")?;
        let mut data = vec![128_u8; FRAME_BYTES];
        for i in 0..SOURCE_FPS {
            data[..LUMA].fill(86);
            let x = 24 + i * 2;
            for y in 92..112 {
                data[y * W + x..y * W + x + 16].fill(160);
            }
            input.write_all(&data)?;
        }
        Ok(())
    })();
    let result = enc.wait_with_output()?;
    ensure!(
        result.status.success(),
        "synthetic input encode failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    write?;
    run(ffmpeg(tools)
        .args([
            "-f",
            "lavfi",
            "-i",
            "color=c=0x999999:s=160x90:r=120:d=1",
            "-an",
            "-c:v",
            "libx264",
            "-crf",
            "0",
            "-preset",
            "ultrafast",
            "-threads:v",
            "1",
            "-video_track_timescale",
            "120000",
        ])
        .arg(pip))?;
    Ok(())
}

#[derive(Clone, Copy)]
struct Spec {
    // Explicit authored control points, expressed in 48 kHz samples.
    onset: u64,
    peak: u64,
    release: u64,
    off: u64,
    intensity: f32,
    flash: f32,
}

const EVENTS: [Spec; 4] = [
    Spec {
        onset: 6_000,
        peak: 14_000,
        release: 18_000,
        off: 26_000,
        intensity: 0.75,
        flash: 0.80,
    },
    Spec {
        onset: 12_000,
        peak: 24_000,
        release: 26_000,
        off: 32_000,
        intensity: 0.90,
        flash: 1.0,
    },
    // At 24/120 fps a frame starts at 38,000 samples (791 2/3 ms).
    // Rounding its PTS to whole milliseconds would materially misrender it.
    Spec {
        onset: 37_936,
        peak: 38_031,
        release: 38_031,
        off: 38_372,
        intensity: 1.0,
        flash: 1.0,
    },
    // Peak is beyond the 1s canvas: the entire pulse must be dormant even
    // though its ramp would otherwise lift several frames before the end.
    Spec {
        onset: 43_000,
        peak: 49_000,
        release: 50_000,
        off: 54_000,
        intensity: 1.0,
        flash: 1.0,
    },
];

fn independent_weight(spec: Spec, s: u64) -> f64 {
    if spec.peak >= SAMPLE_RATE || s <= spec.onset || s >= spec.off {
        return 0.0;
    }
    let position = |left, right| (s - left) as f64 / (right - left) as f64;
    let shape = if s < spec.peak {
        position(spec.onset, spec.peak)
    } else if s <= spec.release {
        1.0
    } else {
        1.0 - position(spec.release, spec.off)
    };
    (f64::from(spec.intensity) * f64::from(spec.flash)) * shape
}

fn timeline(tools: &MediaTools, main: &Path, pip: &Path) -> Result<Timeline> {
    let mut t = Timeline::default();
    t.base.width = W as u32;
    t.base.height = H as u32;
    t.base.fps = 30;
    t.append_video(tools.probe(main)?)?;
    t.overlays.push(Overlay {
        id: t.fresh_id()?,
        media: tools.probe(pip)?,
        in_ms: 0,
        out_ms: 1_000,
        start_ms: 0,
        x: 0.68,
        y: 0.075,
        width: 0.25,
        opacity: 1.0,
    });
    let title_id = t.fresh_id()?;
    t.titles.push(Title {
        id: title_id,
        text: "IMPACT".into(),
        start_ms: 0,
        end_ms: 1_000,
        x: 0.05,
        y: 0.11,
        size: 0.21,
        color: [198, 198, 198],
    });
    t.set_title_style(
        title_id,
        TitleStyle {
            decoration: TitleDecoration::Box,
            decoration_color: [35, 35, 35],
            ..TitleStyle::default()
        },
    )?;
    t.add_caption(CaptionText {
        start_ms: 0,
        end_ms: 1_000,
        text: "SUBTITLE".into(),
    })?;
    ensure!(
        t.duration_ms() == 1_000,
        "unexpected fixture duration: {}",
        t.duration_ms()
    );
    t.validate()?;
    Ok(t)
}

fn number(value: &Value) -> Result<i128> {
    value
        .as_str()
        .map(|n| n.parse::<i128>().context("FFprobe integer"))
        .unwrap_or_else(|| {
            value
                .as_i64()
                .map(i128::from)
                .ok_or_else(|| anyhow!("expected FFprobe integer, got {value}"))
        })
}

fn verify_clock(tools: &MediaTools, path: &Path, fps: u32) -> Result<()> {
    let sibling = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let executable = if sibling.is_file() {
        sibling.as_os_str()
    } else {
        std::ffi::OsStr::new("ffprobe")
    };
    let probe = |mode: &str, fields: &str| -> Result<Value> {
        let out = run(Command::new(executable)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                mode,
                "-show_entries",
                fields,
                "-of",
                "json",
            ])
            .arg(path))?;
        Ok(serde_json::from_slice(&out.stdout)?)
    };
    let streams = probe(
        "-show_streams",
        "stream=time_base,r_frame_rate,avg_frame_rate,duration_ts,nb_frames,width,height",
    )?;
    let v = &streams["streams"][0];
    ensure!(number(&v["width"])? == W as i128 && number(&v["height"])? == H as i128);
    ensure!(number(&v["nb_frames"])? == i128::from(fps));
    ensure!(v["r_frame_rate"] == format!("{fps}/1") && v["avg_frame_rate"] == format!("{fps}/1"));
    let (a, b) = v["time_base"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("missing stream time base")?;
    let (a, b) = (a.parse::<i128>()?, b.parse::<i128>()?);
    ensure!(
        a > 0 && b > 0 && number(&v["duration_ts"])? * a == b,
        "duration was not exactly one second: {v}"
    );
    let frames = probe("-show_frames", "frame=pts,best_effort_timestamp")?;
    let display = frames["frames"]
        .as_array()
        .context("missing decoded frame list")?;
    ensure!(
        display.len() == fps as usize,
        "decoded FFprobe frame count mismatch"
    );
    let packets = probe("-show_packets", "packet=pts")?;
    let mut pts: Vec<i128> = packets["packets"]
        .as_array()
        .context("missing packets")?
        .iter()
        .map(|p| number(&p["pts"]))
        .collect::<Result<_>>()?;
    pts.sort_unstable();
    ensure!(pts.len() == display.len(), "video packet count mismatch");
    for (i, (frame, pts)) in display.iter().zip(pts).enumerate() {
        let expected = i as i128 * b;
        for tick in [
            number(&frame["pts"])?,
            number(&frame["best_effort_timestamp"])?,
            pts,
        ] {
            ensure!(
                tick * a * i128::from(fps) == expected,
                "{fps} fps frame {i} has PTS {tick} × {a}/{b}"
            );
        }
    }
    Ok(())
}

fn decoded(tools: &MediaTools, path: &Path, fps: u32) -> Result<Vec<u8>> {
    verify_clock(tools, path, fps)?;
    let raw = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "yuv420p",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?
    .stdout;
    ensure!(
        raw.len() == FRAME_BYTES * fps as usize,
        "{fps} fps decoded raw frame count mismatch"
    );
    Ok(raw)
}

fn roi(f: &[u8], (x0, x1, y0, y1): (usize, usize, usize, usize)) -> f64 {
    let sum: u64 = (y0..y1)
        .flat_map(|y| f[y * W + x0..y * W + x1].iter().copied())
        .map(u64::from)
        .sum();
    sum as f64 / ((x1 - x0) * (y1 - y0)) as f64
}

fn plate(f: &[u8]) -> f64 {
    roi(f, (8, 52, 126, 145))
}

fn landmark(f: &[u8]) -> Result<f64> {
    // Compare relative to the contemporaneous plate, so a valid global lift
    // does not change the landmark threshold or introduce a false detection.
    let floor = plate(f) + 35.0;
    let xs: Vec<_> = (0..W)
        .filter(|&x| f64::from(f[101 * W + x]) > floor)
        .collect();
    ensure!(
        xs.len().abs_diff(16) <= 2,
        "moving stripe unreadable: {} bright pixels",
        xs.len()
    );
    Ok(xs.iter().sum::<usize>() as f64 / xs.len() as f64)
}

fn mean_mask_delta(
    from: &[u8],
    to: &[u8],
    (x0, x1, y0, y1): (usize, usize, usize, usize),
    inside: impl Fn(u8) -> bool,
) -> Result<f64> {
    let mut total = 0_i64;
    let mut count = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            let at = y * W + x;
            if inside(from[at]) {
                total += i64::from(to[at]) - i64::from(from[at]);
                count += 1;
            }
        }
    }
    ensure!(
        count >= 55,
        "fixture did not establish enough opaque/box text pixels ({count})"
    );
    Ok(total as f64 / f64::from(count))
}

#[test]
fn picture_lift_uses_max_sample_clock_and_pre_text_layer_order_at_24_60_120() -> Result<()> {
    let tools = MediaTools::discover().context("FFmpeg/FFprobe required for picture oracle")?;
    let temp = tempfile::tempdir()?;
    let main = temp.path().join("primary 120.mp4");
    let pip = temp.path().join("overlay 120.mp4");
    make_sources(&tools, &main, &pip)?;
    let baseline = timeline(&tools, &main, &pip)?;
    let mut impact = baseline.clone();
    let first = impact.fresh_id()?;
    impact.set_impact_pulses(
        EVENTS
            .iter()
            .enumerate()
            .map(|(i, e)| ImpactPulse {
                id: first + i as u64,
                peak_sample: e.peak,
                attack_samples: (e.peak - e.onset) as u32,
                hold_samples: (e.release - e.peak) as u32,
                decay_samples: (e.off - e.release) as u32,
                intensity: e.intensity,
                flash: e.flash,
                duck: 0.0,
            })
            .collect(),
    )?;
    let mut common_peaks = Vec::new();
    for fps in [24, 60, 120] {
        let settings = ExportSettings {
            width: W as u32,
            height: H as u32,
            fps,
            video_rate: VideoRate::Crf(4),
            audio_kbps: 96,
        };
        let clean = temp.path().join(format!("clean-{fps}.mp4"));
        let lit = temp.path().join(format!("impact-{fps}.mp4"));
        render_with_settings(&tools, &baseline, &clean, &settings, |_| {})
            .with_context(|| format!("baseline {fps} fps export"))?;
        render_with_settings(&tools, &impact, &lit, &settings, |_| {})
            .with_context(|| format!("Impact {fps} fps export"))?;
        let clean = decoded(&tools, &clean, fps)?;
        let lit = decoded(&tools, &lit, fps)?;
        let mut checked = [0; 4];
        let mut max_error: f64 = 0.0;
        for (frame, (a, b)) in clean
            .chunks_exact(FRAME_BYTES)
            .zip(lit.chunks_exact(FRAME_BYTES))
            .enumerate()
        {
            let s = frame as u64 * SAMPLE_RATE / u64::from(fps);
            let weights = EVENTS.map(|spec| independent_weight(spec, s));
            let strongest = weights.into_iter().fold(0.0_f64, f64::max);
            let expected = 255.0 * 0.25 * strongest;
            let source_y = plate(a);
            let overlay_y = roi(a, (233, 273, 23, 45));
            ensure!(
                (source_y - 86.0).abs() <= 2.0 && (130.0..161.0).contains(&overlay_y),
                "fixture plate/PiP missing: {source_y}/{overlay_y}"
            );
            let measured = plate(b) - source_y;
            let overlay_measured = roi(b, (233, 273, 23, 45)) - overlay_y;
            // FFmpeg eq maps a nonzero brightness through an 8-bit
            // fixed-point path (up to ~4 luma codes below 255*brightness
            // on FFmpeg 7.1), plus the final H.264 encode/decode rounding.
            let tolerance = if strongest == 0.0 { 1.15 } else { 4.65 };
            for (layer, lift) in [("primary", measured), ("PiP", overlay_measured)] {
                ensure!((lift - expected).abs() <= tolerance, "{fps} fps frame {frame} @ {s}: {layer} luma lift {lift:.2}, expected {expected:.2}");
                max_error = max_error.max((lift - expected).abs());
            }
            // Native capture is exact; nearest downsampling can choose a
            // nearby source frame. Lit and clean must choose the same one.
            let expected_x = 31.5 + 2.0 * frame as f64 * SOURCE_FPS as f64 / f64::from(fps);
            let (clean_x, lit_x) = (landmark(a)?, landmark(b)?);
            ensure!(
                (clean_x - expected_x).abs() <= if fps == 120 { 1.0 } else { 6.5 },
                "{fps} fps moving stripe at {s}: {clean_x} != {expected_x}"
            );
            ensure!(
                (clean_x - lit_x).abs() <= 0.75,
                "Impact moved source landmark at {fps} fps @ {s}"
            );
            if s == 24_000 {
                common_peaks.push(measured);
            }
            if strongest == 0.0 {
                checked[0] += 1;
            }
            if weights[0].min(weights[1]) >= 0.12 {
                let additive = (weights[0] + weights[1]) * 63.75;
                ensure!(
                    (measured - additive).abs() > 5.0,
                    "overlap looked additive at {fps} fps @ {s}"
                );
                checked[1] += 1;
            }
            if s == 38_000 {
                ensure!(
                    (39.0..46.5).contains(&measured),
                    "sub-ms peak was quantized: {measured}"
                );
                checked[2] += 1;
            }
            if measured >= 30.0 {
                // Dark *opaque* title box remains dark (unlike saturated white
                // foreground, it would expose accidental post-text brightening).
                let title_delta =
                    mean_mask_delta(a, b, (8, 155, 12, 62), |y| (42..=52).contains(&y))?;
                ensure!(
                    title_delta.abs() <= 1.8,
                    "Impact brightened the opaque title by {title_delta}"
                );
                // 80% black caption box lets about 20% of the underlying
                // lift through. Post-caption lift would come through at 100%.
                let caption_delta =
                    mean_mask_delta(a, b, (75, 245, 145, 172), |y| (25..=32).contains(&y))?;
                ensure!(
                    (caption_delta - measured * 0.20).abs() <= 2.4,
                    "caption layer at {fps} fps @ {s}: {caption_delta:.2} of {measured:.2}"
                );
                checked[3] += 1;
            }
        }
        ensure!(
            checked[0] >= 4 && checked[1] >= 1 && checked[3] >= 3,
            "missing inactive/overlap/foreground coverage: {checked:?}"
        );
        ensure!(
            checked[2] == usize::from(fps != 60),
            "sub-ms fixture sampled at an unexpected cadence"
        );
        eprintln!("{fps} fps: each frame/packet PTS exact, largest luma error {max_error:.2}; inactive/overlap/sub-ms/text frame counts {checked:?}");
    }
    ensure!(
        common_peaks.len() == 3
            && common_peaks
                .iter()
                .all(|v| (*v - common_peaks[0]).abs() <= 1.0),
        "0.5-second peak differs by FPS: {common_peaks:?}"
    );
    Ok(())
}
