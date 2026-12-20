//! Independent physical oracle for the composition of two existing effects.
//! Synthetic paths/velocities are authored against the same physical raster,
//! not a claim about a new tracker. The incumbent test is separately runnable.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    catalog_assets::sha256_hex,
    compose::{render, render_with_settings},
    export_settings::{ExportSettings, VideoRate},
    foundation::graph::{
        NodeId, PublishedCurveKey, PublishedField, PublishedParameter, TransitionPreset,
        WeightCombineOp,
    },
    impact_preview::{render_motion_transition_ab, render_transition_curve_ab, ImpactAbFrame},
    media::MediaTools,
    motion_dna::MotionSourceClock,
    motion_transition::{review_pair, MotionTransition, MotionTransitionSide, SourceStamp},
    timeline::Timeline,
    track_locks::Lane,
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const W: usize = 160;
const H: usize = 90;
const Y: usize = W * H;
const YUV: usize = Y * 3 / 2;
const MIX: NodeId = NodeId(3);
const FIELD: PublishedField = PublishedField::ConstantValue;
const OVERLAP_MS: u64 = 750;
const TRIMS: [(u64, u64); 2] = [(250, 1500), (500, 1750)];
const V: [[i32; 2]; 2] = [[24, -12], [-24, 24]];
const PHASE: [f32; 2] = [1.0 / 32.0, -1.0 / 32.0];
const STRENGTH: f32 = 0.875;
const KNOTS: [(u16, f32); 4] = [(0, 0.0), (300, 0.8125), (675, 0.1875), (1000, 1.0)];
const EDITED: [(u16, f32); 4] = [(0, 0.0), (300, 0.3125), (675, 0.6875), (1000, 1.0)];
const TONES: [[u32; 2]; 2] = [[420, 620], [780, 1020]];
const GAINS: [[f32; 2]; 2] = [[0.13, 0.08], [0.07, 0.17]];
static LIVE: AtomicBool = AtomicBool::new(false);

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut c = Command::new(tools.ffmpeg());
    c.args([
        "-nostdin",
        "-v",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    c
}

fn output(c: &mut Command) -> Result<Vec<u8>> {
    let out = c.output().with_context(|| format!("launch {c:?}"))?;
    ensure!(
        out.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn probe(tools: &MediaTools, p: &Path, args: &[&str]) -> Result<Value> {
    let sibling = tools.ffmpeg().with_file_name("ffprobe");
    let bin = if sibling.is_file() {
        sibling.as_path()
    } else {
        Path::new("ffprobe")
    };
    Ok(serde_json::from_slice(&output(
        Command::new(bin)
            .args(["-v", "error", "-of", "json"])
            .args(args)
            .arg(p),
    )?)?)
}

fn rail(side: usize, n: usize, bit: usize, lower: bool) -> bool {
    let high = match bit {
        0 => true,
        1 => false,
        2 => side == 1,
        3..=10 => (n >> (bit - 3)) & 1 != 0,
        _ => (n >> (bit - 11)) & 1 == 0,
    };
    high ^ lower
}

fn authored_frame(side: usize, n: usize, fps: usize, buf: &mut [u8]) {
    let delta = V[side].map(|v| (v * n as i32).div_euclid(fps as i32));
    let marker = [[37, 51], [126, 28]][side];
    for (i, code) in buf[..Y].iter_mut().enumerate() {
        let (x, y) = (i % W, i / W);
        let xx = x as i32 - delta[0];
        let yy = y as i32 - delta[1];
        let tile = ((xx.div_euclid(5) * 7 + yy.div_euclid(6) * 11).rem_euclid(27)) as u8;
        let spot = (xx - marker[0]).abs() <= 5 && (yy - marker[1]).abs() <= 5;
        let mut v = [43, 149][side] + tile + (n % 11) as u8 + 30 * u8::from(spot);
        if (12..12 + 19 * 7).contains(&x) && ((4..10).contains(&y) || (H - 10..H - 4).contains(&y))
        {
            v = if rail(side, n, (x - 12) / 7, y > H / 2) {
                221
            } else {
                23
            };
        }
        *code = v;
    }
    let uv: [u8; 2] = if side == 0 {
        [85 + (n % 17) as u8, 151 + (n % 11) as u8]
    } else {
        [154 - (n % 13) as u8, 91 + (n % 19) as u8]
    };
    buf[Y..Y + Y / 4].fill(uv[0]);
    buf[Y + Y / 4..].fill(uv[1]);
}

fn make_original(tools: &MediaTools, path: &Path, side: usize, fps: usize) -> Result<()> {
    let [l, r] = TONES[side];
    let [gl, gr] = GAINS[side];
    let stereo = format!("aevalsrc={gl}*sin(2*PI*{l}*t)|{gr}*sin(2*PI*{r}*t):s=48000:d=2:c=stereo");
    let mut child = ffmpeg(tools).args([
        "-f", "rawvideo", "-pix_fmt", "yuv420p", "-video_size", &format!("{W}x{H}"),
        "-framerate", &fps.to_string(), "-i", "pipe:0", "-f", "lavfi", "-i", &stereo,
        "-map", "0:v:0", "-map", "1:a:0", "-vf",
        "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
        "-c:v", "libx264", "-qp", "0", "-preset", "ultrafast", "-threads:v", "1", "-bf", "0",
        "-video_track_timescale", "120000", "-movflags", "+write_colr", "-c:a", "pcm_s16le",
    ]).arg(path).stdin(Stdio::piped()).stderr(Stdio::piped()).stdout(Stdio::null()).spawn()?;
    let write = (|| -> Result<()> {
        let mut input = child.stdin.take().context("encoder stdin")?;
        let mut buf = vec![0; YUV];
        for n in 0..2 * fps {
            authored_frame(side, n, fps, &mut buf);
            input.write_all(&buf)?;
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

fn integer(v: &Value) -> Result<i128> {
    if let Some(n) = v.as_i64() {
        Ok(i128::from(n))
    } else {
        Ok(v.as_str()
            .context("missing physical integer clock field")?
            .parse()?)
    }
}

fn pixels(
    tools: &MediaTools,
    p: &Path,
    fps: usize,
    count: usize,
    is_original: bool,
) -> Result<Vec<u8>> {
    let timing = probe(tools, p, &[
        "-select_streams", "v:0", "-show_streams", "-show_frames", "-show_packets", "-show_entries",
        "stream=codec_name,pix_fmt,width,height,nb_frames,duration_ts,time_base,sample_aspect_ratio,color_range,color_space,color_transfer,color_primaries:frame=pts,best_effort_timestamp:packet=pts",
    ])?;
    let stream = &timing["streams"][0];
    assert_eq!(stream["codec_name"], "h264");
    assert_eq!(stream["pix_fmt"], "yuv420p");
    assert_eq!(
        (integer(&stream["width"])?, integer(&stream["height"])?),
        (W as i128, H as i128)
    );
    let (a, b) = stream["time_base"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("rational video clock")?;
    let (a, b): (i128, i128) = (a.parse()?, b.parse()?);
    assert!(a > 0 && b > 0);
    if is_original {
        assert_eq!((a, b), (1, 120000));
        for (f, v) in [
            ("sample_aspect_ratio", "1:1"),
            ("color_range", "tv"),
            ("color_space", "bt709"),
            ("color_transfer", "bt709"),
            ("color_primaries", "bt709"),
        ] {
            assert_eq!(stream[f], v);
        }
    }
    assert_eq!(integer(&stream["nb_frames"])?, count as i128);
    assert_eq!(
        integer(&stream["duration_ts"])? * a * fps as i128,
        count as i128 * b
    );
    let (mut pts, mut packet_pts) = (Vec::new(), Vec::new());
    // FFprobe puts both in a single array when asked for frames and packets.
    for row in timing["packets_and_frames"]
        .as_array()
        .context("video packets and frames")?
    {
        match row["type"].as_str() {
            Some("frame") => {
                let p = integer(&row["pts"])?;
                assert_eq!(p, integer(&row["best_effort_timestamp"])?);
                pts.push(p);
            }
            Some("packet") => packet_pts.push(integer(&row["pts"])?),
            _ => anyhow::bail!("unknown ffprobe record"),
        }
    }
    packet_pts.sort_unstable();
    assert_eq!(pts.len(), count);
    assert_eq!(pts, packet_pts);
    for (n, p) in pts.into_iter().enumerate() {
        assert_eq!(p * a * fps as i128, n as i128 * b);
    }
    let raw = output(ffmpeg(tools).arg("-i").arg(p).args([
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
    assert_eq!(raw.len(), count * YUV);
    Ok(raw)
}

#[derive(PartialEq, Eq)]
struct Audio {
    packets: Value,
    pcm: Vec<u8>,
}

fn sound(tools: &MediaTools, p: &Path, pairs: usize) -> Result<Audio> {
    let packets=probe(tools,p,&[
        "-select_streams","a:0","-show_streams","-show_packets","-show_data_hash","sha256","-show_entries",
        "stream=codec_name,time_base,channels,sample_rate,duration_ts:packet=pts,dts,duration,size,data_hash,side_data_list",
    ])?;
    let v = &packets["streams"][0];
    assert_eq!(v["codec_name"], "aac");
    assert_eq!(v["time_base"], "1/48000");
    assert_eq!(integer(&v["channels"])?, 2);
    assert_eq!(integer(&v["sample_rate"])?, 48000);
    assert_eq!(integer(&v["duration_ts"])?, pairs as i128);
    let mut next = -1024;
    for (i, row) in packets["packets"]
        .as_array()
        .context("AAC packets")?
        .iter()
        .enumerate()
    {
        assert_eq!((integer(&row["pts"])?, integer(&row["dts"])?), (next, next));
        let step = integer(&row["duration"])?;
        assert!((1..=1024).contains(&step));
        assert!(row["data_hash"]
            .as_str()
            .is_some_and(|s| s.starts_with("SHA256:") && s.len() == 71));
        if i == 0 {
            assert_eq!(row["side_data_list"][0]["skip_samples"], 1024);
        }
        next += step;
    }
    assert_eq!(next, pairs as i128);
    let pcm = output(ffmpeg(tools).arg("-i").arg(p).args([
        "-map",
        "0:a:0",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))?;
    assert_eq!(pcm.len(), pairs.div_ceil(1024) * 1024 * 4);
    Ok(Audio { packets, pcm })
}

fn amplitude(pcm: &[u8], ch: usize, freq: u32, at: usize) -> f64 {
    let n = 2400;
    let (s, c) = (at..at + n).fold((0., 0.), |(s, c), n| {
        let i = n * 4 + ch * 2;
        let v = f64::from(i16::from_le_bytes([pcm[i], pcm[i + 1]])) / 32768.;
        let (sin, cos) = (std::f64::consts::TAU * f64::from(freq) * n as f64 / 48000.).sin_cos();
        (s + sin * v, c + cos * v)
    });
    2. * s.hypot(c) / n as f64
}

fn expected_audio(pcm: &[u8]) {
    for ch in 0..2 {
        let a = amplitude(pcm, ch, TONES[0][ch], 7200);
        let b = amplitude(pcm, ch, TONES[1][ch], 72000);
        assert!((a - f64::from(GAINS[0][ch])).abs() < 0.015);
        assert!((b - f64::from(GAINS[1][ch])).abs() < 0.015);
        assert!(amplitude(pcm, ch, TONES[1][ch], 7200) < 0.002);
        assert!(amplitude(pcm, ch, TONES[0][ch], 72000) < 0.002);
        assert!((0.42..0.58).contains(&(amplitude(pcm, ch, TONES[0][ch], 40800) / a)));
        assert!((0.42..0.58).contains(&(amplitude(pcm, ch, TONES[1][ch], 40800) / b)));
    }
}

fn curve(mut preset: TransitionPreset, k: &[(u16, f32)]) -> Result<TransitionPreset> {
    preset.set_published_animation(
        MIX,
        FIELD,
        Some(
            k.iter()
                .map(|&(at_permille, value)| PublishedCurveKey { at_permille, value })
                .collect(),
        ),
    )?;
    Ok(preset)
}

fn weight(k: usize, n: usize) -> f64 {
    let at = k * 1000;
    for pair in KNOTS.windows(2) {
        let [(t0, y0), (t1, y1)] = [pair[0], pair[1]];
        let (lo, hi) = (usize::from(t0) * n, usize::from(t1) * n);
        if at <= hi {
            return f64::from(y0)
                + (f64::from(y1) - f64::from(y0)) * (at - lo) as f64 / (hi - lo) as f64;
        }
    }
    panic!("past the virtual endpoint")
}

fn nearest(pos: usize, delta: f64, bound: usize) -> usize {
    ((pos as f64 - delta + 0.5).floor() as isize).clamp(0, bound as isize - 1) as usize
}

fn translation(k: usize, n: usize) -> [f64; 2] {
    let p = k as f64 / n as f64;
    let gate = 16. * p.powi(2) * (1. - p).powi(2);
    // Both originals fill the 160×90 canvas. Use their *authored physical
    // px/s*, not the application's normalized pose/compiled expression.
    let offset = [
        f64::from(PHASE[0]) * W as f64,
        f64::from(PHASE[1]) * H as f64,
    ];
    std::array::from_fn(|i| {
        f64::from(STRENGTH)
            * 0.5
            * gate
            * (offset[i] + 0.75 * (p - 0.5) * f64::from(V[1][i] - V[0][i]))
    })
}

struct Fixture {
    originals: [PathBuf; 2],
    input: [Vec<u8>; 2],
    base: Timeline,
    mix: Timeline,
    twin: Timeline,
    motion: MotionTransition,
    seam: u64,
    fps: usize,
}

impl Fixture {
    fn new(tools: &MediaTools, dir: &Path, fps: usize) -> Result<Self> {
        let originals = [dir.join("Исходник A.mov"), dir.join("Исходник B.mov")];
        let mut input = [Vec::new(), Vec::new()];
        let mut base = Timeline::default();
        (base.base.width, base.base.height, base.base.fps) = (W as u32, H as u32, fps as u32);
        for (side, path) in originals.iter().enumerate() {
            make_original(tools, path, side, fps)?;
            input[side] = pixels(tools, path, fps, 2 * fps, true)?;
            let mut independent = vec![0; YUV];
            for (n, physical) in input[side].chunks_exact(YUV).enumerate() {
                authored_frame(side, n, fps, &mut independent);
                assert!(
                    physical == independent,
                    "physical original {side}#{n} differs from independently authored sample codes"
                );
            }
            base.append_video(tools.probe(path)?)?;
            base.trim_video(side, TRIMS[side].0, TRIMS[side].1)?;
        }
        let seam = base.base.clips[0].id;
        let evidence = |side: usize| -> Result<MotionTransitionSide> {
            let c = &base.base.clips[side];
            let seek = if side == 0 { 750 } else { 500 };
            // Physically decoded source has verified zero origin at 120000
            // ticks/s. All three native rates have exact 12Hz observations.
            let observed = MotionSourceClock {
                time_base_num: 1,
                time_base_den: 120000,
                first_pts: 0,
                ticks: (0u64..9).map(|i| 10000 * i).collect(),
            };
            assert_eq!(seek * fps as u64 % 1000, 0);
            let stamp = SourceStamp::read(&c.media.path)?;
            Ok(MotionTransitionSide {
                clip_id: c.id,
                in_ms: c.in_ms,
                out_ms: c.out_ms,
                seek_ms: seek,
                window_ms: OVERLAP_MS,
                fit_width: 320,
                fit_height: 180,
                vx: V[side][0] as f32 / W as f32,
                vy: V[side][1] as f32 / H as f32,
                confidence: 0.88,
                residual: 0.002,
                observed,
                stamp,
            })
        };
        let motion = MotionTransition {
            fps: fps as u32,
            overlap_ms: OVERLAP_MS,
            a: evidence(0)?,
            b: evidence(1)?,
            strength: STRENGTH,
            phase_x: PHASE[0],
            phase_y: PHASE[1],
        };
        let mut mix = base.clone();
        mix.set_transition_graph(
            seam,
            OVERLAP_MS,
            curve(TransitionPreset::keyframed_mix(), &KNOTS)?,
        )?;
        let mut twin = base.clone();
        twin.set_transition_graph(seam, OVERLAP_MS, TransitionPreset::twin_drift())?;
        twin.set_motion_transition(seam, Some(motion.clone()))?;
        assert_eq!(mix.video_spans(), twin.video_spans());
        assert_eq!(mix.transitions, twin.transitions);
        Ok(Self {
            originals,
            input,
            base,
            mix,
            twin,
            motion,
            seam,
            fps,
        })
    }
    fn extent(&self) -> [usize; 3] {
        [self.fps / 2, self.fps * 5 / 4, self.fps * 7 / 4]
    }
    fn picture(&self, side: usize, n: usize) -> &[u8] {
        &self.input[side][n * YUV..(n + 1) * YUV]
    }
}

fn assert_rail(pic: &[u8], side: usize, ordinal: usize) {
    for (lower, y) in [(false, 6), (true, H - 7)] {
        for bit in 0..19 {
            let v = pic[y * W + 15 + 7 * bit];
            assert!(
                if rail(side, ordinal, bit, lower) {
                    v >= 180
                } else {
                    v <= 65
                },
                "rail {side}#{ordinal} bit {bit}, lower {lower}, Y{v}"
            );
        }
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Mix,
    Twin,
    Combined,
}

fn picture_oracle(f: &Fixture, mode: Mode, video: &[u8]) -> Result<usize> {
    let [start, end, count] = f.extent();
    let mut moved = 0;
    let mut extrema = [0u8; 2];
    let lap = end - start;
    assert_eq!(video.len(), count * YUV);
    for (n, actual) in video.chunks_exact(YUV).enumerate() {
        let ia = f.fps / 4 + n;
        if n < start || n >= end {
            let (side, ordinal) = if n < start {
                (0, ia)
            } else {
                (1, f.fps / 2 + n - start)
            };
            ensure!(
                actual == f.picture(side, ordinal),
                "unchanged exterior {side}#{ordinal} at Program {n}"
            );
            assert_rail(actual, side, ordinal);
            continue;
        }
        let k = n - start;
        let ib = f.fps / 2 + k;
        let (a, b) = (f.picture(0, ia), f.picture(1, ib));
        let p = k as f64 / lap as f64;
        let alpha = if matches!(mode, Mode::Twin) {
            p * p * (3. - 2. * p)
        } else {
            weight(k, lap)
        };
        let [dx, dy] = if matches!(mode, Mode::Mix) {
            [0., 0.]
        } else {
            translation(k, lap)
        };
        if k == 0 {
            assert!(
                actual == a,
                "frame S is *physical* A, not an earlier or blended picture"
            );
        }
        if k == lap - 1 {
            assert!(alpha < 1.0, "B is reached only at the exclusive end");
            // Legacy smoothstep can already round all code values to B
            // (at k=44/45, the delta is below 0.5 even over 255 codes).
            // The authored nonlinear tail is sufficiently steep to see.
            if !matches!(mode, Mode::Twin) {
                assert!(actual != b, "the nonlinear last visible frame became B");
            }
        }
        for (i, &obs) in actual.iter().enumerate() {
            let (left, right) = if i < Y {
                let (x, y) = (i % W, i / W);
                (
                    a[nearest(y, dy, H) * W + nearest(x, dx, W)],
                    b[nearest(y, -dy, H) * W + nearest(x, -dx, W)],
                )
            } else {
                // U/V planes are each authored flat within a picture: any
                // translation preserves their input code even through 4:4:4.
                (a[i], b[i])
            };
            let mix = |a: u8, b: u8| f64::from(a) + (f64::from(b) - f64::from(a)) * alpha;
            let want = mix(left, right);
            let err = obs.abs_diff(want.round() as u8);
            ensure!(err==0 || (err<=1 && (want.fract()-0.5).abs()<1e-8),
                "{}fps P{n}, S+{k}/{lap}, A#{ia}/B#{ib}, xy-shift ({dx},{dy}), B weight {alpha}, byte {i}, expected {want} got {obs}",f.fps);
            moved += usize::from(i < Y && obs.abs_diff(mix(a[i], b[i]).round() as u8) > 1);
        }
        if k == (3 * lap + 5) / 10 {
            extrema[0] = actual[50 * W + 74];
        }
        if k == (675 * lap + 500) / 1000 {
            extrema[1] = actual[50 * W + 74];
        }
    }
    if matches!(mode, Mode::Mix | Mode::Combined) {
        assert!(
            extrema[0] > extrema[1] + 35,
            "nonlinear peak-to-valley Mix missing: {extrema:?}"
        );
    }
    if matches!(mode, Mode::Mix) {
        assert_eq!(moved, 0);
    } else {
        assert!(moved > Y, "opposite real displacement is absent ({moved})");
    }
    Ok(moved)
}

fn export(tools: &MediaTools, t: &Timeline, p: &Path) -> Result<()> {
    let settings = ExportSettings {
        video_rate: VideoRate::Crf(0),
        ..ExportSettings::from_timeline(t)
    };
    render_with_settings(tools, t, p, &settings, |_| {})
}

fn read_render(
    tools: &MediaTools,
    f: &Fixture,
    cut: &Timeline,
    p: &Path,
    label: &str,
    mode: Mode,
) -> Result<(Vec<u8>, Audio)> {
    export(tools, cut, p)?;
    let count = f.extent()[2];
    let raw = pixels(tools, p, f.fps, count, false)?;
    let shifted = picture_oracle(f, mode, &raw)?;
    let audio = sound(tools, p, count * 48000 / f.fps)?;
    expected_audio(&audio.pcm);
    println!("TWINMIX {label} {}fps {count}frames mp4={} yuv={} pcm={} aac={} effective_shift_pixels={shifted}",
        f.fps,sha256_hex(&fs::read(p)?),sha256_hex(&raw),sha256_hex(&audio.pcm),sha256_hex(&serde_json::to_vec(&audio.packets)?));
    Ok((raw, audio))
}

#[test]
fn legacy_plain_mix_and_static_twin_have_independent_physical_receipts() -> Result<()> {
    let tools = MediaTools::discover()?;
    for fps in [24, 60, 120] {
        let d = tempfile::tempdir()?;
        let f = Fixture::new(&tools, d.path(), fps)?;
        let (mix, ma) = read_render(
            &tools,
            &f,
            &f.mix,
            &d.path().join("mix.mp4"),
            "legacy-mix",
            Mode::Mix,
        )?;
        let (twin, ta) = read_render(
            &tools,
            &f,
            &f.twin,
            &d.path().join("twin.mp4"),
            "legacy-twin",
            Mode::Twin,
        )?;
        assert!(mix != twin);
        assert!(
            ma == ta,
            "same exact AAC packets, 48 kHz times and PCM on both old routes"
        );
    }
    Ok(())
}

fn version(p: &Path) -> Result<Value> {
    Ok(serde_json::from_slice::<Value>(&fs::read(p)?)?["version"].clone())
}

fn proof_frame(p: &ImpactAbFrame, n: usize, fps: usize, min_large_delta: usize) {
    assert_eq!(
        (p.width, p.height, p.fps, p.frame),
        (W as u32, H as u32, fps as u32, n as u64)
    );
    assert_eq!((p.before.len(), p.after.len()), (Y * 4, Y * 4));
    let diff = p
        .before
        .chunks_exact(4)
        .zip(p.after.chunks_exact(4))
        .filter(|(l, r)| l[..3].iter().zip(&r[..3]).any(|(l, r)| l.abs_diff(*r) > 8))
        .count();
    assert!(
        diff > min_large_delta,
        "real review has only {diff} visibly changed pixels"
    );
}

fn side_effects_and_reviews(
    tools: &MediaTools,
    f: &Fixture,
    root: &Path,
    both: &Timeline,
    original_mix_mp4: &Path,
) -> Result<()> {
    let (s, fps) = (f.seam, f.fps);
    let [start, end, _] = f.extent();
    let mix_saved = root.join("old v53.kadrs");
    let twin_saved = root.join("old v28.kadrs");
    let combined = root.join("new v64.kadrs");
    f.mix.save(&mix_saved)?;
    f.twin.save(&twin_saved)?;
    both.save(&combined)?;
    assert_eq!(version(&mix_saved)?, 53);
    assert_eq!(version(&twin_saved)?, 28);
    assert_eq!(version(&combined)?, 64);
    assert_eq!(&Timeline::load(&combined)?, both);
    let combined_bytes = fs::read(&combined)?;
    let forged = root.join("prior version cannot contain same-seam pair.kadrs");
    let mut wire: Value = serde_json::from_slice(&combined_bytes)?;
    wire["version"] = 53.into();
    fs::write(&forged, serde_json::to_vec(&wire)?)?;
    assert!(Timeline::load(&forged).is_err());
    let standalone = root.join("authored mix only.ktransition");
    let installed = both.transition_graph(s).context("saved graph")?;
    installed.save_new(&standalone)?;
    let preset_bytes = fs::read(&standalone)?;
    let payload: Value = serde_json::from_slice(&preset_bytes)?;
    assert_eq!(payload["version"], 5);
    assert!(!String::from_utf8(preset_bytes)?.contains("stamp"));
    assert_eq!(&TransitionPreset::load(&standalone)?, installed);

    let clear = root.join("removed only drift.kadrs");
    let mut clear_drift = both.clone();
    clear_drift.set_motion_transition(s, None)?;
    clear_drift.save(&clear)?;
    assert_eq!(fs::read(&clear)?, fs::read(&mix_saved)?);
    let mut clear_curve = both.clone();
    let mut static_mix = installed.clone();
    static_mix.set_published_animation(MIX, FIELD, None)?;
    clear_curve.set_transition_graph(s, OVERLAP_MS, static_mix.clone())?;
    assert_eq!(clear_curve.motion_transition(s), Some(&f.motion));
    clear_curve.save(&clear)?;
    assert_eq!(version(&clear)?, 31);
    assert_eq!(Timeline::load(&clear)?, clear_curve);

    let mut edited = both.clone();
    let preset = curve(installed.clone(), &EDITED)?;
    edited.set_transition_graph(s, OVERLAP_MS, preset.clone())?;
    assert_eq!(edited.motion_transition(s), Some(&f.motion));
    assert_eq!(edited.video_spans(), both.video_spans());
    assert_eq!(edited.transitions, both.transitions);
    assert_eq!(edited.base, both.base);
    assert_eq!(edited.audio, both.audio);
    let reviewed = render_motion_transition_ab(tools, &f.mix, both, s, &LIVE)?;
    proof_frame(&reviewed, start + (end - start + 2) / 4, fps, 20);
    let reviewed = render_transition_curve_ab(tools, both, &edited, s, MIX, FIELD, 300, &LIVE)?;
    proof_frame(
        &reviewed,
        start + (300 * (end - start) + 500) / 1000,
        fps,
        Y / 2,
    );
    assert_eq!(
        fs::read(&combined)?,
        combined_bytes,
        "review did not write the saved v64 project"
    );

    let mut rejected = both.clone();
    assert!(rejected
        .set_transition_graph(s, 625, preset.clone())
        .is_err());
    assert_eq!(&rejected, both);
    // The prospective second pair has two more ordinary independent clips,
    // exact handles and valid source evidence. It is the v64 one-pair limit
    // (not a broken side, overlap or graph) that rejects the installation.
    let mut two_pairs = both.clone();
    let mut ids = [0; 2];
    for (i, id) in ids.iter_mut().enumerate() {
        *id = two_pairs.append_video(f.base.base.clips[i].media.clone())?;
        two_pairs.trim_video(2 + i, TRIMS[i].0, TRIMS[i].1)?;
    }
    two_pairs.set_transition_graph(ids[0], OVERLAP_MS, installed.clone())?;
    let mut second = f.motion.clone();
    second.a.clip_id = ids[0];
    second.b.clip_id = ids[1];
    assert!(second.matches_timeline(&two_pairs, ids[0]));
    assert!(second.sources_match(&review_pair(&two_pairs, ids[0])?));
    let no_second = two_pairs.clone();
    assert!(two_pairs
        .set_motion_transition(ids[0], Some(second))
        .is_err());
    assert_eq!(two_pairs, no_second);
    let mut feather = TransitionPreset::sweep();
    feather.publish_parameter(PublishedParameter {
        node: NodeId(5),
        field: PublishedField::RevealFeather,
        label: "Feather".into(),
    })?;
    feather.set_published_animation(
        NodeId(5),
        PublishedField::RevealFeather,
        Some(vec![
            PublishedCurveKey {
                at_permille: 0,
                value: 0.03,
            },
            PublishedCurveKey {
                at_permille: 1000,
                value: 0.2,
            },
        ]),
    )?;
    for invalid in [
        feather,
        TransitionPreset::weight_combine(WeightCombineOp::Min),
    ] {
        assert!(rejected
            .set_transition_graph(s, OVERLAP_MS, invalid)
            .is_err());
        assert_eq!(&rejected, both);
    }
    let mut wrong = edited.clone();
    wrong.base.clips[0].volume = 0.8;
    assert!(render_transition_curve_ab(tools, both, &wrong, s, MIX, FIELD, 300, &LIVE).is_err());
    assert!(render_transition_curve_ab(
        tools,
        both,
        &edited,
        s,
        NodeId(5),
        PublishedField::RevealFeather,
        300,
        &LIVE
    )
    .is_err());
    assert!(render_transition_curve_ab(
        tools,
        both,
        &edited,
        s,
        MIX,
        FIELD,
        300,
        &AtomicBool::new(true)
    )
    .is_err());
    assert!(render_motion_transition_ab(tools, &f.mix, both, s, &AtomicBool::new(true)).is_err());
    let mut locked = both.clone();
    locked.set_edit_lock(Lane::V1, true)?;
    let locked_baseline = locked.clone();
    assert!(locked.set_motion_transition(s, None).is_err());
    assert!(locked
        .set_transition_graph(s, OVERLAP_MS, preset.clone())
        .is_err());
    assert_eq!(locked, locked_baseline);

    // Change only a known sampled container padding region; media pictures
    // and audio remain the originals, but current evidence is no longer it.
    let mut file = fs::OpenOptions::new().append(true).open(&f.originals[1])?;
    file.write_all(b"\0\0\0\x10freeCHANGED!")?;
    file.sync_all()?;
    drop(file);
    assert!(!f.motion.sources_match(&review_pair(both, s)?));
    assert!(rejected
        .set_transition_graph(s, OVERLAP_MS, preset)
        .is_err());
    assert_eq!(&rejected, both);
    let mut stale_attempt = f.mix.clone();
    assert!(stale_attempt
        .set_motion_transition(s, Some(f.motion.clone()))
        .is_err());
    assert_eq!(stale_attempt, f.mix);
    assert!(render_motion_transition_ab(tools, &f.mix, both, s, &LIVE).is_err());
    assert!(render_transition_curve_ab(tools, both, &edited, s, MIX, FIELD, 300, &LIVE).is_err());
    assert_eq!(
        &Timeline::load(&combined)?,
        both,
        "a stale but valid v64 remains readable"
    );
    let stale = root.join("fallback identical to Mix.mp4");
    export(tools, both, &stale)?;
    assert_eq!(fs::read(&stale)?, fs::read(original_mix_mp4)?);
    assert_eq!(fs::read(&combined)?, combined_bytes);
    Ok(())
}

#[test]
fn real_twin_and_nonlinear_mix_are_independent_reviewed_edits_at_24_60_120() -> Result<()> {
    let tools = MediaTools::discover()?;
    for fps in [24, 60, 120] {
        let d = tempfile::tempdir()?;
        let root = d.path();
        let f = Fixture::new(&tools, root, fps)?;
        let saved_mix = root.join("existing direct Mix.kadrs");
        f.mix.save(&saved_mix)?;
        let mut both = Timeline::load(&saved_mix)?;
        // Existing saved curve → existing explicit motion Apply.
        both.set_motion_transition(f.seam, Some(f.motion.clone()))?;
        assert_eq!(
            both.transition_graph(f.seam),
            f.mix.transition_graph(f.seam)
        );
        let mut from_static = f.base.clone();
        let p = TransitionPreset::keyframed_mix();
        from_static.set_transition_graph(f.seam, OVERLAP_MS, p.clone())?;
        from_static.set_motion_transition(f.seam, Some(f.motion.clone()))?;
        // Existing measured motion on the same saved direct graph → edit curve.
        from_static.set_transition_graph(f.seam, OVERLAP_MS, curve(p, &KNOTS)?)?;
        assert_eq!(from_static, both);
        let mix_path = root.join("mix.mp4");
        let (mix, ma) = read_render(&tools, &f, &f.mix, &mix_path, "paired-mix", Mode::Mix)?;
        let (twin, ta) = read_render(
            &tools,
            &f,
            &f.twin,
            &root.join("twin.mp4"),
            "paired-twin",
            Mode::Twin,
        )?;
        let (combo, ca) = read_render(
            &tools,
            &f,
            &both,
            &root.join("both.mp4"),
            "combined",
            Mode::Combined,
        )?;
        assert!(combo != mix && combo != twin);
        assert!(
            ma == ta && ta == ca,
            "real audiovisual timing and crossfade tracks are not edited"
        );

        let stock = root.join("combined-default.mp4");
        render(&tools, &both, &stock, |_| {})?;
        let [start, end, count] = f.extent();
        let stock_yuv = pixels(&tools, &stock, fps, count, false)?;
        for (n, side, src) in [
            (start, 0, fps / 4 + start),
            (end, 1, fps / 2 + end - start),
            (count - 1, 1, fps / 2 + count - 1 - start),
        ] {
            assert_rail(&stock_yuv[n * YUV..(n + 1) * YUV], side, src);
        }
        assert!(
            sound(&tools, &stock, count * 48000 / fps)? == ca,
            "default render encoder kept the actual AAC and PCM"
        );
        if fps == 24 {
            side_effects_and_reviews(&tools, &f, root, &both, &mix_path)?;
        }
    }
    Ok(())
}
