//! Independent Linux picture oracle for the first exact-ordinal Frame Echo
//! ramp. Write an authored clock/physical image fixture, then measure the
//! real Compose output rather than calling any production mix/donor helper.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::{render_with_settings, verify_temporal_frame_echo_clip},
    export_settings::{ExportSettings, VideoRate},
    media::{command, MediaTools},
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const WIDTH: usize = 144;
const HEIGHT: usize = 96;
const Y: usize = WIDTH * HEIGHT;
const FRAME: usize = Y * 3 / 2;
const RADIUS: f64 = 36.0;
const LAG: usize = 3;

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut c = command(tools.ffmpeg());
    c.args(["-v", "error", "-nostdin", "-threads", "1", "-filter_threads", "1"]);
    c
}

fn output(command: &mut Command) -> Result<Vec<u8>> {
    let result = command.output().with_context(|| format!("start {command:?}"))?;
    ensure!(
        result.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(result.stdout)
}

fn signal_luma(n: usize, x: usize, y: usize) -> u8 {
    if !(6..HEIGHT - 6).contains(&y) && (4..84).contains(&x) {
        let c = (x - 4) / 4;
        let hi = match c {
            0 | 19 => true,
            1 | 18 => false,
            2..=9 => n & (1 << (c - 2)) != 0,
            10..=17 => n & (1 << (c - 10)) == 0,
            _ => unreachable!(),
        };
        return if hi { 221 } else { 23 };
    }
    // n-3 against n has either -56 or +110 luma-code delta in the
    // central plane. The positive branch exposes 249.5→250 half-up.
    (35 + (74 * n + 3 * x + 5 * y + (x * y) % 43) % 166) as u8
}

fn signal_chroma(n: usize, plane: usize) -> u8 {
    (41 + (n * [71, 83][plane] + 37 * plane) % 164) as u8
}

fn physical(frame: &[u8]) -> usize {
    let mut ids = [0; 2];
    for (out, y) in ids.iter_mut().zip([2, HEIGHT - 3]) {
        let hi = |c: usize| frame[y * WIDTH + 6 + 4 * c] >= 128;
        assert!(hi(0) && !hi(1) && !hi(18) && hi(19), "physical rail guard");
        for j in 0..8 {
            assert_ne!(hi(2 + j), hi(10 + j), "physical complement check");
            *out |= usize::from(hi(2 + j)) << j;
        }
    }
    assert_eq!(ids[0], ids[1], "the two rails carry the same physical ordinal");
    ids[0]
}

fn make_source(tools: &MediaTools, path: &Path, fps: usize) -> Result<()> {
    let mut c = ffmpeg(tools);
    c.args(["-f", "rawvideo", "-pixel_format", "yuv420p", "-video_size"])
        .arg(format!("{WIDTH}x{HEIGHT}"))
        .arg("-framerate")
        .arg(fps.to_string())
        .args([
            "-i",
            "pipe:0",
            "-vf",
            "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
            "-an",
            "-c:v",
            "libx264",
            "-threads:v",
            "1",
            "-preset",
            "ultrafast",
            "-qp",
            "0",
            "-bf",
            "0",
            "-x264-params",
            "colorprim=bt709:transfer=bt709:colormatrix=bt709",
            "-video_track_timescale",
            "120000",
            "-movflags",
            "+write_colr",
            "-color_range",
            "tv",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-colorspace",
            "bt709",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = c.spawn()?;
    let mut stream = child.stdin.take().context("raw input pipe")?;
    let mut frame = vec![0; FRAME];
    for n in 0..2 * fps {
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                frame[y * WIDTH + x] = signal_luma(n, x, y);
            }
        }
        frame[Y..Y + Y / 4].fill(signal_chroma(n, 0));
        frame[Y + Y / 4..].fill(signal_chroma(n, 1));
        stream.write_all(&frame)?;
    }
    drop(stream);
    let status = child.wait_with_output()?;
    ensure!(status.status.success(), "source: {}", String::from_utf8_lossy(&status.stderr));
    Ok(())
}

fn read_raw(tools: &MediaTools, path: &Path, frames: usize) -> Result<Vec<u8>> {
    let b = output(
        ffmpeg(tools)
            .arg("-i")
            .arg(path)
            .args([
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
            ]),
    )?;
    assert_eq!(b.len(), frames * FRAME);
    Ok(b)
}

fn as_number(v: &Value) -> u128 {
    v.as_u64()
        .map(u128::from)
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or_else(|| panic!("expected unsigned clock number: {v}"))
}

fn report(tools: &MediaTools, path: &Path) -> Result<Value> {
    let exe = tools.ffmpeg().canonicalize()?.with_file_name("ffprobe");
    Ok(serde_json::from_slice(&output(
        command(&exe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_streams",
                "-show_frames",
                "-show_packets",
                "-show_entries",
                "stream=codec_name,time_base,start_pts,duration_ts,width,height,pix_fmt,color_range,color_space,color_transfer,color_primaries,sample_aspect_ratio:frame=pts,best_effort_timestamp,duration,pkt_duration,width,height,pix_fmt,color_range,color_space,color_transfer,color_primaries,sample_aspect_ratio:packet=pts,duration",
                "-of",
                "json",
            ])
            .arg(path),
    )?)?)
}

/// Check physical decoded and packet presentation clocks via integer
/// rationals. A combined FFprobe report interleaves packets and frames.
fn clock(tools: &MediaTools, path: &Path, fps: usize, count: usize, check_source_signal: bool) -> Result<Value> {
    let r = report(tools, path)?;
    let v = &r["streams"][0];
    assert_eq!(v["codec_name"], "h264");
    assert_eq!(as_number(&v["width"]), WIDTH as u128);
    assert_eq!(as_number(&v["height"]), HEIGHT as u128);
    assert_eq!(as_number(&v["start_pts"]), 0);
    let (a, b) = v["time_base"].as_str().context("stream time base")?.split_once('/').context("rational time base")?;
    let (num, den): (u128, u128) = (a.parse()?, b.parse()?);
    assert!(num > 0 && den > 0);
    let factor = num * fps as u128;
    assert_eq!(as_number(&v["duration_ts"]) * factor, den * count as u128);

    let all = r["packets_and_frames"].as_array().context("real FFprobe packet and frame list")?;
    let (mut decode, mut packets) = (0usize, Vec::new());
    for row in all {
        let duration = row.get("duration").or_else(|| row.get("pkt_duration")).context("physical duration")?;
        assert_eq!(as_number(duration) * factor, den);
        let pts = as_number(&row["pts"]) * factor;
        if row["type"] == "frame" {
            assert_eq!(pts, decode as u128 * den);
            assert_eq!(as_number(&row["best_effort_timestamp"]) * factor, pts);
            if check_source_signal {
                assert_eq!(as_number(&row["width"]), WIDTH as u128);
                assert_eq!(as_number(&row["height"]), HEIGHT as u128);
                for key in ["color_range", "color_space", "color_transfer", "color_primaries", "pix_fmt", "sample_aspect_ratio"] {
                    assert_eq!(row[key], v[key], "source frame {decode} signal {key}");
                }
            }
            decode += 1;
        } else {
            assert_eq!(row["type"], "packet");
            packets.push(pts);
        }
    }
    assert_eq!(decode, count);
    packets.sort_unstable();
    assert_eq!(packets, (0..count).map(|p| p as u128 * den).collect::<Vec<_>>());

    Ok(serde_json::json!([
        v["color_range"],
        v["color_space"],
        v["color_transfer"],
        v["color_primaries"],
        v["pix_fmt"],
        v["sample_aspect_ratio"],
    ]))
}

fn render(tools: &MediaTools, edit: &Timeline, path: &Path) -> Result<()> {
    let settings = ExportSettings {
        video_rate: VideoRate::Crf(0),
        ..ExportSettings::from_timeline(edit)
    };
    render_with_settings(tools, edit, path, &settings, |_| {})
}

struct Ramp {
    name: &'static str,
    start: usize,
    len: usize,
    endpoints: [u16; 2],
}

impl Ramp {
    fn stroke(&self, fps: usize) -> TemporalStroke {
        let limit = self.start + self.len;
        TemporalStroke {
            id: 707,
            start_ms: (self.start * 1000 / fps) as u64,
            end_ms: (limit * 1000).div_ceil(fps) as u64,
            mode: TemporalMode::FrameEcho {
                fps: fps as u32,
                start_frame: self.start as u64,
                end_frame: limit as u64,
                delay_frames: LAG as u8,
                mix_permille: self.endpoints[0],
                mix_end_permille: Some(self.endpoints[1]),
            },
            points: vec![BrushPoint { x: 0.5, y: 0.5 }],
            radius: 0.375,
            feather: 0.5,
            strength: 1.0,
        }
    }

    fn amount(&self, n: usize) -> u16 {
        let phase = (n - self.start) as f64 / (self.len - 1) as f64;
        let [a, b] = self.endpoints.map(f64::from);
        (a + phase * (b - a)).round() as u16
    }
}

fn pixels(raw: &[u8], index: usize) -> &[u8] {
    &raw[index * FRAME..(index + 1) * FRAME]
}

fn distance(x: f64, y: f64) -> f64 {
    (x - WIDTH as f64 / 2.).hypot(y - HEIGHT as f64 / 2.)
}

fn coverage(x: usize, y: usize) -> u8 {
    let d = distance(x as f64 + 0.5, y as f64 + 0.5);
    let t = (1.0 - (d - 18.0) / 18.0).clamp(0.0, 1.0);
    (255.0 * t.powi(2) * (3.0 - 2.0 * t)).round() as u8
}

fn mixed(live: u8, donor: u8, coverage: u8, mix: u16) -> u8 {
    // All terms are small and nonnegative. Round only the final 8-bit
    // value: use quotient/remainder to retain exact ties.
    let m = u64::from(coverage) * u64::from(mix);
    let dividend = u64::from(live) * (255_000 - m) + u64::from(donor) * m;
    let (q, r) = (dividend / 255_000, dividend % 255_000);
    (q + u64::from(2 * r >= 255_000)) as u8
}

fn check_pixels(
    before: &[u8],
    after: &[u8],
    ids: &[usize],
    target_program_start: usize,
    target_trim_in: usize,
    ramp: &Ramp,
    fps: usize,
) {
    let mut leading = 0;
    let mut zero_with_donor = 0;
    let mut core = 0;
    let mut soft = 0;
    let mut full_donor = 0;
    let mut immutable_witnesses = 0;
    let mut nonrebased_witnesses = 0;
    let mut cached_zero_donor_witnesses = 0;
    let mut half_up_witnesses = 0;
    for (i, &id) in ids.iter().enumerate() {
        let (a, b) = (pixels(before, i), pixels(after, i));
        assert_eq!(physical(b), id, "{fps} {} Program {i}", ramp.name);
        let active = (ramp.start..ramp.start + ramp.len).contains(&id);
        if !active {
            assert_eq!(a, b, "{fps} {} outside authored interval / neighbor at {i}", ramp.name);
            continue;
        }
        let mix = ramp.amount(id);
        if id < target_trim_in + LAG {
            assert_ne!(mix, 0, "intentional missing-donor case is not a zero-mix case");
            assert_eq!(a, b, "{fps} {} no borrowing pre-trim at {i}", ramp.name);
            leading += 1;
            continue;
        }
        if mix == 0 {
            assert_eq!(a, b, "{fps} {} zero mix with an available donor at {i}", ramp.name);
            zero_with_donor += 1;
            continue;
        }

        let donor_at = target_program_start + id - LAG - target_trim_in;
        let donor = pixels(before, donor_at);
        let forbidden_feedback = pixels(after, donor_at);
        assert_eq!(physical(donor), id - LAG);
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let j = y * WIDTH + x;
                let alpha = coverage(x, y);
                let predicted = mixed(a[j], donor[j], alpha, mix);
                match alpha {
                    0 => assert_eq!(a[j], b[j], "outside mask: {fps}/{i}/{x}/{y}"),
                    255 => {
                        assert_eq!(predicted, b[j], "exact core mixture: {fps} {} {i}/{x}/{y}, mix {mix}", ramp.name);
                        core += usize::from(a[j] != b[j]);
                        full_donor += usize::from(mix == 1_000 && a[j] != donor[j]);
                        if ramp.name == "rise" && id == ramp.start + LAG {
                            cached_zero_donor_witnesses += usize::from(a[j] != b[j]);
                        }
                        immutable_witnesses += usize::from(mixed(a[j], forbidden_feedback[j], alpha, mix) != b[j]);
                        if ramp.name == "fall" && id == target_trim_in + LAG {
                            nonrebased_witnesses += usize::from(mixed(a[j], donor[j], alpha, ramp.endpoints[0]) != b[j]);
                        }
                        if ramp.name == "fractional" && id == ramp.start + 4 && mix == 250 {
                            half_up_witnesses += usize::from(mixed(a[j], donor[j], alpha, 249) != b[j]);
                        }
                    }
                    _ => {
                        assert!(predicted.abs_diff(b[j]) <= 1, "soft-coverage math: {fps} {} {i}/{x}/{y}, mix {mix} alpha {alpha}", ramp.name);
                        soft += usize::from(a[j] != b[j]);
                    }
                }
            }
        }
        for plane in 0..2 {
            for y in 0..HEIGHT / 2 {
                for x in 0..WIDTH / 2 {
                    let j = Y + plane * Y / 4 + y * (WIDTH / 2) + x;
                    let rad = distance((2 * x + 1) as f64, (2 * y + 1) as f64);
                    if rad <= 12.0 {
                        assert_eq!(b[j], mixed(a[j], donor[j], 255, mix), "flat chroma core: {fps}/{i}/{plane}");
                    } else if rad > RADIUS + 6.0 {
                        assert_eq!(b[j], a[j], "outside chroma reconstruction support: {fps}/{i}/{plane}");
                    }
                }
            }
        }
    }
    assert!(core > 1_000 && soft > 1_000, "{fps} {} {core}/{soft}", ramp.name);
    assert!(immutable_witnesses > 100, "actual data distinguishes original donors from prior painted pictures");
    if ramp.name == "rise" {
        assert_eq!((leading, zero_with_donor), (0, 1));
        assert!(full_donor > 100, "last included picture matches the 1000‰ donor");
        assert!(cached_zero_donor_witnesses > 100, "first zero-mix recipient still serves as a later immutable donor");
    } else if ramp.name == "fall" {
        assert_eq!((leading, zero_with_donor), (LAG, 1));
        assert!(nonrebased_witnesses > 100, "first available donor uses elapsed authored phase");
    } else {
        assert_eq!((leading, zero_with_donor), (0, 0));
        assert!(half_up_witnesses > 100, "249.5 rounds to 250, an observable difference in the picture");
    }
    eprintln!(
        "Frame Echo ramp {fps}p {}: {} physical IDs exact; {leading} missing, {zero_with_donor} live zeros, {core} changed hard and {soft} changed soft samples, {immutable_witnesses} immutable, {nonrebased_witnesses} unrebased, {cached_zero_donor_witnesses} cached zero, {half_up_witnesses} halfway-up witnesses",
        ramp.name,
        ids.len()
    );
}

#[test]
fn actual_frame_echo_ramp_keeps_physical_recipients_donors_and_program_clock() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let tools = MediaTools::discover()?;
    for fps in [24usize, 60, 120] {
        let root = temp.path().join(format!("{fps}p"));
        fs::create_dir(&root)?;
        let source = root.join("independent fixed-clock chart.mov");
        make_source(&tools, &source, fps)?;
        let signal = clock(&tools, &source, fps, 2 * fps, true)?;
        assert_eq!(signal, serde_json::json!(["tv", "bt709", "bt709", "bt709", "yuv420p", "1:1"]));
        let raw_source = read_raw(&tools, &source, 2 * fps)?;
        for (frame, bytes) in raw_source.chunks_exact(FRAME).enumerate() {
            assert_eq!(physical(bytes), frame);
            assert_eq!(bytes[48 * WIDTH + 72], signal_luma(frame, 72, 48));
            assert_eq!(bytes[Y + 100], signal_chroma(frame, 0));
            assert_eq!(bytes[Y + Y / 4 + 100], signal_chroma(frame, 1));
        }

        let original = tools.probe(&source)?;
        let mut cut = Timeline::default();
        (cut.base.width, cut.base.height, cut.base.fps) = (WIDTH as u32, HEIGHT as u32, fps as u32);
        cut.append_video(original.clone())?;
        cut.trim_video(0, 1250, 1750)?;
        let chosen = cut.append_video(original.clone())?;
        cut.trim_video(1, 250, 1250)?;
        cut.append_video(original)?;
        cut.trim_video(2, 1750, 2000)?;
        cut.validate()?;

        let trim = fps / 4;
        let target_program_start = fps / 2; // deliberately not the physical Source IN
        let total = 7 * fps / 4;
        let exact_ids: Vec<_> = (5 * fps / 4..7 * fps / 4)
            .chain(trim..5 * fps / 4)
            .chain(7 * fps / 4..2 * fps)
            .collect();
        assert_eq!(exact_ids.len(), total);
        let clean = root.join("program clean.mp4");
        render(&tools, &cut, &clean)?;
        let original_signal = clock(&tools, &clean, fps, total, false)?;
        let baseline = read_raw(&tools, &clean, total)?;
        for (i, &n) in exact_ids.iter().enumerate() {
            let frame = pixels(&baseline, i);
            assert_eq!(physical(frame), n);
            assert_eq!(frame[48 * WIDTH + 72], signal_luma(n, 72, 48));
        }

        let unavailable = Ramp { name: "no donor", start: trim, len: 2, endpoints: [10, 990] };
        let mut no_change = cut.clone();
        assert!(no_change.set_temporal_strokes(chosen, vec![unavailable.stroke(fps)]).is_err());
        assert_eq!(cut, no_change, "no-donor span remains an atomic authoring refusal");

        for ramp in [
            Ramp { name: "rise", start: trim + LAG, len: 7, endpoints: [0, 1000] },
            Ramp { name: "fall", start: trim, len: 11, endpoints: [1000, 0] },
            Ramp { name: "fractional", start: trim + 5, len: 9, endpoints: [113, 386] },
        ] {
            let mut active = cut.clone();
            active.set_temporal_strokes(chosen, vec![ramp.stroke(fps)])?;
            verify_temporal_frame_echo_clip(&tools, &active, chosen, &AtomicBool::new(false))?;
            let project = root.join(format!("{}.kadrs", ramp.name));
            active.save(&project)?;
            let wire: Value = serde_json::from_slice(&fs::read(&project)?)?;
            assert_eq!(wire["version"], 54);
            let fresh = Timeline::load(&project)?;
            assert_eq!(fresh, active);
            let file = root.join(format!("{}.mp4", ramp.name));
            render(&tools, &fresh, &file)?;
            assert_eq!(clock(&tools, &file, fps, total, false)?, original_signal);
            check_pixels(&baseline, &read_raw(&tools, &file, total)?, &exact_ids, target_program_start, trim, &ramp, fps);
        }
    }
    Ok(())
}
