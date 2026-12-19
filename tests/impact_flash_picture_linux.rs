//! Physical picture oracle for one independent signed Impact Flash offset.
//! The authored plate, ordinal rails and 48 kHz control points are fixed here;
//! no production envelope, filter expression or preview helper supplies truth.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    impact::ImpactPulse,
    impact_flash_offset::ImpactFlashOffset,
    media::MediaTools,
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

const W: usize = 160;
const H: usize = 96;
const Y: usize = W * H;
const FRAME: usize = Y * 3 / 2;
const CLOCK: i64 = 48_000;
const LIFT_AT_ONE: f64 = 255.0 / 4.0;
const PLATES: [(usize, u8); 2] = [(20, 86), (104, 124)];

#[derive(Clone, Copy)]
struct Spec {
    // Each shape's four absolute knots on the original sample-pair clock.
    knots: [i64; 4],
    intensity: f32,
    flash: f32,
    shift: i32,
}
const EVENTS: [Spec; 7] = [
    // Opposite shifts create an overlap that does not exist when unshifted.
    Spec {
        knots: [8_000, 12_000, 14_000, 22_000],
        intensity: 0.75,
        flash: 0.90,
        shift: 8_000,
    },
    Spec {
        knots: [28_000, 36_000, 38_000, 42_800],
        intensity: 0.90,
        flash: 1.0,
        shift: -8_000,
    },
    // The true peak is before frame zero. Its decay must not snap to zero.
    Spec {
        knots: [1_000, 2_000, 3_000, 8_000],
        intensity: 1.0,
        flash: 1.0,
        shift: -4_000,
    },
    // The true peak is beyond the programme. Its approach is still visible.
    Spec {
        knots: [34_000, 44_000, 44_000, 46_000],
        intensity: 0.85,
        flash: 1.0,
        shift: 8_000,
    },
    Spec {
        knots: [39_917, 40_012, 40_012, 40_163],
        intensity: 1.0,
        flash: 1.0,
        shift: 19,
    },
    // Never revive an originally dormant pulse by moving it into frame range.
    Spec {
        knots: [49_000, 50_000, 52_400, 53_400],
        intensity: 1.0,
        flash: 1.0,
        shift: -8_000,
    },
    // 29p only: n=3 is 4965 + 15/29 samples. After the +19 move,
    // a one-sample attack fits the rational frame, but floor gives 0 and
    // rounding to nearest sample gives 1. Neither is the intended 15/29.
    Spec {
        knots: [4_946, 4_947, 4_947, 4_948],
        intensity: 1.0,
        flash: 1.0,
        shift: 19,
    },
];

fn weights(frame: usize, fps: u32, moved: bool) -> [f64; EVENTS.len()] {
    EVENTS.map(|e| {
        if e.knots[1] >= CLOCK || (e.knots[1] == 4_947 && fps != 29) {
            return 0.0;
        }
        let offset = if moved { i64::from(e.shift) } else { 0 };
        // Rational interpolation: compare integer cross products
        // before conversion; only the interpolation ratio itself is f64.
        let [on, peak, release, off] = e.knots.map(|s| (s + offset) * i64::from(fps));
        let t = frame as i64 * CLOCK;
        let weight = if t < on || t >= off {
            0.0
        } else if t < peak {
            (t - on) as f64 / (peak - on) as f64
        } else if t <= release {
            1.0
        } else {
            (off - t) as f64 / (off - release) as f64
        };
        weight * f64::from(e.intensity) * f64::from(e.flash)
    })
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut c = Command::new(tools.ffmpeg());
    c.args(["-nostdin", "-v", "error", "-filter_threads", "1"]);
    c
}

fn read_output(c: &mut Command) -> Result<Vec<u8>> {
    let out = c.output().with_context(|| format!("start {c:?}"))?;
    ensure!(
        out.status.success(),
        "{c:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn make_source(tools: &MediaTools, path: &Path, fps: u32) -> Result<()> {
    let mut child = ffmpeg(tools)
        .args(["-f", "rawvideo", "-pixel_format", "yuv420p", "-video_size"])
        .arg(format!("{W}x{H}"))
        .arg("-framerate")
        .arg(fps.to_string())
        .args([
            // Mark the authored raw bytes as already limited, so the encoder
            // does not convert an inferred full-range input to limited.
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-i",
            "pipe:0",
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
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-video_track_timescale",
        ])
        .arg((fps * 1_000).to_string())
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let write = (|| -> Result<()> {
        let mut writer = child.stdin.take().context("raw input pipe missing")?;
        let mut bytes = vec![128_u8; FRAME];
        bytes[Y..Y + Y / 4].fill(106);
        bytes[Y + Y / 4..].fill(143);
        for n in 0..fps {
            bytes[..Y].fill(86);
            for row in 48..88 {
                bytes[row * W + 94..row * W + 148].fill(124);
            }
            // 7 bits and their bitwise complement in separate physical rails.
            // Strong contrast remains under the largest Flash, without clip.
            for bit in 0..7 {
                let x = 8 + 18 * bit;
                let lit = (n & (1 << bit)) != 0;
                for (y, high) in [(12, lit), (28, !lit)] {
                    for row in y..y + 10 {
                        bytes[row * W + x..row * W + x + 12].fill(if high { 154 } else { 47 });
                    }
                }
            }
            writer.write_all(&bytes)?;
        }
        Ok(())
    })();
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success(),
        "source generation at {fps} fps: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    write
}

fn int(v: &Value) -> Result<i128> {
    if let Some(s) = v.as_str() {
        return s.parse().context("ffprobe integer string");
    }
    Ok(i128::from(v.as_i64().context("ffprobe integer")?))
}

fn physical_clock(tools: &MediaTools, path: &Path, fps: u32) -> Result<()> {
    let probe_path = tools.ffmpeg().with_file_name("ffprobe");
    let probe = if probe_path.is_file() {
        probe_path.as_os_str()
    } else {
        std::ffi::OsStr::new("ffprobe")
    };
    let get = |flag, fields| -> Result<Value> {
        Ok(serde_json::from_slice(&read_output(
            Command::new(probe)
                .args(["-v", "error", "-select_streams", "v:0", flag])
                .args(["-show_entries", fields, "-of", "json"])
                .arg(path),
        )?)?)
    };
    let s = get(
        "-show_streams",
        "stream=time_base,r_frame_rate,avg_frame_rate,duration_ts,nb_frames,width,height,start_pts",
    )?;
    let s = &s["streams"][0];
    ensure!(
        int(&s["width"])? == W as i128
            && int(&s["height"])? == H as i128
            && int(&s["nb_frames"])? == i128::from(fps)
            && int(&s["start_pts"])? == 0
            && s["r_frame_rate"] == format!("{fps}/1")
            && s["avg_frame_rate"] == format!("{fps}/1"),
        "stream not the expected one-second {fps}p source/render: {path:?} {s}"
    );
    let (a, b) = s["time_base"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("stream time base")?;
    let (a, b) = (a.parse::<i128>()?, b.parse::<i128>()?);
    ensure!(a > 0 && b > 0 && int(&s["duration_ts"])? * a == b);
    let fs = get("-show_frames", "frame=pts,best_effort_timestamp")?;
    let fs = fs["frames"].as_array().context("decoded frame PTS")?;
    let ps = get("-show_packets", "packet=pts,duration")?;
    let ps = ps["packets"].as_array().context("packet PTS")?;
    ensure!(fs.len() == fps as usize && ps.len() == fs.len());
    let mut pts = ps
        .iter()
        .map(|p| {
            ensure!(int(&p["duration"])? * a * i128::from(fps) == b);
            int(&p["pts"])
        })
        .collect::<Result<Vec<_>>>()?;
    pts.sort_unstable(); // Packet/decode order may differ from presentation order.
    for (n, (f, p)) in fs.iter().zip(pts).enumerate() {
        for t in [int(&f["pts"])?, int(&f["best_effort_timestamp"])?, p] {
            ensure!(
                t * a * i128::from(fps) == n as i128 * b,
                "{path:?}: {fps}p ordinal {n}, observed {t}×{a}/{b}"
            );
        }
    }
    Ok(())
}

fn decoded(tools: &MediaTools, path: &Path, fps: u32) -> Result<Vec<u8>> {
    physical_clock(tools, path, fps)?;
    let v = read_output(ffmpeg(tools).arg("-i").arg(path).args([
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
    ]))?;
    ensure!(v.len() == FRAME * fps as usize, "short/excess raw {path:?}");
    for (n, f) in v.chunks_exact(FRAME).enumerate() {
        // Interpret signed contrast between each rail cell and its duplicate
        // complement. A brightness change alone cannot fake the same ID.
        let mut id = 0;
        for bit in 0..7 {
            let x = 13 + 18 * bit;
            let d = i16::from(f[16 * W + x]) - i16::from(f[32 * W + x]);
            ensure!(
                d.abs() >= 96,
                "{path:?}: unreadable physical identity at {n} bit {bit}: {d}"
            );
            if d > 0 {
                id |= 1 << bit;
            }
        }
        ensure!(id == n, "{path:?}: expected identity {n}, decoded {id}");
    }
    Ok(v)
}

fn rgb_decoded(tools: &MediaTools, path: &Path, fps: u32) -> Result<Vec<u8>> {
    // Explicit, identical BT.709/limited-to-RGB interpretation on both files,
    // independent of container heuristics. The two constant plate interiors
    // are well away from text/edges, chroma changes, and clipping.
    let v = read_output(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-vf",
        "scale=in_color_matrix=bt709:in_range=tv:out_range=pc:flags=bilinear+full_chroma_int+accurate_rnd,format=rgb24",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?;
    ensure!(v.len() == 3 * Y * fps as usize);
    Ok(v)
}

fn plate(f: &[u8], x: usize) -> f64 {
    let sum: u64 = (56..80)
        .flat_map(|y| f[y * W + x..y * W + x + 24].iter().copied())
        .map(u64::from)
        .sum();
    sum as f64 / (24.0 * 24.0)
}

#[test]
fn signed_flash_uses_physical_picture_ordinal_and_exact_programme_sample_clock() -> Result<()> {
    let tools = MediaTools::discover().context("stock FFmpeg/FFprobe required")?;
    let temp = tempfile::tempdir()?;
    assert!(
        ImpactFlashOffset::new(0).is_err(),
        "zero lives only as absence"
    );

    for fps in [24, 60, 120, 29] {
        let movie = temp.path().join(format!("known-identity-{fps}.mp4"));
        make_source(&tools, &movie, fps)?;
        let original = decoded(&tools, &movie, fps)?;
        let mut clean = Timeline::default();
        clean.base.width = W as u32;
        clean.base.height = H as u32;
        clean.base.fps = fps;
        clean.append_video(tools.probe(&movie)?)?;
        ensure!(clean.duration_ms() == 1_000 && clean.impact_canvas_end_sample() == 48_000);

        let count = if fps == 29 { 7 } else { 6 };
        let mut offsets = BTreeMap::new();
        let mut pulses = Vec::new();
        for (i, e) in EVENTS[..count].iter().enumerate() {
            let id = (i + 1) as u64;
            let [on, peak, release, off] = e.knots;
            pulses.push(ImpactPulse {
                id,
                peak_sample: peak as u64,
                attack_samples: (peak - on) as u32,
                hold_samples: (release - peak) as u32,
                decay_samples: (off - release) as u32,
                intensity: e.intensity,
                flash: e.flash,
                duck: 0.0,
            });
            offsets.insert(id, ImpactFlashOffset::new(e.shift)?);
        }
        let mut ordinary = clean.clone();
        ordinary.set_impact_pulses(pulses.clone())?;
        let mut moved = ordinary.clone();
        moved.set_impact_state_with_offsets(
            pulses.clone(),
            BTreeMap::new(),
            BTreeMap::new(),
            offsets,
        )?;
        let inert = if fps == 24 {
            let mut t = ordinary.clone();
            t.set_impact_state_with_offsets(
                pulses.clone(),
                BTreeMap::new(),
                BTreeMap::new(),
                [(6, ImpactFlashOffset::new(-8_000)?)].into(),
            )?;
            Some(t)
        } else {
            None
        };
        let mut cleared = moved.clone();
        cleared.set_impact_state_with_offsets(
            pulses,
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        )?;
        ensure!(moved.impact_pulses == ordinary.impact_pulses && moved.duration_ms() == 1_000);
        ensure!(cleared.impact_flash_offsets.is_empty());

        let cfg = ExportSettings {
            width: W as u32,
            height: H as u32,
            fps,
            video_rate: VideoRate::Crf(0),
            audio_kbps: 96,
        };
        let render = |name, timeline: &Timeline| {
            let path = temp.path().join(format!("{name}-{fps}.mp4"));
            render_with_settings(&tools, timeline, &path, &cfg, |_| {})
                .with_context(|| format!("{fps}p {name} export"))?;
            Ok::<_, anyhow::Error>(path)
        };
        let a = render("clean", &clean)?;
        let b = render("ordinary", &ordinary)?;
        let c = render("shifted", &moved)?;
        let d = render("cleared", &cleared)?;
        ensure!(
            fs::read(&b)? == fs::read(&d)?,
            "clear changed legacy MP4 bytes at {fps}p"
        );
        if let Some(t) = inert {
            let p = render("dormant-only", &t)?;
            ensure!(
                fs::read(&b)? == fs::read(&p)?,
                "dormant-only offset changed legacy MP4 bytes"
            );
        }
        let rgb = if fps == 24 {
            Some((rgb_decoded(&tools, &a, fps)?, rgb_decoded(&tools, &c, fps)?))
        } else {
            None
        };
        let (a, b, c) = (
            decoded(&tools, &a, fps)?,
            decoded(&tools, &b, fps)?,
            decoded(&tools, &c, fps)?,
        );
        let mut lifts = Vec::new();
        let mut worst = 0.0_f64;
        for n in 0..fps as usize {
            let r = n * FRAME..(n + 1) * FRAME;
            let (src, dry, old, shifted) =
                (&original[r.clone()], &a[r.clone()], &b[r.clone()], &c[r]);
            ensure!(
                src[Y..] == dry[Y..] && dry[Y..] == old[Y..] && dry[Y..] == shifted[Y..],
                "{fps}p #{n}: luma-only Flash changed either chroma plane"
            );
            let expected = [false, true]
                .map(|shift| weights(n, fps, shift).into_iter().fold(0.0, f64::max) * LIFT_AT_ONE);
            for (p, authored_y) in PLATES {
                let base = plate(dry, p);
                ensure!(
                    plate(src, p) == f64::from(authored_y) && base == f64::from(authored_y),
                    "{fps}p #{n}: clean decoded luma plate {p} drifted to {base}"
                );
                let measured = [plate(old, p) - base, plate(shifted, p) - base];
                if p == PLATES[0].0 {
                    lifts.push(measured);
                }
                for (pos, (y, truth)) in measured.into_iter().zip(expected).enumerate() {
                    // Independent continuous oracle versus FFmpeg eq's native
                    // 8-bit fixed-point scale. CRF 0 avoids codec tolerance;
                    // a truly inactive frame must be byte-exact against dry.
                    let err = (y - truth).abs();
                    worst = worst.max(err);
                    ensure!(
                        if truth == 0.0 { y == 0.0 } else { err <= 4.25 },
                        "{fps}p #{n} plate {p}, offset mode {pos}: Y lift {y} vs {truth:.5}"
                    );
                    if truth == 0.0 {
                        ensure!(
                            if pos == 0 { old == dry } else { shifted == dry },
                            "inactive frame drift at {fps}p #{n}"
                        );
                    }
                }
            }
        }
        ensure!(
            lifts[0][0] == 0.0 && lifts[0][1] > 44.0,
            "negative peak clamped/dropped"
        );
        ensure!(lifts.last().unwrap()[1] > 16.0, "right-edge attack lost");
        if fps == 29 {
            let v = lifts[3][1];
            ensure!(
                (28.0..=36.0).contains(&v),
                "4965+15/29 sample misrounded to an integer: {v}"
            );
            eprintln!("29p frame 3 @ 144000/29 samples: rational rise = {v} luma codes");
        } else {
            let f = |sample: u32| -> usize {
                assert_eq!((sample * fps) % 48_000, 0);
                (sample * fps / 48_000) as usize
            };
            let overlap = lifts[f(24_000)];
            ensure!(
                overlap[0] == 0.0 && (27.0..=35.0).contains(&overlap[1]),
                "unexpected overlap result (max, not sum): {overlap:?}"
            );
            let narrow = lifts[f(40_000)];
            ensure!(
                narrow[0] - narrow[1] >= 9.0,
                "+19 samples lost/quantized: {narrow:?}"
            );
            let shadow = lifts[f(44_000)][1];
            ensure!(
                (6.0..=14.0).contains(&shadow),
                "dormant marker entered picture: {shadow}"
            );
            ensure!(
                lifts[f(4_000)][1] == 0.0,
                "decay zero boundary was not dark"
            );
            eprintln!(
                "{fps}p overlap {overlap:?}; +19 {narrow:?}; authored-dormant control {shadow}"
            );
        }
        if let Some((dry_rgb, shifted_rgb)) = rgb {
            let mut worst_rgb = 0.0_f64;
            for (n, lift) in lifts.iter().enumerate() {
                let rgb_expected = lift[1] * 255.0 / 219.0;
                for (p, _) in PLATES {
                    let i = (n * Y + 65 * W + p + 12) * 3;
                    for k in i..i + 3 {
                        let shift = f64::from(shifted_rgb[k]) - f64::from(dry_rgb[k]);
                        let err = (shift - rgb_expected).abs();
                        ensure!(
                            err <= 2.0,
                            "24p #{n}: RGB channel lift {shift} not {rgb_expected:.3}"
                        );
                        worst_rgb = worst_rgb.max(err);
                    }
                }
            }
            eprintln!("24p explicit BT.709 RGB plate lift: max channel error {worst_rgb:.4} codes");
        }
        eprintln!(
            "{fps}p: {} decoded identities and packet/frame PTS on each route, first/final Y {:?}/{:?}, max error {worst:.4} codes; exact clear MP4 and inactive frames",
            fps, lifts[0], lifts.last().unwrap()
        );
    }
    Ok(())
}
