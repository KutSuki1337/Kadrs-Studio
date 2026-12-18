//! Physical A/B and Programme regression for the published Mix curve.
//! Expected weights and exact source pictures are calculated independently
//! from the production graph compiler and model sampler.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    catalog_portable::{verify_portable_copy, write_portable_copy},
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    foundation::graph::{
        GraphNodeKind, NodeId, PublishedCurveKey, PublishedField, TransitionPreset,
        ANIMATED_CONSTANT_PRESET_VERSION, PARAMETRIC_PRESET_VERSION,
    },
    impact_preview::render_transition_curve_ab,
    media::{command, MediaTools},
    timeline::Timeline,
};
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const WIDTH: usize = 112;
const HEIGHT: usize = 64;
const Y: usize = WIDTH * HEIGHT;
const FRAME: usize = Y * 3 / 2;
const RATE: usize = 48_000;
const SEAM: u64 = 625;
const MIX: NodeId = NodeId(3);
const FIELD: PublishedField = PublishedField::ConstantValue;
const KNOTS: [(u16, f32); 4] = [(0, 0.0), (333, 0.72), (667, 0.30), (1000, 1.0)];
const FREQ: [[f64; 2]; 2] = [[390.0, 660.0], [870.0, 1110.0]];
static LIVE: AtomicBool = AtomicBool::new(false);

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut ff = command(tools.ffmpeg());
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

fn checked(cmd: &mut Command) -> Result<Vec<u8>> {
    let out = cmd.output().with_context(|| format!("launch {cmd:?}"))?;
    ensure!(
        out.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn source_luma(side: usize, n: usize, x: usize, y: usize) -> u8 {
    if y < 5 || y >= HEIGHT - 5 {
        let phase = x / 4;
        let bit = match phase % 14 {
            0 => true,
            1 => side == 1,
            2..=10 => n & (1 << (phase % 14 - 2)) != 0,
            11 => side == 0,
            12 => (n.count_ones() & 1) != 0,
            _ => false,
        };
        return if bit { 222 } else { 23 };
    }
    let tile = (7 * (x / 8) + 3 * (y / 7) + n / 4) % 17;
    let mark = usize::from((10 + (n % 79)..19 + (n % 79)).contains(&x)) * 18;
    (35 + (n % 27) + tile + mark + 116 * side) as u8
}

fn chroma(side: usize, n: usize) -> [u8; 2] {
    if side == 0 {
        [85 + (n % 23) as u8, 153 + (n % 11) as u8]
    } else {
        [158 - (n % 19) as u8, 86 + (n % 31) as u8]
    }
}

fn expected_source(side: usize, n: usize, buffer: &mut [u8]) {
    for (at, entry) in buffer[..Y].iter_mut().enumerate() {
        *entry = source_luma(side, n, at % WIDTH, at / WIDTH);
    }
    let [cb, cr] = chroma(side, n);
    buffer[Y..Y + Y / 4].fill(cb);
    buffer[Y + Y / 4..].fill(cr);
}

fn make_source(tools: &MediaTools, dst: &Path, fps: usize, side: usize) -> Result<()> {
    let (l, r) = (FREQ[side][0], FREQ[side][1]);
    let tone = format!("aevalsrc=0.11*sin(2*PI*{l}*t)|0.075*sin(2*PI*{r}*t):s=48000:d=2");
    let raster = format!("{WIDTH}x{HEIGHT}");
    let rate = fps.to_string();
    let mut child = ffmpeg(tools)
        .args([
            "-f", "rawvideo", "-pixel_format", "yuv420p", "-video_size", &raster,
            "-framerate", &rate, "-i", "pipe:0", "-f", "lavfi", "-i", &tone,
            "-map", "0:v:0", "-map", "1:a:0", "-c:v", "libx264", "-qp", "0",
            "-preset", "ultrafast", "-threads:v", "1", "-bf", "0",
            // Tag the raw AVFrames before the encoder. On FFmpeg 7.1,
            // output tags alone convert already-authored limited YUV.
            "-vf", "setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
            "-bsf:v", "h264_metadata=colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1:video_full_range_flag=0",
            "-color_range", "tv", "-colorspace", "bt709", "-color_primaries", "bt709",
            "-color_trc", "bt709", "-movflags", "+write_colr", "-video_track_timescale", "120000",
            "-c:a", "alac",
        ])
        .arg(dst)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let written = (|| -> Result<()> {
        let mut writer = child.stdin.take().context("raw input pipe")?;
        let mut image = vec![0; FRAME];
        for n in 0..2 * fps {
            expected_source(side, n, &mut image);
            writer.write_all(&image)?;
        }
        Ok(())
    })();
    let done = child.wait_with_output()?;
    ensure!(
        done.status.success(),
        "source encode: {}",
        String::from_utf8_lossy(&done.stderr)
    );
    written
}

fn exact_codes(actual: &[u8], expected: &[u8], context: impl std::fmt::Display) -> Result<()> {
    ensure!(
        actual.len() == expected.len(),
        "{context}: frame length changed"
    );
    if let Some((at, (&obs, &want))) = actual
        .iter()
        .zip(expected)
        .enumerate()
        .find(|(_, (a, b))| a != b)
    {
        anyhow::bail!("{context}: first byte mismatch at {at}, actual {obs}, expected {want}");
    }
    Ok(())
}

fn probe(tools: &MediaTools, path: &Path, args: &[&str]) -> Result<Value> {
    let ffprobe = tools.ffmpeg().with_file_name("ffprobe");
    let mut c = command(if ffprobe.is_file() {
        &ffprobe
    } else {
        Path::new("ffprobe")
    });
    Ok(serde_json::from_slice(&checked(
        c.args(["-v", "error"])
            .args(args)
            .args(["-of", "json"])
            .arg(path),
    )?)?)
}

fn number(n: &Value) -> Result<i128> {
    Ok(if let Some(k) = n.as_i64() {
        i128::from(k)
    } else {
        n.as_str()
            .context("missing physical integer clock field")?
            .parse()?
    })
}

fn video(
    tools: &MediaTools,
    path: &Path,
    fps: usize,
    count: usize,
    source: bool,
) -> Result<Vec<u8>> {
    let j = probe(tools, path, &[
        "-select_streams", "v:0", "-show_streams", "-show_frames", "-show_entries",
        "stream=codec_name,pix_fmt,color_range,color_space,color_transfer,color_primaries,width,height,time_base,nb_frames,duration_ts:frame=pts,best_effort_timestamp",
    ])?;
    let s = &j["streams"][0];
    assert_eq!(
        (number(&s["width"])?, number(&s["height"])?),
        (WIDTH as i128, HEIGHT as i128)
    );
    assert_eq!(s["codec_name"], "h264");
    assert_eq!(s["pix_fmt"], "yuv420p");
    if source {
        for (f, expected) in [
            ("color_range", "tv"),
            ("color_space", "bt709"),
            ("color_transfer", "bt709"),
            ("color_primaries", "bt709"),
        ] {
            assert_eq!(s[f], expected, "source {f}");
        }
    }
    let (num, den) = s["time_base"]
        .as_str()
        .and_then(|v| v.split_once('/'))
        .context("real video time base")?;
    let (num, den): (i128, i128) = (num.parse()?, den.parse()?);
    assert_eq!(number(&s["nb_frames"])?, count as i128);
    assert_eq!(
        number(&s["duration_ts"])? * num * fps as i128,
        count as i128 * den
    );
    let pk = probe(
        tools,
        path,
        &[
            "-select_streams",
            "v:0",
            "-show_packets",
            "-show_entries",
            "packet=pts",
        ],
    )?;
    let mut packet_pts = pk["packets"]
        .as_array()
        .context("video packets")?
        .iter()
        .map(|p| number(&p["pts"]))
        .collect::<Result<Vec<_>>>()?;
    packet_pts.sort_unstable();
    let frames = j["frames"].as_array().context("video frames")?;
    assert_eq!((frames.len(), packet_pts.len()), (count, count));
    for (i, (f, packet)) in frames.iter().zip(packet_pts).enumerate() {
        for pts in [
            number(&f["pts"])?,
            number(&f["best_effort_timestamp"])?,
            packet,
        ] {
            assert_eq!(
                pts * num * fps as i128,
                i as i128 * den,
                "presentation ordinal {i}"
            );
        }
    }
    let bytes = checked(ffmpeg(tools).arg("-i").arg(path).args([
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
    assert_eq!(bytes.len(), count * FRAME);
    Ok(bytes)
}

fn audio(tools: &MediaTools, path: &Path, samples: usize) -> Result<(Value, Vec<u8>)> {
    let j = probe(tools, path, &[
        "-select_streams", "a:0", "-show_streams", "-show_packets", "-show_data_hash", "sha256",
        "-show_entries", "stream=codec_name,time_base,channels,sample_rate,duration_ts:packet=pts,dts,duration,data_hash,side_data_list",
    ])?;
    let s = &j["streams"][0];
    assert_eq!(s["codec_name"], "aac");
    assert_eq!(s["time_base"], "1/48000");
    assert_eq!(number(&s["channels"])?, 2);
    assert_eq!(number(&s["sample_rate"])?, RATE as i128);
    assert_eq!(number(&s["duration_ts"])?, samples as i128);
    let packets = j["packets"].as_array().context("AAC packets")?;
    let mut next = -1024;
    for (i, p) in packets.iter().enumerate() {
        assert_eq!((number(&p["pts"])?, number(&p["dts"])?), (next, next));
        let duration = number(&p["duration"])?;
        assert!((1..=1024).contains(&duration));
        if i == 0 {
            assert_eq!(p["side_data_list"][0]["skip_samples"], 1024);
        }
        assert!(p["data_hash"]
            .as_str()
            .is_some_and(|s| s.starts_with("SHA256:") && s.len() == 71));
        next += duration;
    }
    assert_eq!(next, samples as i128);
    let pcm = checked(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))?;
    assert_eq!(pcm.len(), samples.div_ceil(1024) * 1024 * 4);
    Ok((j, pcm))
}

fn tone(pcm: &[u8], channel: usize, start: usize, hz: f64) -> f64 {
    let n = 1600;
    let (sin, cos) = (start..start + n).fold((0.0, 0.0), |(s, c), i| {
        let at = 4 * i + 2 * channel;
        let sample = f64::from(i16::from_le_bytes([pcm[at], pcm[at + 1]])) / 32768.0;
        let phase = std::f64::consts::TAU * hz * i as f64 / RATE as f64;
        (s + sample * phase.sin(), c + sample * phase.cos())
    });
    sin.hypot(cos) * 2.0 / n as f64
}

fn prove_crossfade(pcm: &[u8], middle: usize) {
    for ch in 0..2 {
        let reference_a = tone(pcm, ch, 7500, FREQ[0][ch]);
        let reference_b = tone(pcm, ch, 75000, FREQ[1][ch]);
        assert!(reference_a > 0.06 && reference_b > 0.06);
        for (hz, reference) in [(FREQ[0][ch], reference_a), (FREQ[1][ch], reference_b)] {
            let at_center = tone(pcm, ch, middle - 800, hz);
            assert!((0.40..0.60).contains(&(at_center / reference)));
        }
        assert!(tone(pcm, ch, 7500, FREQ[1][ch]) < 0.001);
        assert!(tone(pcm, ch, 75000, FREQ[0][ch]) < 0.001);
    }
}

fn keys() -> Vec<PublishedCurveKey> {
    KNOTS
        .into_iter()
        .map(|(at_permille, value)| PublishedCurveKey { at_permille, value })
        .collect()
}

fn mix(i: usize, n: usize) -> f64 {
    let t = i as f64 / n as f64;
    let j = if t < 0.333 {
        0
    } else if t < 0.667 {
        1
    } else {
        2
    };
    let (x0, y0) = KNOTS[j];
    let (x1, y1) = KNOTS[j + 1];
    let w = (t - f64::from(x0) / 1000.0) / (f64::from(x1 - x0) / 1000.0);
    (1.0 - w) * f64::from(y0) + w * f64::from(y1)
}

fn make_cut(
    tools: &MediaTools,
    sources: [&Path; 2],
    fps: usize,
    overlap: u64,
) -> Result<(Timeline, Timeline, u64)> {
    let mut before = Timeline::default();
    (before.base.width, before.base.height, before.base.fps) =
        (WIDTH as u32, HEIGHT as u32, fps as u32);
    let seam = before.append_video(tools.probe(sources[0])?)?;
    before.append_video(tools.probe(sources[1])?)?;
    before.trim_video(0, 250, 1500)?;
    before.trim_video(1, 500, 1750)?;
    let mut preset = TransitionPreset::keyframed_mix();
    assert_eq!(preset.published_value(MIX, FIELD), Some(0.5));
    assert_eq!(preset.version, PARAMETRIC_PRESET_VERSION);
    before.set_transition_graph(seam, overlap, preset.clone())?;
    preset.set_published_animation(MIX, FIELD, Some(keys()))?;
    assert_eq!(preset.version, ANIMATED_CONSTANT_PRESET_VERSION);
    let mut after = before.clone();
    after.set_transition_graph(seam, overlap, preset)?;
    assert_eq!(before.transitions, after.transitions);
    assert_eq!(before.video_spans(), after.video_spans());
    Ok((before, after, seam))
}

fn render(tools: &MediaTools, cut: &Timeline, path: &Path) -> Result<()> {
    let settings = ExportSettings {
        video_rate: VideoRate::Crf(0),
        audio_kbps: 192,
        ..ExportSettings::from_timeline(cut)
    };
    render_with_settings(tools, cut, path, &settings, |_| {})
}

#[test]
fn actual_published_mix_uses_one_scalar_for_every_code_and_preserves_aac_and_portable() -> Result<()>
{
    let tools = MediaTools::discover()?;
    let tmp = tempfile::tempdir()?;
    let mut original = vec![0; FRAME];
    for (fps, expected_lap) in [24, 60, 120].into_iter().zip([15, 37, 75]) {
        let case = tmp.path().join(format!("{fps}p"));
        fs::create_dir(&case)?;
        let a = case.join("Original A — α.mp4");
        let b = case.join("Original B — β.mp4");
        let sources = [&*a, &*b];
        let mut decoded = Vec::new();
        for (side, path) in sources.into_iter().enumerate() {
            make_source(&tools, path, fps, side)?;
            let raw = video(&tools, path, fps, 2 * fps, true)?;
            for (n, real) in raw.chunks_exact(FRAME).enumerate() {
                expected_source(side, n, &mut original);
                exact_codes(real, &original, format_args!("physical input {side}:{n}"))?;
            }
            decoded.push(raw);
        }
        let source_picture = |side: usize, n: usize| &decoded[side][n * FRAME..(n + 1) * FRAME];
        let originals = [fs::read(&a)?, fs::read(&b)?];
        let (before, after, seam) = make_cut(&tools, sources, fps, SEAM)?;
        let saved = case.join("Animé source project.kadrs");
        after.save(&saved)?;
        let saved_bytes = fs::read(&saved)?;
        assert_eq!(Timeline::load(&saved)?, after);
        let static_path = case.join("Static original .50.mp4");
        let curve_path = case.join("Active curve.mp4");
        render(&tools, &before, &static_path)?;
        render(&tools, &after, &curve_path)?;
        // Authored clocks from the explicit test cuts, not the renderer:
        // A visible 0..1250ms; B starts 625ms; total visible 1875ms.
        let q = |ms| (ms * fps + 500) / 1000;
        let (start, end, count) = (q(625), q(1250), q(1875));
        assert_eq!(end - start, expected_lap);
        let reference = video(&tools, &static_path, fps, count, false)?;
        let actual = video(&tools, &curve_path, fps, count, false)?;
        let (mut diff, mut exterior, mut ties) = (0, 0, 0);
        let mut anchor_y = [0; 5];
        for (n, (base, curved)) in reference
            .chunks_exact(FRAME)
            .zip(actual.chunks_exact(FRAME))
            .enumerate()
        {
            let ia = q(250) + n;
            if n < start || n >= end {
                let (side, ordinal) = if n < start {
                    (0, ia)
                } else {
                    (1, q(500) + n - start)
                };
                let expected = source_picture(side, ordinal);
                exact_codes(
                    curved,
                    expected,
                    format_args!("exterior active {fps}p ordinal {n}"),
                )?;
                exact_codes(
                    base,
                    expected,
                    format_args!("exterior old {fps}p ordinal {n}"),
                )?;
                exterior += curved.len();
                continue;
            }
            let k = n - start;
            let ib = q(500) + k;
            let (aa, bb) = (source_picture(0, ia), source_picture(1, ib));
            let weight = mix(k, expected_lap);
            if k == 0 {
                exact_codes(curved, aa, "zero endpoint is physical A")?;
            }
            if k == expected_lap - 1 {
                assert!(
                    weight < 1.0 && curved != bb,
                    "last physical sample isn't imaginary i=N/B"
                );
            }
            for (j, (&a, &b)) in aa.iter().zip(bb).enumerate() {
                let a = f64::from(a);
                let b = f64::from(b);
                for (obs, w) in [(base[j], 0.5), (curved[j], weight)] {
                    let want = (1.0 - w) * a + w * b;
                    let err = obs.abs_diff(want.round() as u8);
                    let tie = (want.fract() - 0.5).abs() <= 1e-10;
                    ensure!(err == 0 || (err == 1 && tie),
                        "{fps}p programme {n} seam {k}/{expected_lap} source A#{ia}/B#{ib} byte {j}: got {obs}, expected {want} weight {w}");
                    ties += usize::from(err > 0);
                }
                diff += usize::from(base[j] != curved[j]);
            }
            for (slot, landmark) in [
                0,
                (expected_lap + 1) / 3,
                expected_lap / 2,
                (2 * expected_lap + 1) / 3,
                expected_lap - 1,
            ]
            .into_iter()
            .enumerate()
            {
                if k == landmark {
                    anchor_y[slot] = curved[22 * WIDTH + 33];
                }
            }
        }
        assert!(diff > expected_lap * FRAME * 2 / 3);
        assert!(
            anchor_y[1] > anchor_y[2] && anchor_y[2] > anchor_y[3],
            "nonmonotonic knots: {anchor_y:?}"
        );
        let samples = count * RATE / fps;
        let packet_pcm = audio(&tools, &static_path, samples)?;
        assert_eq!(audio(&tools, &curve_path, samples)?, packet_pcm);
        prove_crossfade(&packet_pcm.1, (2 * start + expected_lap) * RATE / (2 * fps));

        for at in [0, 333, 500, 667, 1000] {
            let still =
                render_transition_curve_ab(&tools, &before, &after, seam, MIX, FIELD, at, &LIVE)?;
            let k = ((usize::from(at) * expected_lap + 500) / 1000).min(expected_lap - 1);
            assert_eq!((still.fps as usize, still.frame as usize), (fps, start + k));
            assert_eq!(
                (
                    still.width as usize,
                    still.height as usize,
                    still.before.len(),
                    still.after.len()
                ),
                (WIDTH, HEIGHT, 4 * Y, 4 * Y)
            );
            let deltas = still
                .before
                .chunks_exact(4)
                .zip(still.after.chunks_exact(4))
                .map(|(l, r)| usize::from(l[0].abs_diff(r[0])));
            if at == 500 {
                // This nonmonotone curve passes near the static .50 at the
                // physical midpoint. Do not demand a false visual difference
                // here just because the authored curve differs elsewhere.
                assert!(
                    deltas.sum::<usize>() <= 10 * Y,
                    "review did not return the near-static midpoint at {fps}p"
                );
            } else {
                assert!(
                    deltas.filter(|&d| d > 5).count() > 900,
                    "review pixel difference missing at {fps}p {at}‰"
                );
            }
        }

        if fps == 60 {
            let portable = case.join("Portable original name");
            assert_eq!(write_portable_copy(&after, &portable, &LIVE)?.assets, 2);
            let relocated = case.join("Перемещённая копия");
            fs::rename(portable, &relocated)?;
            let (hold_a, hold_b) = (case.join("held-a"), case.join("held-b"));
            fs::rename(&a, &hold_a)?;
            fs::rename(&b, &hold_b)?;
            assert!(!a.exists() && !b.exists());
            let reopened = Timeline::load(&verify_portable_copy(&relocated, &LIVE)?.project_file)?;
            let mut clone = reopened.clone();
            for (c, a) in clone.base.clips.iter_mut().zip(&after.base.clips) {
                c.media.path = a.media.path.clone();
            }
            assert_eq!(clone, after);
            let out = case.join("Portable exact render.mp4");
            render(&tools, &reopened, &out)?;
            assert_eq!(video(&tools, &out, fps, count, false)?, actual);
            assert_eq!(audio(&tools, &out, samples)?, packet_pcm);
            let same_bytes = fs::read(&out)? == fs::read(&curve_path)?;
            println!("Portable 60p: exact decoded picture + AAC packet SHA + PCM; complete repeat MP4 equal={same_bytes}");
            fs::rename(hold_a, &a)?;
            fs::rename(hold_b, &b)?;
        }
        let sealed = fs::read(&curve_path)?;
        assert!(render(&tools, &after, &curve_path).is_err());
        assert_eq!(fs::read(&curve_path)?, sealed);
        assert_eq!([fs::read(&a)?, fs::read(&b)?], originals);
        assert_eq!(fs::read(&saved)?, saved_bytes);
        println!("{fps}p N={expected_lap}: {count} exactly timed frames, {exterior} unchanged exterior codes, {} calculated seam codes ×2, {diff} changed codes, {ties} half-up boundary ties, scalar Y landmarks {anchor_y:?}, {samples} AAC logical pairs / {} decoded", expected_lap * FRAME, packet_pcm.1.len()/4);
    }
    Ok(())
}

#[test]
fn one_frame_mix_is_a_and_preview_refuses_unrelated_or_unsupported_edits() -> Result<()> {
    let tools = MediaTools::discover()?;
    let tmp = tempfile::tempdir()?;
    let a = tmp.path().join("A.mp4");
    let b = tmp.path().join("B.mp4");
    make_source(&tools, &a, 24, 0)?;
    make_source(&tools, &b, 24, 1)?;
    let (before, after, seam) = make_cut(&tools, [&a, &b], 24, 42)?;
    let st = tmp.path().join("static.mp4");
    let ca = tmp.path().join("curve.mp4");
    render(&tools, &before, &st)?;
    render(&tools, &after, &ca)?;
    let base = video(&tools, &st, 24, 59, false)?;
    let active = video(&tools, &ca, 24, 59, false)?;
    // q(1208ms)=29, q(1250ms)=30, q(2458ms)=59;
    // A#6+29 and B#12+1 are the observed adjoining source pictures.
    let mut authored = vec![0; FRAME];
    let (a_raw, b_raw) = (
        video(&tools, &a, 24, 48, true)?,
        video(&tools, &b, 24, 48, true)?,
    );
    let a35 = &a_raw[35 * FRAME..36 * FRAME];
    let b13 = &b_raw[13 * FRAME..14 * FRAME];
    expected_source(0, 35, &mut authored);
    exact_codes(a35, &authored, "source A35")?;
    exact_codes(
        &active[29 * FRAME..30 * FRAME],
        a35,
        "physical one-frame seam",
    )?;
    assert!(
        &base[29 * FRAME..30 * FRAME] != a35,
        "static 0.50 was not a mixture"
    );
    expected_source(1, 13, &mut authored);
    exact_codes(b13, &authored, "source B13")?;
    exact_codes(
        &active[30 * FRAME..31 * FRAME],
        b13,
        "first pure B follows single A seam",
    )?;
    assert_eq!(&active[..29 * FRAME], &base[..29 * FRAME]);
    assert_eq!(&active[30 * FRAME..], &base[30 * FRAME..]);
    assert_eq!(audio(&tools, &st, 118_000)?, audio(&tools, &ca, 118_000)?);

    let review = |candidate: &Timeline, node, field, at, cancel: &AtomicBool| {
        render_transition_curve_ab(&tools, &before, candidate, seam, node, field, at, cancel)
    };
    for at in [0, 1000] {
        assert_eq!(review(&after, MIX, FIELD, at, &LIVE)?.frame, 29);
    }
    let mut changed_audio = after.clone();
    changed_audio.base.clips[0].volume = 0.5;
    let mut changed_base_value = after.clone();
    let mut alternate = after.transition_graph(seam).unwrap().clone();
    alternate.set_published_value(MIX, FIELD, 0.47)?;
    changed_base_value.set_transition_graph(seam, 42, alternate)?;
    for invalid in [&before, &changed_audio, &changed_base_value] {
        assert!(review(invalid, MIX, FIELD, 500, &LIVE).is_err());
    }
    assert!(review(&after, MIX, FIELD, 1001, &LIVE).is_err());
    assert!(review(&after, NodeId(4), FIELD, 500, &LIVE).is_err());
    assert!(review(&after, MIX, PublishedField::RevealFeather, 500, &LIVE).is_err());
    assert!(review(&after, MIX, FIELD, 500, &AtomicBool::new(true)).is_err());

    let saved = tmp.path().join("v5 constant.ktransition");
    let preset = after.transition_graph(seam).unwrap();
    preset.save_new(&saved)?;
    let wire = fs::read(&saved)?;
    assert_eq!(TransitionPreset::load(&saved)?, *preset);
    assert!(preset.save_new(&saved).is_err());
    assert_eq!(fs::read(&saved)?, wire);
    let v: Value = serde_json::from_slice(&wire)?;
    let malformed = tmp.path().join("malformed.ktransition");
    for (pointer, value) in [
        ("/version", json!(3)),
        ("/version", json!(4)),
        ("/animation/keys/0/value", json!(0.01)),
        ("/animation/keys/3/value", json!(0.99)),
        ("/animation/node", json!(4)),
        ("/animation/field", json!("reveal_feather")),
    ] {
        let mut invalid = v.clone();
        *invalid.pointer_mut(pointer).context("v5 wire test field")? = value;
        let serialized = serde_json::to_vec(&invalid)?;
        fs::write(&malformed, &serialized)?;
        assert!(TransitionPreset::load(&malformed).is_err(), "{pointer}");
        assert_eq!(fs::read(&malformed)?, serialized);
    }
    let mut reversed = preset.clone();
    for node in &mut reversed.graph.nodes {
        if let GraphNodeKind::Crossfade { a, b, .. } = &mut node.kind {
            std::mem::swap(a, b);
        }
    }
    let mut reject_swap = before.clone();
    assert!(reject_swap
        .set_transition_graph(seam, 42, reversed)
        .is_err());
    assert_eq!(reject_swap, before);
    let mut clear = preset.clone();
    clear.set_published_animation(MIX, FIELD, None)?;
    assert_eq!(clear, *before.transition_graph(seam).unwrap());
    println!("24p N=1: real seam #29 clean A#35 -> next B#13, AAC unchanged; one-curve scope, cancel, wire, wrong A/B and clear enforced");
    Ok(())
}
