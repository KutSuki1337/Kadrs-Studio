//! Independent physical-media test of the public, read-only Rhythm Mix review.
//! The picture oracle is authored bytes + rational interpolation, not the
//! model's sample_frame, the transition compiler, or the review renderer.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    catalog_portable::{verify_portable_copy, write_portable_copy},
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    foundation::graph::{NodeId, PublishedCurveKey, PublishedField, TransitionPreset},
    media::MediaTools,
    rhythm::BeatMarker,
    timeline::{AudioClip, Timeline},
    track_locks::Lane,
    transition_beat_review::{
        plan_beat_phase_for_marker, prepare_beat_phase_review, BeatPhaseReview,
    },
};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::Write,
    os::unix::fs::MetadataExt,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const WIDTH: usize = 160;
const HEIGHT: usize = 96;
const Y: usize = WIDTH * HEIGHT;
const FRAME: usize = Y * 3 / 2;
const MARK: u64 = 101;
const RATE: usize = 48_000;
const SEAM: u64 = 500;
const OUT: usize = 120_000;
const MIX: NodeId = NodeId(3);
const FIELD: PublishedField = PublishedField::ConstantValue;
const PLATEAUS: [[u8; 3]; 2] = [[50, 90, 162], [190, 166, 94]];
static LIVE: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
struct Case {
    fps: usize,
    phase: usize,
    marker: u64,
    grid: u64,
    delta: i64,
    knots: (u16, u16),
}
const CASES: [Case; 3] = [
    Case {
        fps: 24,
        phase: 3,
        marker: 53700,
        grid: 54000,
        delta: 300,
        knots: (250, 250),
    },
    Case {
        fps: 60,
        phase: 7,
        marker: 53750,
        grid: 53600,
        delta: -150,
        knots: (233, 234),
    },
    Case {
        fps: 120,
        phase: 14,
        marker: 53527,
        grid: 53600,
        delta: 73,
        knots: (233, 234),
    },
];

fn collect(cmd: &mut Command) -> Result<Vec<u8>> {
    let output = cmd.output().with_context(|| format!("run {cmd:?}"))?;
    ensure!(
        output.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}
fn ffmpeg(tools: &MediaTools) -> Command {
    let mut ff = Command::new(tools.ffmpeg());
    ff.args([
        "-nostdin",
        "-v",
        "error",
        "-filter_threads",
        "1",
        "-threads",
        "1",
    ]);
    ff
}
fn probe(tools: &MediaTools, p: &Path, args: &[&str]) -> Result<Value> {
    let sister = tools.ffmpeg().with_file_name("ffprobe");
    let bin = if sister.is_file() {
        sister.as_path()
    } else {
        Path::new("ffprobe")
    };
    Ok(serde_json::from_slice(&collect(
        Command::new(bin)
            .args(["-v", "error", "-of", "json"])
            .args(args)
            .arg(p),
    )?)?)
}
fn int(v: &Value) -> Result<i128> {
    v.as_i64()
        .map(i128::from)
        .or_else(|| v.as_str()?.parse().ok())
        .with_context(|| format!("missing integral clock: {v}"))
}
fn tb(v: &Value) -> Result<(i128, i128)> {
    let (a, b) = v
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("rational time base")?;
    Ok((a.parse()?, b.parse()?))
}
fn rail_high(n: usize, k: usize) -> bool {
    match k {
        0 => true,
        1 => false,
        2..=10 => (n & (1 << (k - 2))) != 0,
        _ => (n & (1 << (k - 11))) == 0,
    }
}
fn source_picture(side: usize, n: usize, dst: &mut [u8]) {
    let [luma, cb, cr] = PLATEAUS[side];
    dst[..Y].fill(luma);
    dst[Y..Y + Y / 4].fill(cb);
    dst[Y + Y / 4..].fill(cr);
    let y = [8, 64][side];
    for k in 0..20 {
        let x = 12 + 6 * k;
        let code = if rail_high(n, k) { 220 } else { 24 };
        for r in y..y + 16 {
            dst[r * WIDTH + x..r * WIDTH + x + 6].fill(code);
        }
    }
}
fn make_source(tools: &MediaTools, dst: &Path, fps: usize, side: usize) -> Result<()> {
    let frequency = [[337, 613], [541, 971]][side];
    let tone = format!(
        "aevalsrc=0.11*sin(2*PI*{}*t)|0.075*sin(2*PI*{}*t):s=48000:d=1.5:c=stereo",
        frequency[0], frequency[1]
    );
    let mut child = ffmpeg(tools)
        .args([
            "-f", "rawvideo", "-pixel_format", "yuv420p", "-video_size", "160x96",
            "-framerate", &fps.to_string(), "-i", "pipe:0", "-f", "lavfi", "-i", &tone,
            "-map", "0:v:0", "-map", "1:a:0", "-vf",
            "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
            "-c:v", "libx264", "-qp", "0", "-preset", "ultrafast", "-threads:v", "1",
            "-bf", "0", "-bsf:v",
            "h264_metadata=colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1:video_full_range_flag=0",
            "-colorspace", "bt709", "-color_range", "tv", "-color_primaries", "bt709",
            "-color_trc", "bt709", "-video_track_timescale", "120000", "-movflags",
            "+write_colr", "-c:a", "pcm_s16le",
        ])
        .arg(dst).stdin(Stdio::piped()).stderr(Stdio::piped()).stdout(Stdio::null()).spawn()?;
    let write = (|| -> Result<()> {
        let mut pipe = child.stdin.take().context("missing raw YUV stdin")?;
        let mut raster = vec![0; FRAME];
        for n in 0..fps * 3 / 2 {
            source_picture(side, n, &mut raster);
            pipe.write_all(&raster)?;
        }
        Ok(())
    })();
    let done = child.wait_with_output()?;
    ensure!(
        done.status.success(),
        "source encode: {}",
        String::from_utf8_lossy(&done.stderr)
    );
    write
}

// Own generated stereo PCM; no program-generated clip or externally
// recorded click. The chirp is centered on the *authored marker sample*,
// which is deliberately off the picture grid, so sound must not be moved.
fn chirp(i: isize) -> f64 {
    let x = i as f64;
    let u = (x.abs() / 760.0).min(1.0);
    (0.5 + 0.5 * (std::f64::consts::PI * u).cos())
        * (std::f64::consts::TAU * (0.065 * x + 0.000018 * x * x)).sin()
}
fn make_a1(tools: &MediaTools, dst: &Path, marker: usize) -> Result<()> {
    let bytes = (OUT as u32) * 4;
    let mut wav = Vec::with_capacity(bytes as usize + 44);
    wav.extend(b"RIFF");
    wav.extend((36 + bytes).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16_u32.to_le_bytes());
    wav.extend(1_u16.to_le_bytes());
    wav.extend(2_u16.to_le_bytes());
    wav.extend((RATE as u32).to_le_bytes());
    wav.extend(((RATE * 4) as u32).to_le_bytes());
    wav.extend(4_u16.to_le_bytes());
    wav.extend(16_u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(bytes.to_le_bytes());
    for i in 0..OUT {
        let t = i as f64 / RATE as f64;
        let d = i as isize - marker as isize;
        for (f, signal) in [(1507., 0.47 * chirp(d)), (1777., 0.34 * chirp(d - 89))] {
            let code =
                ((0.027 * (std::f64::consts::TAU * f * t).sin() + signal) * 32768.).round() as i16;
            wav.extend(code.to_le_bytes());
        }
    }
    fs::write(dst, wav)?;
    let j = probe(tools, dst, &["-select_streams", "a:0", "-show_streams"])?;
    let a = &j["streams"][0];
    assert_eq!(a["codec_name"], "pcm_s16le");
    assert_eq!(a["sample_rate"], "48000");
    assert_eq!(int(&a["channels"])?, 2);
    assert_eq!(int(&a["duration_ts"])?, OUT as i128);
    Ok(())
}
fn prove_a1_lag(pcm: &[u8], marker: usize) {
    for (ch, right) in [(0, 0), (1, 89)] {
        let center = marker + right;
        let correlation = |lag: isize| {
            let (mut aa, mut ab, mut bb) = (0., 0., 0.);
            for k in -670..=670 {
                let i = (center as isize + k + lag) as usize;
                let b =
                    f32::from_le_bytes(pcm[i * 8 + ch * 4..i * 8 + ch * 4 + 4].try_into().unwrap())
                        as f64;
                let a = chirp(k);
                aa += a * a;
                ab += a * b;
                bb += b * b;
            }
            ab / (aa * bb).sqrt()
        };
        let (lag, peak) = (-12..=12)
            .map(|d| (d, correlation(d)))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap();
        assert!(
            lag.abs() <= 2 && peak > 0.85,
            "A1 chirp ch{ch}: lag {lag}, correlation {peak}"
        );
        // Not a test of audio simply falling somewhere near the beat.
        assert!(peak > correlation(-150) + 0.4);
    }
}
fn picture_clock(
    tools: &MediaTools,
    path: &Path,
    fps: usize,
    count: usize,
    original: bool,
) -> Result<Value> {
    let j = probe(tools, path, &[
        "-select_streams", "v:0", "-show_streams", "-show_frames", "-show_entries",
        "stream=codec_name,pix_fmt,width,height,start_pts,duration_ts,time_base,color_range,color_space,color_transfer,color_primaries,sample_aspect_ratio:frame=pts,best_effort_timestamp,width,height,color_range,color_space,color_transfer,color_primaries,sample_aspect_ratio",
    ])?;
    let v = &j["streams"][0];
    assert_eq!((int(&v["width"])?, int(&v["height"])?), (160, 96));
    assert_eq!(v["codec_name"], "h264");
    assert_eq!(v["pix_fmt"], "yuv420p");
    let (a, b) = tb(&v["time_base"])?;
    assert_eq!(int(&v["start_pts"])?, 0);
    assert_eq!(int(&v["duration_ts"])? * a * fps as i128, count as i128 * b);
    let frames = j["frames"]
        .as_array()
        .context("physical video observations")?;
    assert_eq!(frames.len(), count);
    for (n, frame) in frames.iter().enumerate() {
        let pts = int(&frame["pts"])?;
        assert_eq!(pts, int(&frame["best_effort_timestamp"])?);
        assert_eq!(pts * a * fps as i128, n as i128 * b);
        assert_eq!((int(&frame["width"])?, int(&frame["height"])?), (160, 96));
        if original {
            for item in [v, frame] {
                for tag in ["color_space", "color_transfer", "color_primaries"] {
                    assert_eq!(item[tag], "bt709");
                }
                assert_eq!(item["color_range"], "tv");
                assert_eq!(item["sample_aspect_ratio"], "1:1");
            }
        }
    }
    Ok(j)
}
fn yuv(tools: &MediaTools, p: &Path, count: usize) -> Result<Vec<u8>> {
    let bytes = collect(ffmpeg(tools).arg("-i").arg(p).args([
        "-map",
        "0:v:0",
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
    assert_eq!(bytes.len(), count * FRAME);
    Ok(bytes)
}
fn rgba_frame(tools: &MediaTools, p: &Path, n: usize) -> Result<Vec<u8>> {
    let f = format!("select=eq(n\\,{n})");
    let bytes = collect(ffmpeg(tools).arg("-i").arg(p).args([
        "-map",
        "0:v:0",
        "-vf",
        &f,
        "-frames:v",
        "1",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "rgba",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?;
    assert_eq!(bytes.len(), 4 * Y);
    Ok(bytes)
}
fn aac(tools: &MediaTools, p: &Path) -> Result<(Value, Vec<u8>)> {
    let j = probe(tools, p, &[
        "-select_streams", "a:0", "-show_streams", "-show_packets", "-show_data_hash", "sha256", "-show_entries",
        "stream=codec_name,time_base,start_pts,channels,sample_rate,duration_ts:packet=pts,dts,duration,size,data_hash,side_data_list",
    ])?;
    let a = &j["streams"][0];
    assert_eq!(a["codec_name"], "aac");
    assert_eq!(a["time_base"], "1/48000");
    assert_eq!(int(&a["channels"])?, 2);
    assert_eq!(a["sample_rate"], "48000");
    assert_eq!(int(&a["start_pts"])?, 0);
    assert_eq!(int(&a["duration_ts"])?, OUT as i128);
    let mut end = -1024;
    for (i, p) in j["packets"]
        .as_array()
        .context("stock AAC packet table")?
        .iter()
        .enumerate()
    {
        assert_eq!((int(&p["pts"])?, int(&p["dts"])?), (end, end));
        let duration = int(&p["duration"])?;
        assert!((1..=1024).contains(&duration));
        if i == 0 {
            assert_eq!(p["side_data_list"][0]["skip_samples"], 1024);
        }
        assert!(p["data_hash"]
            .as_str()
            .is_some_and(|s| s.starts_with("SHA256:") && s.len() == 71));
        end += duration;
    }
    assert_eq!(end, OUT as i128);
    let pcm = collect(ffmpeg(tools).arg("-i").arg(p).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ]))?;
    assert_eq!(pcm.len(), OUT.div_ceil(1024) * 1024 * 8);
    Ok((j, pcm))
}
fn key(at_permille: u16, value: f32) -> PublishedCurveKey {
    PublishedCurveKey { at_permille, value }
}
fn same_codes(a: &[u8], b: &[u8], what: impl std::fmt::Display) -> Result<()> {
    assert_eq!(a.len(), b.len());
    if let Some((i, (a, b))) = a.iter().zip(b).enumerate().find(|(_, (a, b))| a != b) {
        anyhow::bail!("{what}: first unequal code {i}: {a} versus {b}");
    }
    Ok(())
}
// Mathematical reference using integer fractions of the authored frame clock.
// Neither this calculation nor the authored rails calls the app's Mix sampler.
fn after_ratio(i: usize, n: usize, (left, right): (u16, u16)) -> (usize, usize) {
    let t = 1000 * i;
    let lo = usize::from(left) * n;
    let hi = usize::from(right) * n;
    if t < lo {
        (t, 2 * lo)
    } else if t <= hi {
        (1, 2)
    } else {
        (1000 * n + t - 2 * hi, 2 * (1000 * n - hi))
    }
}
fn assert_mix(
    a: &[u8],
    b: &[u8],
    shown: &[u8],
    (num, den): (usize, usize),
    what: impl std::fmt::Display,
) -> Result<()> {
    for (p, (&actual, (&a, &b))) in shown.iter().zip(a.iter().zip(b)).enumerate() {
        let v = usize::from(a) * (den - num) + usize::from(b) * num;
        let floor = v / den;
        let r = v % den;
        // Exact codes at all non-ties. On an exact mathematical half-code
        // inside the ramp either adjacent code is a valid fixed-point tie.
        let actual = usize::from(actual);
        ensure!(
            actual == floor + usize::from(2 * r > den) || (2 * r == den && actual == floor + 1),
            "{what} code {p}: {actual}, analytic {v}/{den}"
        );
    }
    Ok(())
}
fn marker(id: u64, sample: u64) -> BeatMarker {
    BeatMarker { id, sample }
}
fn make_cut(
    tools: &MediaTools,
    case: Case,
    paths: [&Path; 2],
    a1: Option<&Path>,
) -> Result<(Timeline, u64, BeatMarker)> {
    let mut cut = Timeline::default();
    (cut.base.width, cut.base.height, cut.base.fps) = (160, 96, case.fps as u32);
    let seam = cut.append_video(tools.probe(paths[0])?)?;
    cut.append_video(tools.probe(paths[1])?)?;
    let mut graph = TransitionPreset::keyframed_mix();
    graph.set_published_animation(MIX, FIELD, Some(vec![key(0, 0.), key(1000, 1.)]))?;
    cut.set_transition_graph(seam, SEAM, graph)?;
    if let Some(p) = a1 {
        let (path, ms) = tools.probe_audio(p)?;
        assert_eq!(ms, 2500);
        cut.audio.push(AudioClip {
            id: 33,
            track: 0,
            path,
            source_duration_ms: ms,
            in_ms: 0,
            out_ms: ms,
            start_ms: 0,
            gain: 0.8,
        });
    }
    let chosen = marker(MARK, case.marker);
    let frame_samples = RATE as u64 / case.fps as u64;
    cut.set_beat_markers(vec![
        chosen,
        marker(102, 48_000 + 8 * frame_samples + 5),
        marker(103, 48_000),
        marker(104, 72_000),
        marker(105, 48_001),
        marker(106, 71_999),
        marker(107, 48_000 + frame_samples * 3 / 2),
        marker(108, 60_000),
    ])?;
    cut.validate()?;
    assert_eq!(cut.duration_ms(), 2500);
    Ok((cut, seam, chosen))
}
fn render(
    tools: &MediaTools,
    t: &Timeline,
    stock_settings: ExportSettings,
    dest: &Path,
) -> Result<()> {
    render_with_settings(tools, t, dest, &stock_settings, |_| {})
}

fn still_matches(held: &[u8], expected: &[u8], left: usize, right: usize) {
    let p = |buf: &[u8], x: usize, y: usize| -> [u8; 4] {
        buf[4 * (y * WIDTH + x)..4 * (y * WIDTH + x) + 4]
            .try_into()
            .unwrap()
    };
    assert_eq!(held.len(), 4 * Y);
    // Compare fresh CRF17 bakes on advance-selected stable interiors, not
    // whole lossy frame hashes. Full CRF0 frame checks below have no such tolerance.
    for (x, y) in [(41, 36), (79, 43), (119, 53)] {
        let (a, b) = (p(held, x, y), p(expected, x, y));
        for ch in 0..3 {
            assert!(
                a[ch].abs_diff(b[ch]) <= 4,
                "stock readback RGBA at {x},{y}: {a:?} {b:?}"
            );
        }
        assert_eq!(a[3], 255);
    }
    for (row, n) in [(16, left), (72, right)] {
        let lumaish = |rgba: [u8; 4]| i16::from(rgba[0]) + i16::from(rgba[1]) + i16::from(rgba[2]);
        let mid = (lumaish(p(held, 15, row)) + lumaish(p(held, 21, row))) / 2;
        for k in 0..20 {
            let x = 15 + k * 6;
            let a = lumaish(p(held, x, row));
            let b = lumaish(p(expected, x, row));
            assert_eq!(
                a > mid,
                rail_high(n, k),
                "physical rail reference y{row}, bit{k}, Source{n}"
            );
            assert!(
                a.abs_diff(b) <= 24,
                "real stock review rail code mismatch y{row}, bit{k}"
            );
            assert!(
                a.abs_diff(mid) > 20,
                "indeterminate held rail y{row}, bit{k}"
            );
        }
    }
}

fn refuses_without_edit(
    review: &BeatPhaseReview,
    mut t: Timeline,
    seam: u64,
    duration: u64,
    choice: BeatMarker,
    reason: &str,
) -> Result<()> {
    let sealed = serde_json::to_vec(&t)?;
    let err = review
        .apply_to(&mut t, seam, duration, choice)
        .err()
        .with_context(|| format!("stale Apply accepted: {reason}"))?;
    assert!(
        format!("{err:#}").contains(reason),
        "{err:#}; expected {reason}"
    );
    assert_eq!(serde_json::to_vec(&t)?, sealed);
    Ok(())
}

fn negative_scope(
    tools: &MediaTools,
    t: &Timeline,
    r: &BeatPhaseReview,
    seam: u64,
    m: BeatMarker,
) -> Result<()> {
    let initial = serde_json::to_vec(t)?;
    let refuses_plan = |cut: &Timeline, choice: BeatMarker, reason: &str| -> Result<()> {
        let baseline = serde_json::to_vec(cut)?;
        let error = plan_beat_phase_for_marker(cut, seam, SEAM, choice)
            .err()
            .with_context(|| format!("invalid phase accepted: {reason}"))?;
        assert!(
            format!("{error:#}").contains(reason),
            "expected {reason}: {error:#}"
        );
        assert_eq!(serde_json::to_vec(cut)?, baseline);
        Ok(())
    };
    refuses_plan(t, marker(m.id + 999, m.sample), "установленную метку")?;
    refuses_plan(t, marker(m.id, m.sample + 1), "установленную метку")?;
    for (id, reason) in [
        (103, "внутри стыка"),
        (104, "внутри стыка"),
        (105, "на границе или вне стыка"),
        (106, "на границе или вне стыка"),
        (107, "посередине между"),
        (108, "уже совмещён"),
    ] {
        let choice = t.beat_markers.iter().copied().find(|g| g.id == id).unwrap();
        refuses_plan(t, choice, reason)?;
    }
    let right = t.base.clips[1].id;
    let next = t
        .beat_markers
        .iter()
        .copied()
        .find(|g| g.id == 102)
        .unwrap();
    let legitimate_other = plan_beat_phase_for_marker(t, seam, SEAM, next)?;
    assert_ne!(legitimate_other.anchor.frame, r.plan().anchor.frame);
    for (s, d, c) in [(right, SEAM, m), (seam, SEAM + 125, m), (seam, SEAM, next)] {
        refuses_without_edit(r, t.clone(), s, d, c, "Стык или выбранная метка изменились")?;
    }
    let mut moved = t.clone();
    let mut marks = moved.beat_markers.clone();
    marks.iter_mut().find(|g| g.id == m.id).unwrap().sample += 1;
    moved.set_beat_markers(marks)?;
    refuses_without_edit(
        r,
        moved,
        seam,
        SEAM,
        m,
        "Монтаж или установленные метки изменились",
    )?;
    let mut removed = t.clone();
    removed.set_beat_markers(
        t.beat_markers
            .iter()
            .copied()
            .filter(|g| g.id != m.id)
            .collect(),
    )?;
    refuses_without_edit(
        r,
        removed,
        seam,
        SEAM,
        m,
        "Монтаж или установленные метки изменились",
    )?;
    let mut other_graph = t.clone();
    other_graph.set_transition_graph(seam, SEAM, TransitionPreset::sweep())?;
    assert!(plan_beat_phase_for_marker(&other_graph, seam, SEAM, m).is_err());
    refuses_without_edit(
        r,
        other_graph,
        seam,
        SEAM,
        m,
        "Монтаж или установленные метки изменились",
    )?;
    let mut arbitrary = t.clone();
    let mut preset = t.transition_graph(seam).unwrap().clone();
    preset.set_published_animation(
        MIX,
        FIELD,
        Some(vec![key(0, 0.), key(350, 0.73), key(1000, 1.)]),
    )?;
    arbitrary.set_transition_graph(seam, SEAM, preset)?;
    refuses_plan(&arbitrary, m, "другая форма Mix A/B")?;
    let mut locked = t.clone();
    locked.set_edit_lock(Lane::V1, true)?;
    assert!(plan_beat_phase_for_marker(&locked, seam, SEAM, m).is_err());
    let bytes = serde_json::to_vec(&locked)?;
    assert!(r.apply_to(&mut locked, seam, SEAM, m).is_err());
    assert_eq!(serde_json::to_vec(&locked)?, bytes);
    let cancel = AtomicBool::new(true);
    let err = prepare_beat_phase_review(tools, t, seam, SEAM, m, &cancel)
        .err()
        .context("pre-cancel prepared actual Review")?;
    assert!(format!("{err:#}").contains("отменено"));
    assert_eq!(serde_json::to_vec(t)?, initial);
    Ok(())
}

fn retire_original(
    r: &BeatPhaseReview,
    official: &Path,
    work: &Path,
    t: &Timeline,
    seam: u64,
    m: BeatMarker,
    tag: &str,
) -> Result<()> {
    let held = work.join(format!("held original {tag}"));
    let clone = work.join(format!("same bytes new inode {tag}"));
    let old = fs::metadata(official)?;
    fs::copy(official, &clone)?;
    File::open(&clone)?.set_modified(old.modified()?)?;
    assert_ne!(fs::metadata(&clone)?.ino(), old.ino());
    assert_eq!(fs::read(&clone)?, fs::read(official)?);
    fs::rename(official, &held)?;
    fs::rename(&clone, official)?;
    let result = (|| -> Result<()> {
        let err = r
            .revalidate_sources()
            .err()
            .context("review kept a replaced source")?;
        assert!(
            format!("{err:#}").contains(&format!("Оригинал {tag} изменился")),
            "{err:#}"
        );
        refuses_without_edit(
            r,
            t.clone(),
            seam,
            SEAM,
            m,
            &format!("Оригинал {tag} изменился"),
        )?;
        Ok(())
    })();
    fs::rename(official, &clone)?;
    fs::rename(&held, official)?;
    result
}

#[test]
fn installed_beat_changes_exactly_one_half_mix_picture_at_24_60_120_or_refuses_atomically(
) -> Result<()> {
    let tools = MediaTools::discover()?;
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    for case in CASES {
        let work = root.join(format!("{} physical", case.fps));
        fs::create_dir(&work)?;
        let paths = [
            work.join("Original A — left.mov"),
            work.join("Original B — right.mov"),
        ];
        let media = [paths[0].as_path(), paths[1].as_path()];
        let n = case.fps / 2;
        let s = case.fps;
        let physical = s * 5 / 2;
        let at = s + case.phase;
        let mut pixels = Vec::new();
        for (i, p) in media.into_iter().enumerate() {
            make_source(&tools, p, s, i)?;
            picture_clock(&tools, p, s, s + n, true)?;
            let images = yuv(&tools, p, s + n)?;
            let mut reference = vec![0; FRAME];
            for (f, actual) in images.chunks_exact(FRAME).enumerate() {
                source_picture(i, f, &mut reference);
                same_codes(
                    actual,
                    &reference,
                    format_args!("physical original {i}, Source {f}"),
                )?;
            }
            pixels.push(images);
            let audio = probe(&tools, p, &["-select_streams", "a:0", "-show_streams"])?;
            assert_eq!(audio["streams"][0]["codec_name"], "pcm_s16le");
            assert_eq!(int(&audio["streams"][0]["duration_ts"])?, 72_000);
        }
        let a1_path = work.join("Detached authored rhythm A1.wav");
        let a1 = if s == 60 {
            make_a1(&tools, &a1_path, case.marker as usize)?;
            Some(a1_path.as_path())
        } else {
            None
        };
        let owned_files = paths
            .iter()
            .map(|p| p.as_path())
            .chain(a1)
            .map(|p| Ok((p, fs::read(p)?)))
            .collect::<Result<Vec<_>>>()?;
        let (before, seam, m) = make_cut(&tools, case, media, a1)?;
        let source_project = work.join("Authored baseline.kadrs");
        before.save(&source_project)?;
        let untouched = fs::read(&source_project)?;
        let typed_before = serde_json::to_vec(&before)?;
        let review = prepare_beat_phase_review(&tools, &before, seam, SEAM, m, &LIVE)?;
        assert_eq!(serde_json::to_vec(&before)?, typed_before);
        assert_eq!(fs::read(&source_project)?, untouched);
        let plan = review.plan();
        assert_eq!(plan.marker, m);
        assert_eq!(
            (
                plan.anchor.frame,
                plan.anchor.seam_frame,
                plan.anchor.seam_frames
            ),
            (at as u64, case.phase as u64, n as u64)
        );
        assert_eq!(
            (plan.anchor.frame_sample, plan.anchor.delta_samples),
            (case.grid, case.delta)
        );
        let phase_curve = plan
            .preset
            .animation
            .as_ref()
            .context("approved Mix curve")?;
        let mut expected = vec![key(0, 0.), key(case.knots.0, 0.5)];
        if case.knots.0 != case.knots.1 {
            expected.push(key(case.knots.1, 0.5));
        }
        expected.push(key(1000, 1.));
        assert_eq!(phase_curve.keys, expected);
        assert_eq!(plan.preset.published_value(MIX, FIELD), Some(0.5));
        assert_eq!(
            (
                review.frame().fps,
                review.frame().frame,
                review.frame().width,
                review.frame().height
            ),
            (s as u32, at as u64, 160, 96)
        );
        review.revalidate_for(&before, seam, SEAM, m)?;

        let mut after = before.clone();
        review.apply_to(&mut after, seam, SEAM, m)?;
        assert_eq!(after.transition_graph(seam), Some(&plan.preset));
        let mut restored = after.clone();
        restored.set_transition_graph(
            seam,
            SEAM,
            before.transition_graph(seam).unwrap().clone(),
        )?;
        assert_eq!(
            serde_json::to_vec(&restored)?,
            typed_before,
            "Apply changed something outside the one Mix curve"
        );
        assert!(plan_beat_phase_for_marker(&after, seam, SEAM, m).is_err());
        refuses_without_edit(
            &review,
            after.clone(),
            seam,
            SEAM,
            m,
            "Монтаж или установленные метки изменились",
        )?;

        let before_cfg = work.join("Baseline actual lossless.mp4");
        let after_cfg = work.join("Applied actual lossless.mp4");
        let stock = ExportSettings::from_timeline(&before);
        let lossless = ExportSettings {
            video_rate: VideoRate::Crf(0),
            ..stock
        };
        render(&tools, &before, lossless, &before_cfg)?;
        render(&tools, &after, lossless, &after_cfg)?;
        let clock = picture_clock(&tools, &before_cfg, s, physical, false)?;
        assert_eq!(
            picture_clock(&tools, &after_cfg, s, physical, false)?,
            clock
        );
        let dry = yuv(&tools, &before_cfg, physical)?;
        let applied = yuv(&tools, &after_cfg, physical)?;
        let snap = |p: &[u8], k: usize| -> std::ops::Range<usize> {
            assert!(k < p.len() / FRAME);
            k * FRAME..(k + 1) * FRAME
        };
        let mut physical_midpoints = Vec::new();
        let plane = Y / 4;
        let sample = 46 * WIDTH + 75;
        for q in 0..physical {
            let frame = snap(&applied, q);
            let (a, b) = (&dry[frame.clone()], &applied[frame]);
            if (s..s + n).contains(&q) {
                let pa = &pixels[0][q * FRAME..(q + 1) * FRAME];
                let i = q - s;
                let pb = &pixels[1][i * FRAME..(i + 1) * FRAME];
                assert_mix(pa, pb, a, (i, n), format_args!("{s}p old Program {q}"))?;
                assert_mix(
                    pa,
                    pb,
                    b,
                    after_ratio(i, n, case.knots),
                    format_args!("{s}p applied Program {q}"),
                )?;
                if b[sample] == 120 {
                    physical_midpoints.push(q);
                }
            } else {
                let (side, i) = if q < s { (0, q) } else { (1, q - s) };
                let expected = &pixels[side][i * FRAME..(i + 1) * FRAME];
                same_codes(a, expected, format_args!("{s}p before exterior {q}"))?;
                same_codes(b, expected, format_args!("{s}p after exterior {q}"))?;
            }
        }
        assert_eq!(physical_midpoints, vec![at]);
        let painted = &applied[snap(&applied, at)];
        assert_eq!(
            (
                painted[sample],
                painted[Y + plane / 2],
                painted[Y + plane + plane / 2]
            ),
            (120, 128, 128)
        );
        assert!(
            applied[(at - 1) * FRAME + sample] < 120 && applied[(at + 1) * FRAME + sample] > 120
        );
        let baseline_audio = aac(&tools, &before_cfg)?;
        let current_audio = aac(&tools, &after_cfg)?;
        assert!(
            current_audio.0 == baseline_audio.0,
            "AAC packets/PTS changed"
        );
        assert!(current_audio.1 == baseline_audio.1, "decoded PCM changed");
        if a1.is_some() {
            prove_a1_lag(&current_audio.1, case.marker as usize);
        }

        let before_stock = work.join("Baseline independent stock.mp4");
        let after_stock = work.join("Applied independent stock.mp4");
        render(&tools, &before, stock, &before_stock)?;
        render(&tools, &after, stock, &after_stock)?;
        assert_eq!(
            picture_clock(&tools, &before_stock, s, physical, false)?,
            picture_clock(&tools, &after_stock, s, physical, false)?
        );
        let old_stock = aac(&tools, &before_stock)?;
        let new_stock = aac(&tools, &after_stock)?;
        assert!(
            old_stock.0 == new_stock.0 && old_stock.1 == new_stock.1,
            "stock AAC or decoded PCM changed"
        );
        let ab = review.frame();
        still_matches(
            &ab.before,
            &rgba_frame(&tools, &before_stock, at)?,
            at,
            case.phase,
        );
        still_matches(
            &ab.after,
            &rgba_frame(&tools, &after_stock, at)?,
            at,
            case.phase,
        );
        let point = 4 * sample;
        assert!(
            ab.after[point..point + 3]
                .iter()
                .map(|&v| u16::from(v))
                .sum::<u16>()
                > ab.before[point..point + 3]
                    .iter()
                    .map(|&v| u16::from(v))
                    .sum::<u16>()
                    + 55,
            "review must expose a genuine color/brightness difference at the physical phase"
        );

        let output_project = work.join("Applied ordinary project.kadrs");
        after.save(&output_project)?;
        let stored = fs::read(&output_project)?;
        let doc: Value = serde_json::from_slice(&stored)?;
        assert_eq!(
            doc["version"], 53,
            "only existing Mix curve schema should be used"
        );
        let reopened = Timeline::load(&output_project)?;
        assert_eq!(reopened, after);
        let saved_again = work.join("Ordinary reopened project.kadrs");
        reopened.save(&saved_again)?;
        assert_eq!(fs::read(saved_again)?, stored);
        for (p, bytes) in &owned_files {
            assert_eq!(&fs::read(p)?, bytes);
        }
        assert_eq!(fs::read(&source_project)?, untouched);

        if s == 24 {
            negative_scope(&tools, &before, &review, seam, m)?;
            retire_original(&review, media[1], &work, &before, seam, m, "B")?;
        }
        if let Some(a1) = a1 {
            retire_original(&review, a1, &work, &before, seam, m, "A1")?;
            let portable = work.join("Original Portable");
            assert_eq!(write_portable_copy(&after, &portable, &LIVE)?.assets, 3);
            let moved = work.join("Moved Portable");
            fs::rename(portable, &moved)?;
            for (ix, (p, _)) in owned_files.iter().enumerate() {
                fs::rename(p, work.join(format!("withheld source {ix}")))?;
                assert!(!p.exists());
            }
            let relocated = Timeline::load(&verify_portable_copy(&moved, &LIVE)?.project_file)?;
            let mut compare = relocated.clone();
            for (a, b) in compare.base.clips.iter_mut().zip(&after.base.clips) {
                a.media.path = b.media.path.clone();
            }
            compare.audio[0].path = after.audio[0].path.clone();
            assert_eq!(compare, after);
            let exported = work.join("Cold moved Portable lossless.mp4");
            render(&tools, &relocated, lossless, &exported)?;
            assert_eq!(picture_clock(&tools, &exported, s, physical, false)?, clock);
            same_codes(
                &yuv(&tools, &exported, physical)?,
                &applied,
                "cold moved Portable physical video",
            )?;
            let cold = aac(&tools, &exported)?;
            assert!(
                cold.0 == current_audio.0 && cold.1 == current_audio.1,
                "cold Portable audio changed"
            );
        }
        println!("BEAT-PHASE {s}p frames={physical} seam=[{s},{}) marker={} selected={at} sample={} delta={} knots={:?}, only physical midpoint, exact lossless codes/AAC/PCM",
            s+n,m.sample,case.grid,case.delta,case.knots);
    }
    Ok(())
}
