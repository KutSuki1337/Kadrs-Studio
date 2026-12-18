//! Independent production-path Native V1 seam Insert oracle. Physical source
//! barcodes and rational PTS are read with ordinary FFmpeg/FFprobe, not from
//! the edit plan. Source/Program audio references use separate full sequential
//! PCM decodes and explicitly authored integer sample slices.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    catalog_portable::{verify_portable_copy, write_portable_copy},
    compose,
    cue_draft::SourceSeal,
    event_markers::EventMarker,
    export_settings::{ExportSettings, VideoRate},
    impact::ImpactPulse,
    killfeed_source::Stamp,
    media::{command, MediaTools},
    model::{Clip, Media},
    native_v1::{NativeClip, NativeV1},
    rhythm::BeatMarker,
    three_point::OverwritePlan,
    three_point_insert::{InsertPlan, InsertShift},
    three_point_insert_proof::InsertProof,
    three_point_source::SourceProof,
    timeline::{AudioClip, Timeline, Title},
    track_locks::Lane,
};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    ops::Range,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::AtomicBool,
};
use tempfile::{tempdir, TempDir};

static RUN: AtomicBool = AtomicBool::new(false);
static CANCEL: AtomicBool = AtomicBool::new(true);
const W: usize = 192;
const H: usize = 108;
const TB: u64 = 120_000;
const SR: usize = 48_000;
const RIGHT: u64 = 22;

fn checked(c: &mut Command) -> Result<Output> {
    let o = c.output().with_context(|| format!("{c:?}"))?;
    ensure!(
        o.status.success(),
        "{c:?} failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    Ok(o)
}
fn ff(t: &MediaTools) -> Command {
    let mut c = command(t.ffmpeg());
    c.args(["-v", "error", "-nostdin", "-filter_threads", "1"]);
    c
}
fn probe(t: &MediaTools, p: &Path, args: &[&str]) -> Result<Value> {
    let next = t.ffmpeg().with_file_name("ffprobe");
    let bin = if next.is_file() {
        next.as_path()
    } else {
        Path::new("ffprobe")
    };
    Ok(serde_json::from_slice(
        &checked(
            command(bin)
                .args(["-v", "error"])
                .args(args)
                .args(["-of", "json"])
                .arg(p),
        )?
        .stdout,
    )?)
}
fn sha(p: &Path) -> Result<String> {
    Ok(
        String::from_utf8(checked(Command::new("sha256sum").arg(p))?.stdout)?
            .split_whitespace()
            .next()
            .context("missing SHA-256")?
            .to_owned(),
    )
}
fn int(v: &Value) -> Result<i64> {
    if let Some(i) = v.as_i64() {
        Ok(i)
    } else {
        Ok(v.as_str().context("missing integer metadata")?.parse()?)
    }
}
fn rgb(t: &MediaTools, p: &Path) -> Result<Vec<u8>> {
    Ok(checked(ff(t).args(["-threads", "1", "-i"]).arg(p).args([
        "-an",
        "-map",
        "0:v:0",
        "-vf",
        "format=rgb24",
        "-enc_time_base",
        "filter",
        "-fps_mode",
        "passthrough",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?
    .stdout)
}
fn pcm(t: &MediaTools, p: &Path) -> Result<Vec<[f32; 2]>> {
    let raw = checked(ff(t).args(["-threads", "1", "-i"]).arg(p).args([
        "-vn",
        "-map",
        "0:a:0",
        "-c:a",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ]))?
    .stdout;
    assert_eq!(raw.len() % 8, 0);
    Ok(raw
        .chunks_exact(8)
        .map(|p| {
            [
                f32::from_le_bytes(p[..4].try_into().unwrap()),
                f32::from_le_bytes(p[4..].try_into().unwrap()),
            ]
        })
        .collect())
}
fn id(raster: &[u8], w: usize, h: usize) -> u16 {
    assert_eq!(raster.len(), w * h * 3);
    let at = |i: usize| {
        let x = (16 + 12 * i) * w / W;
        let y = 90 * h / H;
        let k = 3 * (y * w + x);
        let c = &raster[k..k + 3];
        assert!(
            c.iter().all(|n| *n > 175) || c.iter().all(|n| *n < 75),
            "illegible independent barcode {c:?}"
        );
        c[0] > 160
    };
    assert!(at(0));
    assert!(!at(11));
    (1..=10).map(|i| u16::from(at(i)) << (i - 1)).sum()
}
fn ids(rgb: &[u8]) -> Vec<u16> {
    assert_eq!(rgb.len() % (W * H * 3), 0);
    rgb.chunks_exact(W * H * 3).map(|r| id(r, W, H)).collect()
}
fn clock(t: &MediaTools, p: &Path) -> Result<(u32, u32, Vec<Value>)> {
    let a = probe(
        t,
        p,
        &[
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_streams",
            "-show_entries",
            "stream=time_base:frame=pts,best_effort_timestamp,duration,pict_type",
        ],
    )?;
    let (n, d) = a["streams"][0]["time_base"]
        .as_str()
        .and_then(|x| x.split_once('/'))
        .context("source clock")?;
    let list = a["frames"].as_array().context("actual frames")?.clone();
    assert!(list
        .windows(2)
        .all(|p| int(&p[0]["pts"]).unwrap() < int(&p[1]["pts"]).unwrap()));
    assert!(list.iter().all(|f| f["pts"] == f["best_effort_timestamp"]));
    Ok((n.parse()?, d.parse()?, list))
}
fn original_cfr(t: &MediaTools, p: &Path, fps: u32, base: u16, count: usize) -> Result<usize> {
    let (num, den, frames) = clock(t, p)?;
    assert_eq!((num, den), (1, TB as u32));
    assert_eq!(frames.len(), count);
    let step = TB / i64::from(fps) as u64;
    let b = frames.iter().filter(|r| r["pict_type"] == "B").count();
    assert!(b > 0);
    for (i, f) in frames.iter().enumerate() {
        assert_eq!(int(&f["pts"])?, (i as u64 * step) as i64);
        assert_eq!(int(&f["duration"])?, step as i64);
    }
    assert_eq!(
        ids(&rgb(t, p)?),
        (base..base + count as u16).collect::<Vec<_>>()
    );
    Ok(b)
}
fn audio_ledger(t: &MediaTools, p: &Path) -> Result<Vec<(i64, i64)>> {
    let v = probe(
        t,
        p,
        &[
            "-select_streams",
            "a:0",
            "-show_frames",
            "-show_entries",
            "frame=pts,nb_samples",
        ],
    )?;
    v["frames"]
        .as_array()
        .context("actual frames of decoded sound")?
        .iter()
        .map(|r| Ok((int(&r["pts"])?, int(&r["nb_samples"])?)))
        .collect()
}
fn exact_program_ledger(t: &MediaTools, p: &Path, rate: u32, count: usize) -> Result<Vec<i64>> {
    let (n, d, frames) = clock(t, p)?;
    assert_eq!(frames.len(), count);
    let mut result = vec![];
    for (i, f) in frames.iter().enumerate() {
        let at = int(&f["pts"])?;
        assert_eq!(
            u128::try_from(at)? * u128::from(n) * u128::from(rate),
            i as u128 * u128::from(d)
        );
        result.push(at);
    }
    let streams = probe(
        t,
        p,
        &[
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=codec_name,channels,sample_rate,time_base,start_pts,duration_ts",
        ],
    )?;
    let a = &streams["streams"][0];
    assert_eq!(a["codec_name"], "aac");
    assert_eq!(a["channels"], 2);
    assert_eq!(a["sample_rate"], "48000");
    assert_eq!(a["time_base"], "1/48000");
    assert_eq!(int(&a["start_pts"])?, 0);
    assert_eq!(
        int(&a["duration_ts"])?,
        (count * (SR / rate as usize)) as i64
    );
    let audio = audio_ledger(t, p)?;
    assert!(audio
        .iter()
        .enumerate()
        .all(|(i, &(pts, ns))| pts == i as i64 * 1024 && ns == 1024));
    Ok(result)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Role {
    Left,
    Right,
    Incoming,
    Tail,
    Silent,
    Vfr,
}
impl Role {
    fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Incoming => "incoming",
            Self::Tail => "tail",
            Self::Silent => "silent",
            Self::Vfr => "vfr",
        }
    }
    fn base(self) -> u16 {
        match self {
            Self::Left => 32,
            Self::Right => 256,
            Self::Incoming | Self::Silent | Self::Vfr => 512,
            Self::Tail => 730,
        }
    }
    fn count(self, fps: u32) -> u32 {
        2 * fps
    }
    fn audio(self) -> bool {
        self != Self::Silent
    }
    fn gain(self) -> f32 {
        match self {
            Self::Left => 0.61,
            Self::Right => 0.72,
            Self::Tail => 0.56,
            _ => 1.,
        }
    }
}
fn rect(a: &mut [u8], x: usize, y: usize, w: usize, h: usize, value: u8) {
    for ny in y..y + h {
        a[ny * W + x..ny * W + x + w].fill(value);
    }
}
// The default suite makes a second self-contained Rust-authored encoding. It
// does not depend on the separately generated Python comparison fixtures.
fn create_media(t: &MediaTools, dir: &Path, path: &Path, role: Role, fps: u32) -> Result<()> {
    let raw = dir.join("scratch-raster.yuv");
    let sound = dir.join("scratch-audio.pcm");
    let mut f = BufWriter::new(File::create(&raw)?);
    let uv = vec![128; W * H / 2];
    for i in 0..role.count(fps) {
        let base = role.base();
        let data = base + u16::try_from(i)?;
        let mut y = vec![(47 + base / 12 + u16::try_from(i / 3 % 13)?) as u8; W * H];
        rect(
            &mut y,
            19 + (i as usize * 5) % 109,
            34,
            32,
            31,
            (106 + base / 7) as u8,
        );
        for j in 0..12 {
            let on = j == 0 || (j < 11 && data & (1 << (j - 1)) != 0);
            rect(&mut y, 12 + 12 * j, 84, 8, 12, if on { 231 } else { 19 });
        }
        f.write_all(&y)?;
        f.write_all(&uv)?;
    }
    f.flush()?;
    drop(f);
    if role.audio() {
        write_sound(&sound, role)?;
    }
    let mut c = ff(t);
    c.args([
        "-f",
        "rawvideo",
        "-pix_fmt",
        "yuv420p",
        "-video_size",
        "192x108",
        "-framerate",
    ])
    .arg(fps.to_string())
    .arg("-i")
    .arg(raw);
    if role.audio() {
        c.args(["-f", "s16le", "-ar", "48000", "-ac", "2", "-i"])
            .arg(sound);
    }
    let vf = if role == Role::Vfr {
        r"select=not(eq(n\,20)),setsar=1"
    } else {
        "setsar=1"
    };
    c.args([
        "-map",
        "0:v:0",
        "-vf",
        vf,
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "9",
        "-pix_fmt",
        "yuv420p",
        "-threads:v",
        "1",
        "-bf",
        "2",
        "-x264-params",
        "b-adapt=0:scenecut=0",
        "-video_track_timescale",
        "120000",
        "-movie_timescale",
        "48000",
        "-fps_mode",
        "passthrough",
        "-enc_time_base:v",
    ])
    .arg(format!("1:{fps}"))
    .args(["-movflags", "+faststart"]);
    if role.audio() {
        c.args(["-map", "1:a:0", "-c:a", "aac", "-b:a", "160k"]);
    }
    checked(c.arg(path))?;
    Ok(())
}
fn write_sound(path: &Path, role: Role) -> Result<()> {
    let (l, r, gl, gr) = match role {
        Role::Left => (317., 419., 1350., 1120.),
        Role::Right => (877., 1093., 1820., 1320.),
        Role::Tail => (233., 359., 1670., 1260.),
        _ => (601., 719., 1560., 1350.),
    };
    let mut p = BufWriter::new(File::create(path)?);
    for i in 0..SR * 2 {
        let t = i as f64 / SR as f64;
        for (f, gain, ch) in [(l, gl, 0.), (r, gr, 1.)] {
            let g = (t / 0.018).min((2. - t) / 0.019).min(1.)
                * (0.79 + 0.16 * (std::f64::consts::TAU * (2.3 + ch * 0.66) * t).cos());
            let g = if (0.71..0.80).contains(&t) {
                0.45 * g
            } else {
                g
            };
            let v = (g * gain * (std::f64::consts::TAU * f * t + (ch + 0.12) * 0.15).sin()).round()
                as i16;
            p.write_all(&v.to_le_bytes())?;
        }
    }
    p.flush()?;
    Ok(())
}
struct Inputs {
    work: TempDir,
    staged: Option<PathBuf>,
}
impl Inputs {
    fn new() -> Result<Self> {
        let staged = std::env::var_os("KADRS55_QA_ROOT").map(PathBuf::from);
        if let Some(p) = &staged {
            assert_eq!(
                p,
                &std::env::current_dir()?.join("kadrs-v55-release/independent")
            );
        }
        Ok(Self {
            work: tempdir()?,
            staged,
        })
    }
    fn path(&self, t: &MediaTools, fps: u32, role: Role) -> Result<PathBuf> {
        let file = format!("{}-{fps}.mp4", role.name());
        if let Some(p) = &self.staged {
            return Ok(p.join("media").join(file).canonicalize()?);
        }
        let p = self.work.path().join(file);
        if !p.exists() {
            create_media(t, self.work.path(), &p, role, fps)?;
        }
        Ok(p)
    }
}
fn theme_impact() -> ImpactPulse {
    ImpactPulse {
        id: 92,
        peak_sample: 6_000,
        attack_samples: 960,
        hold_samples: 960,
        decay_samples: 960,
        intensity: 0.2,
        flash: 0.1,
        duck: 0.,
    }
}
fn initial(t: &MediaTools, i: &Inputs, fps: u32) -> Result<Timeline> {
    let f = u64::from(fps);
    let half = f / 2;
    let mut cut = Timeline::default();
    cut.base.width = W as u32;
    cut.base.height = H as u32;
    cut.base.fps = fps;
    for (role, id) in [(Role::Left, 11), (Role::Right, RIGHT), (Role::Tail, 33)] {
        let media = t.probe(&i.path(t, fps, role)?)?;
        assert!(media.has_audio);
        cut.base.clips.push(Clip {
            id,
            media,
            in_ms: 0,
            out_ms: 500,
            blur_frames: 0,
            volume: role.gain(),
        });
    }
    let clock = NativeV1 {
        fps,
        clips: vec![
            NativeClip {
                id: 11,
                gap: 0,
                source_in: f / 4 + 1,
                source_out: f / 4 + 1 + half,
            },
            NativeClip {
                id: RIGHT,
                gap: 0,
                source_in: f / 4 + 2,
                source_out: f / 4 + 2 + half,
            },
            NativeClip {
                id: 33,
                gap: f / 8,
                source_in: f / 8 + 1,
                source_out: f / 8 + 1 + half,
            },
        ],
    };
    clock.apply_projection(&mut cut)?;
    cut.native_v1 = Some(clock);
    cut.validate()?;
    Ok(cut)
}
fn native(t: &Timeline) -> &NativeV1 {
    t.native_v1.as_ref().unwrap()
}
fn render(tools: &MediaTools, t: &Timeline, p: &Path) -> Result<()> {
    let mut settings = ExportSettings::from_timeline(t);
    settings.video_rate = VideoRate::Crf(0);
    settings.audio_kbps = 320;
    compose::render_with_settings(tools, t, p, &settings, |_| {})
}
fn exact_input_pcm(tools: &MediaTools, path: &Path) -> Result<Vec<[f32; 2]>> {
    let frames = audio_ledger(tools, path)?;
    assert!(
        frames.len() > 50
            && frames
                .iter()
                .enumerate()
                .all(|(i, &(pts, n))| pts == i as i64 * 1024 && n == 1024)
    );
    let samples = pcm(tools, path)?;
    assert_eq!(samples.len(), frames.len() * 1024);
    Ok(samples)
}
fn rms(x: &[[f32; 2]], y: &[[f32; 2]]) -> f64 {
    assert_eq!(x.len(), y.len());
    (x.iter()
        .zip(y)
        .map(|(a, b)| f64::from((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)))
        .sum::<f64>()
        / (2 * x.len()) as f64)
        .sqrt()
}
fn rms_range(a: &[[f32; 2]], b: &[[f32; 2]], r: Range<usize>) -> f64 {
    rms(&a[r.clone()], &b[r])
}
fn exact_phase(a: &[[f32; 2]], b: &[[f32; 2]], r: Range<usize>) {
    let x = &a[r.clone()];
    let e = rms(x, &b[r.clone()]);
    assert!(e < 0.0004, "native RMS {e}");
    for d in [-1, 1] {
        let alt = r.start.checked_add_signed(d).unwrap()..r.end.checked_add_signed(d).unwrap();
        let delta = rms(x, &b[alt]);
        assert!(
            e < 0.6 * delta,
            "wrong source sample phase (correct {e}, alt {delta})"
        );
    }
}

fn in_range(f: u64) -> Range<u64> {
    f / 4 + 1..f / 2 + 2
}
fn old_end(f: u64) -> u64 {
    3 * f / 2 + f / 8
}
fn program_ids(raw: &[u8]) -> Vec<Option<u16>> {
    raw.chunks_exact(W * H * 3)
        .map(|p| {
            if p.iter().all(|v| *v <= 10) {
                None
            } else {
                Some(id(p, W, H))
            }
        })
        .collect()
}
fn expected_ids(f: u64, insert: Option<Range<u64>>) -> Vec<Option<u16>> {
    let half = f / 2;
    let (a, b, c) = (f / 4 + 1, f / 4 + 2, f / 8 + 1);
    let mut ids = (a..a + half)
        .map(|n| Some(32 + n as u16))
        .collect::<Vec<_>>();
    if let Some(range) = insert {
        ids.extend(range.map(|n| Some(512 + n as u16)));
    }
    ids.extend((b..b + half).map(|n| Some(256 + n as u16)));
    ids.extend((0..f / 8).map(|_| None));
    ids.extend((c..c + half).map(|n| Some(730 + n as u16)));
    ids
}
fn oracle(
    fps: u32,
    left: &[[f32; 2]],
    right: &[[f32; 2]],
    tail: &[[f32; 2]],
    insertion: Option<(Range<u64>, Option<&[[f32; 2]]>)>,
) -> Vec<[f32; 2]> {
    // Only physical source files' independent full PCM arrays and a
    // deliberately hand-written sample formula: never an app span or graph.
    let f = fps as usize;
    let q = SR / f;
    let half = f / 2;
    let gap = f / 8;
    let n = insertion
        .as_ref()
        .map_or(0, |(r, _)| (r.end - r.start) as usize);
    let count = (f + half + gap + n) * q;
    let left_start = (f / 4 + 1) * q;
    let right_start = (f / 4 + 2) * q;
    let tail_start = (f / 8 + 1) * q;
    let mut output = vec![[0.; 2]; count];
    let set = |output: &mut [[f32; 2]],
               from: usize,
               to: usize,
               base: usize,
               s: &[[f32; 2]],
               gain: f32| {
        for (t, row) in output[from * q..to * q].iter_mut().enumerate() {
            row[0] = s[base + t][0] * gain;
            row[1] = s[base + t][1] * gain;
        }
    };
    set(&mut output, 0, half, left_start, left, 0.61);
    set(&mut output, half + n, f + n, right_start, right, 0.72);
    set(
        &mut output,
        f + gap + n,
        f + gap + n + half,
        tail_start,
        tail,
        0.56,
    );
    if let Some((r, Some(s))) = insertion {
        set(&mut output, half, half + n, r.start as usize * q, s, 1.);
    }
    output
}
fn audio_track_counts(t: &MediaTools, p: &Path, fps: u32, n: u64) -> Result<Vec<[f32; 2]>> {
    exact_program_ledger(t, p, fps, n as usize)?;
    let got = pcm(t, p)?;
    let samples = (n as usize) * (SR / fps as usize);
    assert_eq!(got.len(), samples.div_ceil(1024) * 1024);
    Ok(got)
}
fn preserve_program(
    a: &[u8],
    b: &[u8],
    anchor: u64,
    n: u64,
    expected_before: &[Option<u16>],
    expected_after: &[Option<u16>],
) {
    assert_eq!(program_ids(a), expected_before);
    assert_eq!(program_ids(b), expected_after);
    let stride = W * H * 3;
    let edge = anchor as usize * stride;
    let added = n as usize * stride;
    assert!(
        a[..edge] == b[..edge],
        "predecessor RGB changed before Insert"
    );
    assert!(
        a[edge..] == b[edge + added..],
        "right and/or tail/gap RGB changed after shifting"
    );
}
fn view(t: &MediaTools, p: &SourceProof, ord: u64, f: u64, code: u16) -> Result<()> {
    let v = p.read_frame(t, ord, &RUN)?;
    assert_eq!(
        (v.ordinal, v.pts, v.tb_num, v.tb_den),
        (ord, (ord * TB / f) as i64, 1, TB as u32)
    );
    assert_eq!(id(&v.rgb, v.width as usize, v.height as usize), code);
    Ok(())
}
#[test]
fn three_native_rates_exact_ripple_includes_later_gap_and_embedded_audio() -> Result<()> {
    let t = MediaTools::discover()?;
    let i = Inputs::new()?;
    for fps in [24, 60, 120] {
        let f = u64::from(fps);
        let half = f / 2;
        let gap = f / 8;
        let src = in_range(f);
        let n = src.end - src.start;
        assert_ne!(src.start * 1000 % f, 0, "prove fractional source IN");
        assert_ne!(n * 1000 % f, 0, "prove fractional Insert duration");
        let mut cut = initial(&t, &i, fps)?;
        let before = cut.clone();
        let m = t.probe(&i.path(&t, fps, Role::Incoming)?)?;
        let source_m = [
            &before.base.clips[0].media,
            &before.base.clips[1].media,
            &m,
            &before.base.clips[2].media,
        ];
        let roles = [Role::Left, Role::Right, Role::Incoming, Role::Tail];
        let reference = source_m
            .iter()
            .zip(roles)
            .map(|(r, role)| {
                let b = original_cfr(&t, &r.path, fps, role.base(), (2 * fps) as usize)?;
                Ok((b, sha(&r.path)?, exact_input_pcm(&t, &r.path)?))
            })
            .collect::<Result<Vec<_>>>()?;
        let left_samples = &reference[0].2;
        let right_samples = &reference[1].2;
        let incoming_samples = &reference[2].2;
        let tail_samples = &reference[3].2;

        let p = InsertPlan::new(&cut, RIGHT, &m, src.start, src.end, half)?;
        assert_eq!(
            p,
            InsertPlan::new(&cut, RIGHT, &m, src.start, src.end, half)?
        );
        assert_eq!(
            (p.fps(), p.source_range(), p.program_range()),
            (fps, src.clone(), half..half + n)
        );
        assert_eq!(p.left_media(), source_m[0]);
        assert_eq!(p.right_media(), source_m[1]);
        assert_eq!(p.incoming_media(), source_m[2]);
        assert_eq!(p.program_end_before(), old_end(f));
        assert_eq!(p.program_end_after(), old_end(f) + n);
        assert_eq!(
            p.shifted(),
            [
                InsertShift {
                    id: RIGHT,
                    before: half..f,
                    after: half + n..f + n
                },
                InsertShift {
                    id: 33,
                    before: f + gap..old_end(f),
                    after: f + gap + n..old_end(f) + n
                },
            ]
        );
        assert_eq!(cut, before, "Check is read-only");
        let s = SourceProof::verify(&t, &m, fps, &RUN)?;
        assert_eq!(s.frame_count(), 2 * f);
        assert!(InsertProof::verify(&t, &p, &s, &CANCEL).is_err());
        let sealed = InsertProof::verify(&t, &p, &s, &RUN)?;
        assert_eq!(
            (sealed.left.frame_count(), sealed.right.frame_count()),
            (2 * f, 2 * f)
        );
        assert!(!sealed.incoming.same_file(&sealed.left)?);
        assert!(!sealed.incoming.same_file(&sealed.right)?);
        for k in [src.start - 1, src.start, src.end - 1, src.end] {
            view(&t, &sealed.incoming, k, f, 512 + k as u16)?;
        }

        let old_project = i.work.path().join(format!("old-{fps}.kadrs"));
        let old_mp4 = i.work.path().join(format!("before-{fps}.mp4"));
        before.save(&old_project)?;
        let old_json = fs::read(&old_project)?;
        render(&t, &before, &old_mp4)?;
        let r = p.apply(&mut cut, &sealed.incoming, &sealed.left, &sealed.right)?;
        let post = [11, r.inserted_id, RIGHT, 33];
        assert!(![11, RIGHT, 33].contains(&r.inserted_id));
        assert_eq!(
            cut.base.clips.iter().map(|x| x.id).collect::<Vec<_>>(),
            post
        );
        assert_eq!(
            cut.base.clips.iter().map(|x| x.volume).collect::<Vec<_>>(),
            [0.61, 1., 0.72, 0.56]
        );
        assert_eq!(cut.base.clips[1].media, m);
        assert_eq!(
            native(&cut)
                .clips
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != 1)
                .map(|(_, x)| *x)
                .collect::<Vec<_>>(),
            native(&before).clips,
            "existing exact source/gap clock untouched"
        );
        let after = native(&cut).spans()?;
        let pre = native(&before).spans()?;
        assert_eq!(after[0], pre[0]);
        assert_eq!(after[1].start..after[1].end, half..half + n);
        assert_eq!(after[1].source_in..after[1].source_out, src);
        for (old, new) in [(pre[1], after[2]), (pre[2], after[3])] {
            assert_eq!(old.id, new.id);
            assert_eq!([new.start, new.end], [old.start + n, old.end + n]);
            assert_eq!(
                (new.source_in, new.source_out),
                (old.source_in, old.source_out)
            );
        }
        assert_eq!(after[3].start - after[2].end, gap);
        let frozen = cut.clone();
        assert!(p
            .apply(&mut cut, &sealed.incoming, &sealed.left, &sealed.right)
            .is_err());
        assert_eq!(cut, frozen);
        let new_project = i.work.path().join(format!("new-{fps}.kadrs"));
        cut.save(&new_project)?;
        let aa: Value = serde_json::from_slice(&old_json)?;
        let bb: Value = serde_json::from_slice(&fs::read(&new_project)?)?;
        assert_eq!(aa["version"], 18);
        assert_eq!(bb["version"], 18);
        assert_eq!(Timeline::load(&new_project)?, cut);
        assert_eq!(fs::read(&old_project)?, old_json);
        let new_mp4 = i.work.path().join(format!("after-{fps}.mp4"));
        render(&t, &Timeline::load(&new_project)?, &new_mp4)?;
        let a = rgb(&t, &old_mp4)?;
        let b = rgb(&t, &new_mp4)?;
        preserve_program(
            &a,
            &b,
            half,
            n,
            &expected_ids(f, None),
            &expected_ids(f, Some(src.clone())),
        );
        let old_pcm = audio_track_counts(&t, &old_mp4, fps, old_end(f))?;
        let new_pcm = audio_track_counts(&t, &new_mp4, fps, old_end(f) + n)?;
        let expected_old = oracle(fps, left_samples, right_samples, tail_samples, None);
        let expected_new = oracle(
            fps,
            left_samples,
            right_samples,
            tail_samples,
            Some((src.clone(), Some(incoming_samples))),
        );
        let old_err = rms(&old_pcm[..expected_old.len()], &expected_old);
        let new_err = rms(&new_pcm[..expected_new.len()], &expected_new);
        assert!(
            old_err < 0.0004 && new_err < 0.0004,
            "physical normalized RMS {old_err}/{new_err}"
        );
        let q = SR / fps as usize;
        let at = half as usize * q;
        let add = n as usize * q;
        exact_phase(&new_pcm, &expected_new, 2500..at - 2500); // preserved left
        exact_phase(&new_pcm, &expected_new, at + 2200..at + add - 2200);
        exact_phase(
            &new_pcm,
            &expected_new,
            at + add + 2500..f as usize * q + add - 2500,
        );
        exact_phase(
            &new_pcm,
            &expected_new,
            (f + gap) as usize * q + add + 2500..expected_new.len() - 2500,
        );
        let left_unchanged = rms_range(&old_pcm, &new_pcm, 0..at - 2048);
        let aligned_right = (at + 2048)..(expected_old.len() - 2048);
        let aligned_after = aligned_right.start + add..aligned_right.end + add;
        let right_unchanged = rms(&old_pcm[aligned_right], &new_pcm[aligned_after]);
        assert!(
            left_unchanged < 0.0004 && right_unchanged < 0.0004,
            "distant AAC shift {left_unchanged}/{right_unchanged}"
        );
        let gap_l = f as usize * q + add;
        let gap_r = gap_l + gap as usize * q;
        assert!(new_pcm[gap_l + 2048..gap_r - 2048]
            .iter()
            .all(|s| s.iter().all(|v| v.abs() < 0.0001)));
        for (m, (_, digest, _)) in source_m.iter().zip(&reference) {
            assert_eq!(sha(&m.path)?, *digest);
        }
        if let Some(base) = &i.staged {
            let p = base.join("baseline-0.54").join(format!("old-native-{fps}"));
            assert!(fs::read(p.with_extension("kadrs"))? == old_json);
            assert!(fs::read(p.with_extension("mp4"))? == fs::read(&old_mp4)?);
        }

        if fps == 24 {
            let portable = i.work.path().join("portable-before-rename");
            let r = write_portable_copy(&cut, &portable, &RUN)?;
            assert_eq!(r.assets, 4);
            let moved = i.work.path().join("portable-renamed");
            fs::rename(portable, &moved)?;
            let found = verify_portable_copy(&moved, &RUN)?;
            assert_eq!(found.assets, 4);
            let restored = Timeline::load(&found.project_file)?;
            assert_eq!(native(&restored), native(&cut));
            assert_eq!(restored.audio, cut.audio);
            let relocated = i.work.path().join("portable-render.mp4");
            render(&t, &restored, &relocated)?;
            assert!(fs::read(&relocated)? == fs::read(&new_mp4)?);
        }
        eprintln!("Insert {fps}: physical source {src:?}→Program {half}..{}, IDs {post:?}, old→new frame count {}→{}, RGB exact before/shifted gap/tail ({gap} blank), true B {}, sample shift {add}, decoded stereo {}→{} incl tail, whole PCM RMS {old_err:.8}/{new_err:.8}, exterior left / shifted right {left_unchanged:.8}/{right_unchanged:.8}, old/new MP4 SHA {} / {}",
            half+n,old_end(f),old_end(f)+n,reference[2].0,old_pcm.len(),new_pcm.len(),sha(&old_mp4)?,sha(&new_mp4)?);
    }
    Ok(())
}
#[test]
fn exactly_one_fractional_frame_proven_eof_inserts_silence_without_moving_gaps() -> Result<()> {
    let t = MediaTools::discover()?;
    let i = Inputs::new()?;
    let fps = 24;
    let f = u64::from(fps);
    let mut cut = initial(&t, &i, fps)?;
    let before = cut.clone();
    let a = f / 2;
    let n = 2 * f - 1;
    let m = t.probe(&i.path(&t, fps, Role::Silent)?)?;
    assert!(!m.has_audio);
    let s = SourceProof::verify(&t, &m, fps, &RUN)?;
    assert_eq!(s.frame_count(), n + 1);
    view(&t, &s, n, f, 512 + n as u16)?;
    assert!(s.read_frame(&t, n + 1, &RUN).is_err());
    let p = InsertPlan::new(&cut, RIGHT, &m, n, n + 1, a)?;
    let proof = InsertProof::verify(&t, &p, &s, &RUN)?;
    p.apply(&mut cut, &proof.incoming, &proof.left, &proof.right)?;
    assert_eq!(native(&cut).clips[3].gap, f / 8);
    assert!(!cut.base.clips[1].media.has_audio);
    let old_mp4 = i.work.path().join("single-old.mp4");
    let new_mp4 = i.work.path().join("single-new.mp4");
    render(&t, &before, &old_mp4)?;
    render(&t, &cut, &new_mp4)?;
    preserve_program(
        &rgb(&t, &old_mp4)?,
        &rgb(&t, &new_mp4)?,
        a,
        1,
        &expected_ids(f, None),
        &expected_ids(f, Some(n..n + 1)),
    );
    let pcm = audio_track_counts(&t, &new_mp4, fps, old_end(f) + 1)?;
    let left = exact_input_pcm(&t, &before.base.clips[0].media.path)?;
    let right = exact_input_pcm(&t, &before.base.clips[1].media.path)?;
    let tail = exact_input_pcm(&t, &before.base.clips[2].media.path)?;
    let witness = oracle(fps, &left, &right, &tail, Some((n..n + 1, None)));
    let resid = rms(&pcm[..witness.len()], &witness);
    let inner = rms_range(&pcm, &witness, 24_400..25_600);
    assert!(
        resid < 0.001 && inner < 0.001,
        "one-frame source silence AAC residual {resid}/{inner}"
    );
    assert_eq!(witness[24000..26000], [[0.; 2]; 2000]);
    exact_phase(&pcm, &witness, 29_000..43_000);
    eprintln!("single proven EOF ordinal {n} ID {}, Program [12,13), exact 2,000-sample silent hand interval [24000,26000), actual AAC inside RMS {inner:.8}, all original RGB/gap shifted by one",512+n);
    Ok(())
}

fn can(cut: &Timeline, m: &Media, source: Range<u64>, right: u64, seam: u64) -> Result<InsertPlan> {
    InsertPlan::new(cut, right, m, source.start, source.end, seam)
}
fn reproject(t: &mut Timeline, n: NativeV1) -> Result<()> {
    n.apply_projection(t)?;
    t.native_v1 = Some(n);
    t.validate()
}
fn add_mark(t: &mut Timeline, m: &Media) -> Result<()> {
    let fps = t.base.fps;
    t.insert_event_markers(&[EventMarker {
        frame: 5,
        fps,
        source: SourceSeal {
            bytes: m.path.metadata()?.len(),
            sha256: sha(&m.path)?,
        },
        stamp: Stamp {
            ordinal: 5,
            pts: 5 * TB as i64 / i64::from(fps),
            num: 1,
            den: TB as u32,
        },
    }])
}
#[test]
fn refusal_matrix_and_unchanged_old_overwrite_version_are_real_and_atomic() -> Result<()> {
    let t = MediaTools::discover()?;
    let i = Inputs::new()?;
    let fps = 60;
    let f = u64::from(fps);
    let seam = f / 2;
    let src = in_range(f);
    let before = initial(&t, &i, fps)?;
    let incoming = t.probe(&i.path(&t, fps, Role::Incoming)?)?;
    let proof = SourceProof::verify(&t, &incoming, fps, &RUN)?;
    let allowed = |s: &Timeline| can(s, &incoming, src.clone(), RIGHT, seam);
    let p = allowed(&before)?;
    let all = InsertProof::verify(&t, &p, &proof, &RUN)?;
    for (a, b, id, at) in [
        (16, 16, RIGHT, seam),
        (16, 121, RIGHT, seam),
        (32, 16, RIGHT, seam),
        (16, 32, 11, 0),
        (16, 32, RIGHT, 0),
        (16, 32, RIGHT, seam - 1),
        (16, 32, RIGHT, seam + 1),
        (16, 32, RIGHT, old_end(f)),
        (16, 32, 33, f + f / 8),
        (16, 32, 33, f),
        (16, 32, RIGHT, u64::MAX),
    ] {
        assert!(
            can(&before, &incoming, a..b, id, at).is_err(),
            "unexpected preview admissible {a}..{b}, clip{id}, at{at}"
        );
    }
    assert!(can(
        &before,
        &before.base.clips[0].media,
        src.clone(),
        RIGHT,
        seam
    )
    .is_err());
    assert!(can(
        &before,
        &before.base.clips[1].media,
        src.clone(),
        RIGHT,
        seam
    )
    .is_err());
    assert!(SourceProof::verify(&t, &incoming, fps, &CANCEL).is_err());
    assert!(InsertProof::verify(&t, &p, &proof, &CANCEL).is_err());

    let mut stale = before.clone();
    stale.base.clips[2].volume = 0.57;
    let snapshot = stale.clone();
    assert!(p
        .apply(&mut stale, &all.incoming, &all.left, &all.right)
        .is_err());
    assert_eq!(stale, snapshot);
    let mut wrong_proof = before.clone();
    assert!(p
        .apply(&mut wrong_proof, &all.incoming, &all.right, &all.left)
        .is_err());
    assert_eq!(wrong_proof, before);
    let mut old_model = before.clone();
    old_model.native_v1 = None;
    assert!(allowed(&old_model).is_err());
    let mut old_rate = before.clone();
    old_rate.base.fps = 30;
    old_rate.native_v1.as_mut().unwrap().fps = 30;
    assert!(allowed(&old_rate).is_err());
    let mut locked = before.clone();
    locked.set_edit_lock(Lane::V1, true)?;
    assert!(allowed(&locked).is_err());
    assert!(locked.track_locks.is_edit_locked(Lane::V1));
    let mut sync = before.clone();
    sync.set_sync_lock(0, true)?;
    assert!(allowed(&sync).is_err());
    let mut grade = before.clone();
    grade.color_grades.insert(
        33,
        kadrs::grade::ColorGrade {
            brightness: 0.1,
            ..Default::default()
        },
    );
    grade.validate()?;
    assert!(allowed(&grade).is_err());
    let mut with_audio = before.clone();
    with_audio.audio.push(AudioClip {
        id: 99,
        path: with_audio.base.clips[0].media.path.clone(),
        source_duration_ms: 2000,
        in_ms: 0,
        out_ms: 500,
        start_ms: 0,
        gain: 0.5,
        track: 0,
    });
    with_audio.validate()?;
    assert!(allowed(&with_audio).is_err());
    let mut with_rhythm = before.clone();
    with_rhythm.set_beat_markers(vec![BeatMarker {
        id: 91,
        sample: 27_000,
    }])?;
    assert!(allowed(&with_rhythm).is_err());
    let mut with_obs = before.clone();
    add_mark(&mut with_obs, &incoming)?;
    assert!(allowed(&with_obs).is_err());
    let mut impact = before.clone();
    impact.set_impact_pulses(vec![theme_impact()])?;
    assert!(allowed(&impact).is_err());
    let mut title = before.clone();
    title.titles.push(Title {
        id: 93,
        text: "Unsupported authored title".into(),
        start_ms: 20,
        end_ms: 250,
        x: 0.2,
        y: 0.2,
        size: 0.1,
        color: [255, 255, 255],
    });
    title.validate()?;
    assert!(allowed(&title).is_err());
    let mut detach = before.clone();
    assert!(detach.detach_source_audio(RIGHT, 1, 0).is_err());
    assert_eq!(detach, before);

    let mut gappy = before.clone();
    let mut gap_clock = native(&gappy).clone();
    gap_clock.clips[1].gap = 1;
    reproject(&mut gappy, gap_clock)?;
    assert!(allowed(&gappy).is_err());
    assert!(can(&gappy, &incoming, src.clone(), RIGHT, seam + 1).is_err());
    let mut crowded = before.clone();
    let mut n = native(&crowded).clone();
    for x in 0..5 {
        let id = 700 + x;
        let mut next = before.base.clips[0].clone();
        next.id = id;
        crowded.base.clips.push(next);
        n.clips.push(NativeClip {
            id,
            gap: 0,
            source_in: 0,
            source_out: 15,
        });
    }
    reproject(&mut crowded, n)?;
    assert_eq!(native(&crowded).clips.len(), 8);
    assert!(allowed(&crowded).is_err());
    let mut budget = before.clone();
    let mut n = native(&budget).clone();
    for (clip, (trim, out)) in n
        .clips
        .iter_mut()
        .zip([(5970, 6000), (5970, 6000), (5950, 5980)])
    {
        clip.source_in = trim;
        clip.source_out = out;
    }
    for c in &mut budget.base.clips {
        c.media.duration_ms = 120_000;
    }
    reproject(&mut budget, n)?;
    assert_eq!(
        native(&budget)
            .clips
            .iter()
            .map(|x| x.source_out)
            .sum::<u64>(),
        17980
    );
    assert!(allowed(&budget).is_err());

    let vpath = i.path(&t, fps, Role::Vfr)?;
    let vfr = t.probe(&vpath)?;
    let frames = clock(&t, &vpath)?.2;
    let bar = ids(&rgb(&t, &vpath)?);
    assert_eq!((bar[20], int(&frames[20]["pts"])?), (533, 42_000));
    assert!(SourceProof::verify(&t, &vfr, fps, &RUN).is_err());
    let mut alternate = before.clone();
    alternate.base.clips[1].media = vfr;
    let np = allowed(&alternate)?;
    assert!(
        InsertProof::verify(&t, &np, &proof, &RUN).is_err(),
        "actual right-neighbor VFR"
    );
    let left_copy = i.work.path().join("normal-left.mp4");
    let link = i.work.path().join("alias-left.mp4");
    fs::copy(&before.base.clips[0].media.path, &left_copy)?;
    fs::hard_link(&left_copy, &link)?;
    let mut two_names = before.clone();
    two_names.base.clips[0].media = t.probe(&left_copy)?;
    let alias = t.probe(&link)?;
    let alias_proof = SourceProof::verify(&t, &alias, fps, &RUN)?;
    let l = SourceProof::verify(&t, &two_names.base.clips[0].media, fps, &RUN)?;
    let r = SourceProof::verify(&t, &two_names.base.clips[1].media, fps, &RUN)?;
    assert!(alias_proof.same_file(&l)?);
    let alias_p = can(&two_names, &alias, src.clone(), RIGHT, seam)?;
    assert!(InsertProof::verify(&t, &alias_p, &alias_proof, &RUN).is_err());
    let before_alias = two_names.clone();
    assert!(alias_p.apply(&mut two_names, &alias_proof, &l, &r).is_err());
    assert_eq!(two_names, before_alias);

    let mut same_neighbor = before.clone();
    same_neighbor.base.clips[1].media = same_neighbor.base.clips[0].media.clone();
    let share = allowed(&same_neighbor)?;
    let proof_pair = InsertProof::verify(&t, &share, &proof, &RUN)?;
    assert!(proof_pair.right.same_file(&proof_pair.left)?);
    share.apply(
        &mut same_neighbor,
        &proof_pair.incoming,
        &proof_pair.left,
        &proof_pair.right,
    )?;

    let path = i.work.path().join("stale-right.mp4");
    fs::copy(&before.base.clips[1].media.path, &path)?;
    let mut victim = before.clone();
    victim.base.clips[1].media = t.probe(&path)?;
    let stage = allowed(&victim)?;
    let seals = InsertProof::verify(&t, &stage, &proof, &RUN)?;
    let replacement = i.work.path().join("same-bytes-new-inode.mp4");
    fs::copy(&path, &replacement)?;
    fs::rename(replacement, &path)?;
    assert_eq!(sha(&path)?, sha(&before.base.clips[1].media.path)?);
    assert!(seals.right.revalidate(&victim.base.clips[1].media).is_err());
    let snap = victim.clone();
    assert!(stage
        .apply(&mut victim, &seals.incoming, &seals.left, &seals.right)
        .is_err());
    assert_eq!(victim, snap);
    eprintln!("atomic refusals include physical VFR (frame20 ID533, PTS42000), wrong/stale/canceled/aliased source proofs, range/no-gap/common rate, 8 pieces/18000 prefix, locks/detached, and all authored guides/lanes/effect cases exercised");

    let fps = 24;
    let mut clean = initial(&t, &i, fps)?;
    let extra = t.probe(&i.path(&t, fps, Role::Incoming)?)?;
    let dst = clean.base.clips[1].media.clone();
    add_mark(&mut clean, &dst)?;
    let old_mode = OverwritePlan::new(&clean, RIGHT, &extra, 7, 8, 14)?;
    let a = SourceProof::verify(&t, &extra, fps, &RUN)?;
    let b = SourceProof::verify(&t, &dst, fps, &RUN)?;
    old_mode.apply(&mut clean, &a, &b)?;
    let legacy = i.work.path().join("old-overwrite-current.kadrs");
    clean.save(&legacy)?;
    let data: Value = serde_json::from_slice(&fs::read(&legacy)?)?;
    assert_eq!(data["version"], 34);
    assert_eq!(Timeline::load(&legacy)?, clean);
    if let Some(q) = &i.staged {
        let baseline = q.join("baseline-0.54/old-overwrite-v34");
        let p = baseline.with_extension("kadrs");
        assert!(fs::read(&p)? == fs::read(&legacy)?);
        assert_eq!(Timeline::load(&p)?, clean);
        let x = i.work.path().join("v34-loaded-current.mp4");
        render(&t, &Timeline::load(&p)?, &x)?;
        assert!(fs::read(&x)? == fs::read(baseline.with_extension("mp4"))?);
    }
    Ok(())
}
