//! Independent production-path Native V1 three-point oracle. Physical source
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
    three_point_source::SourceProof,
    timeline::{AudioClip, Timeline},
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
const TARGET: u64 = 22;
const BED: u64 = 77;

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
    assert_eq!(int(&a["duration_ts"])?, 96_000);
    let audio = audio_ledger(t, p)?;
    assert!(audio
        .iter()
        .enumerate()
        .all(|(i, &(pts, ns))| pts == i as i64 * 1024 && ns == 1024));
    Ok(result)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Role {
    Lead,
    Target,
    Replacement,
    Successor,
    Silent,
    Vfr,
}
impl Role {
    fn name(self) -> &'static str {
        match self {
            Self::Lead => "lead",
            Self::Target => "target",
            Self::Replacement => "replacement",
            Self::Successor => "successor",
            Self::Silent => "silent",
            Self::Vfr => "vfr",
        }
    }
    fn base(self) -> u16 {
        match self {
            Self::Lead => 0,
            Self::Target => 128,
            Self::Replacement | Self::Silent | Self::Vfr => 384,
            Self::Successor => 704,
        }
    }
    fn count(self, fps: u32) -> u32 {
        if matches!(self, Self::Lead | Self::Successor) {
            fps
        } else {
            2 * fps
        }
    }
    fn audio(self) -> bool {
        matches!(self, Self::Target | Self::Replacement | Self::Vfr)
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
        write_sound(&sound, Some(role), false)?;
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
fn write_sound(path: &Path, role: Option<Role>, wav: bool) -> Result<()> {
    let (l, r, gl, gr) = match role {
        None => (113., 211., 460., 380.),
        Some(Role::Target) => (317., 419., 1450., 1150.),
        Some(_) => (877., 1093., 1700., 1320.),
    };
    let count = SR * 2;
    let mut p = BufWriter::new(File::create(path)?);
    if wav {
        let size = u32::try_from(count * 4)?;
        p.write_all(b"RIFF")?;
        p.write_all(&(36 + size).to_le_bytes())?;
        p.write_all(b"WAVEfmt ")?;
        p.write_all(&16u32.to_le_bytes())?;
        p.write_all(&1u16.to_le_bytes())?;
        p.write_all(&2u16.to_le_bytes())?;
        p.write_all(&(SR as u32).to_le_bytes())?;
        p.write_all(&((SR * 4) as u32).to_le_bytes())?;
        p.write_all(&4u16.to_le_bytes())?;
        p.write_all(&16u16.to_le_bytes())?;
        p.write_all(b"data")?;
        p.write_all(&size.to_le_bytes())?;
    }
    for i in 0..count {
        let t = i as f64 / SR as f64;
        for (f, gain, ch) in [(l, gl, 0.), (r, gr, 1.)] {
            let g = (t / 0.018).min((2. - t) / 0.019).min(1.)
                * (0.79 + 0.16 * (std::f64::consts::TAU * (2.3 + ch * 0.66) * t).cos());
            let g = if role.is_none() && (0.72..0.84).contains(&t) {
                0.18 * g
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
        let staged = std::env::var_os("KADRS54_QA_ROOT").map(PathBuf::from);
        if let Some(p) = &staged {
            assert_eq!(
                p,
                &std::env::current_dir()?.join("kadrs-v54-release/independent")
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
            return Ok(p.join("media-strict-audio").join(file).canonicalize()?);
        }
        let p = self.work.path().join(file);
        if !p.exists() {
            create_media(t, self.work.path(), &p, role, fps)?;
        }
        Ok(p)
    }
    fn bed(&self) -> Result<PathBuf> {
        if let Some(p) = &self.staged {
            return Ok(p
                .join("media-strict-audio/independent-a1.wav")
                .canonicalize()?);
        }
        let p = self.work.path().join("independent-a1.wav");
        if !p.exists() {
            write_sound(&p, None, true)?;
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
fn initial_edit(t: &MediaTools, i: &Inputs, fps: u32) -> Result<Timeline> {
    let f = u64::from(fps);
    let mut edit = Timeline::default();
    edit.base.width = W as u32;
    edit.base.height = H as u32;
    edit.base.fps = fps;
    for (role, id, gain) in [
        (Role::Lead, 11, 1.),
        (Role::Target, TARGET, 0.65),
        (Role::Successor, 33, 1.),
    ] {
        let media = t.probe(&i.path(t, fps, role)?)?;
        assert_eq!(media.has_audio, role.audio());
        edit.base.clips.push(Clip {
            id,
            media,
            in_ms: 0,
            out_ms: 500,
            blur_frames: 0,
            volume: gain,
        });
    }
    edit.audio.push(AudioClip {
        id: BED,
        path: i.bed()?,
        source_duration_ms: 2000,
        in_ms: 83,
        out_ms: 1479,
        start_ms: 321,
        gain: 0.67,
        track: 0,
    });
    let lo = f / 4 + 1;
    let n = NativeV1 {
        fps,
        clips: vec![
            NativeClip {
                id: 11,
                gap: 0,
                source_in: 0,
                source_out: f / 2,
            },
            NativeClip {
                id: TARGET,
                gap: 0,
                source_in: lo,
                source_out: lo + f,
            },
            NativeClip {
                id: 33,
                gap: 0,
                source_in: 0,
                source_out: f / 2,
            },
        ],
    };
    n.apply_projection(&mut edit)?;
    edit.native_v1 = Some(n);
    edit.set_beat_markers(vec![BeatMarker {
        id: 91,
        sample: 27_000,
    }])?;
    let path = &edit.base.clips[1].media.path;
    edit.insert_event_markers(&[EventMarker {
        frame: 5,
        fps,
        source: SourceSeal {
            bytes: path.metadata()?.len(),
            sha256: sha(path)?,
        },
        stamp: Stamp {
            ordinal: 5,
            pts: 5 * 120_000 / i64::from(fps),
            num: 1,
            den: 120_000,
        },
    }])?;
    edit.validate()?;
    Ok(edit)
}
fn cut_params(fps: u32) -> (Range<u64>, Range<u64>) {
    let f = u64::from(fps);
    (f / 4 + 1..f / 2 + 2, 3 * f / 4 + 1..f + 2)
}
fn native_clock(t: &Timeline) -> &NativeV1 {
    t.native_v1.as_ref().unwrap()
}
fn target(t: &Timeline) -> &Media {
    assert_eq!(t.base.clips[1].id, TARGET);
    &t.base.clips[1].media
}
fn render(t: &MediaTools, edit: &Timeline, p: &Path) -> Result<()> {
    let mut settings = ExportSettings::from_timeline(edit);
    settings.video_rate = VideoRate::Crf(0);
    settings.audio_kbps = 320;
    compose::render_with_settings(t, edit, p, &settings, |_| {})
}
fn audio_reference(
    fps: u32,
    target_samples: &[[f32; 2]],
    bed_samples: &[[f32; 2]],
    replacement: Option<(Range<u64>, u64, Option<&[[f32; 2]]>)>,
) -> Vec<[f32; 2]> {
    let f = fps as usize;
    let q = SR / f;
    let source_start = (f / 4 + 1) * q;
    let mut out = vec![[0.; 2]; SR * 2];
    for (n, v) in out.iter_mut().enumerate() {
        // Source sample half-open intervals are hand derived from the known
        // physical frame clock. No use of native compose window/projection.
        if (f / 2 * q..3 * f / 2 * q).contains(&n) {
            let s = source_start + n - f / 2 * q;
            v[0] += 0.65 * target_samples[s][0];
            v[1] += 0.65 * target_samples[s][1];
        }
        if let Some((r, src, samples)) = &replacement {
            let begin = r.start as usize * q;
            let end = r.end as usize * q;
            if (begin..end).contains(&n) {
                *v = samples.map_or([0.; 2], |x| x[*src as usize * q + n - begin]);
            }
        }
        // Separate A1 in integer authored milliseconds, not a source clip
        // identity link. ASCII/PCM clips keep their own absolute coordinates.
        let from = 321 * 48;
        let len = (1479 - 83) * 48;
        if (from..from + len).contains(&n) {
            let s = 83 * 48 + n - from;
            v[0] += 0.67 * bed_samples[s][0];
            v[1] += 0.67 * bed_samples[s][1];
        }
    }
    out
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
fn exact_input_pcm(t: &MediaTools, path: &Path) -> Result<Vec<[f32; 2]>> {
    let frames = audio_ledger(t, path)?;
    assert!(
        frames.len() > 50
            && frames
                .iter()
                .enumerate()
                .all(|(i, &(pts, n))| pts == i as i64 * 1024 && n == 1024)
    );
    let samples = pcm(t, path)?;
    assert_eq!(samples.len(), frames.len() * 1024);
    Ok(samples)
}

fn audio_exact_phase(got: &[[f32; 2]], expected: &[[f32; 2]], range: Range<usize>) {
    let win = &got[range.clone()];
    let zero = rms(win, &expected[range.clone()]);
    assert!(zero < 0.0004, "native sound residual {zero}");
    for distance in [-1isize, 1] {
        let shifted = range.start.checked_add_signed(distance).unwrap()
            ..range.end.checked_add_signed(distance).unwrap();
        let err = rms(win, &expected[shifted]);
        assert!(
            zero < 0.6 * err,
            "zero {zero} not better than {distance} sample shift {err}"
        );
    }
}
fn verify_rgb_window(
    before: &[u8],
    after: &[u8],
    new_range: &Range<u64>,
    expected_before: &[u16],
    expected_after: &[u16],
) {
    assert_eq!(ids(before), expected_before);
    assert_eq!(ids(after), expected_after);
    let stride = W * H * 3;
    assert_eq!(before.len(), after.len());
    for (n, (a, b)) in before
        .chunks_exact(stride)
        .zip(after.chunks_exact(stride))
        .enumerate()
    {
        if new_range.contains(&(n as u64)) {
            assert_ne!(
                a, b,
                "replacement at frame {n} has no physical pixel change"
            );
        } else {
            assert!(a == b, "lossless outside frame {n} changed");
        }
    }
}

#[test]
fn exact_native_24_60_120_video_audio_pts_and_durable_no_ripple() -> Result<()> {
    let t = MediaTools::discover()?;
    let i = Inputs::new()?;
    for fps in [24, 60, 120] {
        let f = u64::from(fps);
        let mut cut = initial_edit(&t, &i, fps)?;
        let before = cut.clone();
        let lead = &before.base.clips[0].media.path;
        let follow = &before.base.clips[2].media.path;
        let old = target(&before).clone();
        let incoming = t.probe(&i.path(&t, fps, Role::Replacement)?)?;
        let target_b = original_cfr(&t, &old.path, fps, 128, 2 * fps as usize)?;
        let insert_b = original_cfr(&t, &incoming.path, fps, 384, 2 * fps as usize)?;
        original_cfr(&t, lead, fps, 0, fps as usize)?;
        original_cfr(&t, follow, fps, 704, fps as usize)?;
        let old_target = exact_input_pcm(&t, &old.path)?;
        let new_target = exact_input_pcm(&t, &incoming.path)?;
        let bed = pcm(&t, &i.bed()?)?;
        assert_eq!(bed.len(), SR * 2);
        let (source, program) = cut_params(fps);
        for n in [source.start, program.start] {
            assert_ne!(n * 1000 % f, 0, "origin must not sit on a whole ms");
        }
        let p = OverwritePlan::new(
            &cut,
            TARGET,
            &incoming,
            source.start,
            source.end,
            program.start,
        )?;
        assert_eq!(p.fps(), fps);
        assert_eq!(p.program_range(), program);
        assert_eq!(p.source_range(), source);
        assert_eq!(p.target_range(), f / 2..3 * f / 2);
        assert_eq!(p.incoming_media(), &incoming);
        assert_eq!(p.target_media(), &old);
        assert_eq!(cut, before, "Preview writes nothing");

        assert!(SourceProof::verify(&t, &incoming, fps, &CANCEL).is_err());
        let src_proof = SourceProof::verify(&t, &incoming, fps, &RUN)?;
        let dst_proof = SourceProof::verify(&t, &old, fps, &RUN)?;
        assert_eq!(src_proof.frame_count(), 2 * f);
        assert_eq!(dst_proof.frame_count(), 2 * f);
        assert!(!src_proof.same_file(&dst_proof)?);
        for n in [
            source.start - 1,
            source.start,
            source.end - 1,
            source.end,
            2 * f - 1,
        ] {
            let frame = src_proof.read_frame(&t, n, &RUN)?;
            assert_eq!(
                (frame.ordinal, frame.pts, frame.tb_num, frame.tb_den),
                (n, (n * TB / f) as i64, 1, TB as u32)
            );
            assert_eq!(
                id(&frame.rgb, frame.width as usize, frame.height as usize),
                384 + n as u16
            );
        }
        assert!(src_proof
            .read_frame(&t, src_proof.frame_count(), &RUN)
            .is_err());
        let all_sources = [
            (lead.clone(), sha(lead)?),
            (old.path.clone(), sha(&old.path)?),
            (incoming.path.clone(), sha(&incoming.path)?),
            (follow.clone(), sha(follow)?),
            (i.bed()?, sha(&i.bed()?)?),
        ];

        let old_file = i.work.path().join(format!("old-{fps}.kadrs"));
        let old_mp4 = i.work.path().join(format!("before-{fps}.mp4"));
        before.save(&old_file)?;
        render(&t, &before, &old_mp4)?;
        let outcome = p.apply(&mut cut, &src_proof, &dst_proof)?;
        assert_eq!(outcome.left_id, TARGET);
        assert_eq!(outcome.replacement_id + 1, outcome.right_id);
        assert!([11, TARGET, 33, BED, 91].iter().all(|n| !([
            outcome.replacement_id,
            outcome.right_id
        ]
        .contains(n))));
        let expected_ids = [11, TARGET, outcome.replacement_id, outcome.right_id, 33];
        assert_eq!(
            cut.base.clips.iter().map(|x| x.id).collect::<Vec<_>>(),
            expected_ids
        );
        let changed = native_clock(&cut).spans()?;
        let was = native_clock(&before).spans()?;
        assert_eq!(changed[0], was[0]);
        assert_eq!(changed[4], was[2]);
        let old_left = f / 4 + 1;
        let src_left_end = old_left + (program.start - f / 2);
        let right_in = src_left_end + (source.end - source.start);
        for (s, r, source) in [
            (changed[1], f / 2..program.start, old_left..src_left_end),
            (changed[2], program.clone(), source.clone()),
            (changed[3], program.end..3 * f / 2, right_in..old_left + f),
        ] {
            assert_eq!(s.start..s.end, r);
            assert_eq!(s.source_in..s.source_out, source);
        }
        assert_eq!(
            (
                cut.base.clips[1].volume,
                cut.base.clips[2].volume,
                cut.base.clips[3].volume
            ),
            (0.65, 1., 0.65)
        );
        assert_eq!(&cut.base.clips[2].media, &incoming);
        assert_eq!(&cut.base.clips[3].media, &old);
        assert_eq!(cut.audio, before.audio);
        assert_eq!(cut.event_markers(), before.event_markers());
        assert_eq!(cut.beat_markers, before.beat_markers);
        assert_eq!((before.duration_ms(), cut.duration_ms()), (2000, 2000));
        let frozen = cut.clone();
        assert!(
            p.apply(&mut cut, &src_proof, &dst_proof).is_err(),
            "repeated old review"
        );
        assert_eq!(cut, frozen);

        let new_file = i.work.path().join(format!("new-{fps}.kadrs"));
        cut.save(&new_file)?;
        let old_json: Value = serde_json::from_slice(&fs::read(&old_file)?)?;
        let new_json: Value = serde_json::from_slice(&fs::read(&new_file)?)?;
        assert_eq!(
            new_json["version"], old_json["version"],
            "native format unchanged"
        );
        let reopened = Timeline::load(&new_file)?;
        assert_eq!(reopened, cut);
        let output = i.work.path().join(format!("after-{fps}.mp4"));
        render(&t, &reopened, &output)?;
        assert_eq!(
            exact_program_ledger(&t, &old_mp4, fps, 2 * f as usize)?,
            exact_program_ledger(&t, &output, fps, 2 * f as usize)?
        );
        let old_ids = (0..(f / 2) as u16)
            .chain(128 + old_left as u16..128 + (old_left + f) as u16)
            .chain(704..704 + (f / 2) as u16)
            .collect::<Vec<_>>();
        let mut new_ids = old_ids.clone();
        new_ids[program.start as usize..program.end as usize].copy_from_slice(
            &(384 + source.start as u16..384 + source.end as u16).collect::<Vec<_>>(),
        );
        verify_rgb_window(
            &rgb(&t, &old_mp4)?,
            &rgb(&t, &output)?,
            &program,
            &old_ids,
            &new_ids,
        );

        let old_pcm = pcm(&t, &old_mp4)?;
        let new_pcm = pcm(&t, &output)?;
        assert_eq!(old_pcm.len(), new_pcm.len());
        assert_eq!(old_pcm.len(), 96256);
        let old_truth = audio_reference(fps, &old_target, &bed, None);
        let new_truth = audio_reference(
            fps,
            &old_target,
            &bed,
            Some((program.clone(), source.start, Some(&new_target))),
        );
        let old_error = rms(&old_pcm[..2 * SR], &old_truth);
        let new_error = rms(&new_pcm[..2 * SR], &new_truth);
        assert!(
            old_error < 0.0004 && new_error < 0.0004,
            "full float PCM RMS {old_error}/{new_error}"
        );
        let q = SR / fps as usize;
        let lo = program.start as usize * q;
        let hi = program.end as usize * q;
        audio_exact_phase(&new_pcm, &new_truth, lo + 2048..hi - 2048);
        audio_exact_phase(&new_pcm, &new_truth, hi + 2048..(1.43 * SR as f64) as usize);
        audio_exact_phase(&new_pcm, &new_truth, 17_760..21_600); // A1 only, before target starts
        let outer0 = rms_range(&old_pcm, &new_pcm, 0..lo - 2048);
        let outer1 = rms_range(&old_pcm, &new_pcm, hi + 2048..2 * SR);
        assert!(
            outer0 < 0.0003 && outer1 < 0.0003,
            "outside AAC differences beyond edge guard {outer0}/{outer1}"
        );
        assert!(
            rms_range(&old_pcm, &new_pcm, lo + 2048..hi - 2048) > 0.013,
            "no actual replacement of embedded source audio"
        );
        if let Some(p) = &i.staged {
            let b = p
                .join("baseline-0.53-clean")
                .join(format!("old-native-{fps}"));
            assert_eq!(fs::read(b.with_extension("kadrs"))?, fs::read(&old_file)?);
            assert_eq!(fs::read(b.with_extension("mp4"))?, fs::read(&old_mp4)?);
        }
        for (p, s) in all_sources {
            assert_eq!(sha(&p)?, s);
        }

        if fps == 24 {
            let dest = i.work.path().join("portable-overwrite");
            let r = write_portable_copy(&cut, &dest, &RUN)?;
            assert_eq!(r.assets, 5, "target split reuses original");
            assert_eq!(verify_portable_copy(&dest, &RUN)?, r);
            let restored = Timeline::load(&r.project_file)?;
            assert_eq!(native_clock(&restored), native_clock(&cut));
            assert_eq!(restored.beat_markers, cut.beat_markers);
            assert_eq!(restored.event_markers(), cut.event_markers());
            let check = i.work.path().join("portable-output.mp4");
            render(&t, &restored, &check)?;
            assert_eq!(fs::read(&check)?, fs::read(&output)?);
        }
        eprintln!("native {fps}: target/new B {target_b}/{insert_b}, source {source:?}→Program {program:?}, {} exact physical RGB/PTS (outside raw equal), 96,256 PCM frames incl tail; edit samples [{lo},{hi}), whole RMS old/new {old_error:.8}/{new_error:.8}, exterior AAC RMS {outer0:.8}/{outer1:.8}, normalized source sample phase (±1 comparator) and A1 intact; old/current hashes {} / {}",
            2*f,sha(&old_mp4)?,sha(&output)?);
    }
    Ok(())
}

#[test]
fn exactly_one_physical_frame_silent_source_proven_eof() -> Result<()> {
    let t = MediaTools::discover()?;
    let i = Inputs::new()?;
    let fps = 24;
    let f = u64::from(fps);
    let mut cut = initial_edit(&t, &i, fps)?;
    let before = cut.clone();
    let m = t.probe(&i.path(&t, fps, Role::Silent)?)?;
    assert!(!m.has_audio);
    let p = SourceProof::verify(&t, &m, fps, &RUN)?;
    let q = SourceProof::verify(&t, target(&cut), fps, &RUN)?;
    let n = 2 * f - 1;
    let position = 3 * f / 4 + 2;
    assert_eq!(p.frame_count(), n + 1);
    let still = p.read_frame(&t, n, &RUN)?;
    assert_eq!(
        id(&still.rgb, still.width as usize, still.height as usize),
        384 + n as u16
    );
    assert!(p.read_frame(&t, n + 1, &RUN).is_err());
    let plan = OverwritePlan::new(&cut, TARGET, &m, n, n + 1, position)?;
    plan.apply(&mut cut, &p, &q)?;
    assert_eq!(cut.audio, before.audio);
    assert_eq!(cut.base.clips[2].media, m);
    let a = i.work.path().join("one-original.mp4");
    let b = i.work.path().join("one-silent.mp4");
    render(&t, &before, &a)?;
    render(&t, &cut, &b)?;
    let before_rgb = rgb(&t, &a)?;
    let after_rgb = rgb(&t, &b)?;
    let left = f / 4 + 1;
    let old = (0..(f / 2) as u16)
        .chain(128 + left as u16..128 + (left + f) as u16)
        .chain(704..704 + (f / 2) as u16)
        .collect::<Vec<_>>();
    let mut expected = old.clone();
    expected[position as usize] = 384 + n as u16;
    verify_rgb_window(
        &before_rgb,
        &after_rgb,
        &(position..position + 1),
        &old,
        &expected,
    );
    assert_eq!(
        exact_program_ledger(&t, &a, fps, 48)?,
        exact_program_ledger(&t, &b, fps, 48)?
    );
    let target_samples = exact_input_pcm(&t, &target(&before).path)?;
    let bed = pcm(&t, &i.bed()?)?;
    let truth = audio_reference(
        fps,
        &target_samples,
        &bed,
        Some((position..position + 1, n, None)),
    );
    let replaced = pcm(&t, &b)?;
    let orig = pcm(&t, &a)?;
    let lo = position as usize * 2000;
    let hi = lo + 2000;
    let error = rms(&replaced[..96000], &truth);
    let inner = rms_range(&replaced, &truth, lo + 400..hi - 400);
    assert!(
        error < 0.001 && inner < 0.001,
        "one frame silent embedded, only A1 RMS {error}/{inner}"
    );
    assert!(rms_range(&orig, &replaced, lo + 400..hi - 400) > 0.013);
    eprintln!("one frame only: verified source [{n},{}), Program [{position},{}), decoded RGB id {}; embedded removed for [{lo},{hi}) while A1 remains, independent inner PCM RMS {inner:.8}",
        n+1,position+1,384+n);
    Ok(())
}

#[test]
fn actual_noop_guards_limits_vfr_alias_stale_and_atomicity() -> Result<()> {
    let t = MediaTools::discover()?;
    let i = Inputs::new()?;
    let fps = 60;
    let before = initial_edit(&t, &i, fps)?;
    let incoming = t.probe(&i.path(&t, fps, Role::Replacement)?)?;
    let (src, prog) = cut_params(fps);
    let candidate = |state: &Timeline, m: &Media, a: u64, b: u64, c: u64| {
        OverwritePlan::new(state, TARGET, m, a, b, c)
    };
    let current = |state: &Timeline| candidate(state, &incoming, src.start, src.end, prog.start);
    let source = SourceProof::verify(&t, &incoming, fps, &RUN)?;
    let destination = SourceProof::verify(&t, target(&before), fps, &RUN)?;

    let legitimate = current(&before)?;
    for (a, b, c) in [
        (16, 16, 46),
        (32, 16, 46),
        (16, 121, 46),
        (16, 32, 30),
        (16, 32, 74),
        (16, 32, 90),
        (16, 32, u64::MAX),
    ] {
        assert!(
            candidate(&before, &incoming, a, b, c).is_err(),
            "{a},{b},{c}"
        );
    }
    assert!(candidate(&before, target(&before), src.start, src.end, prog.start).is_err());
    let mut stale_settings = before.clone();
    stale_settings.audio[0].gain = 0.66;
    let unchanged = stale_settings.clone();
    assert!(legitimate
        .apply(&mut stale_settings, &source, &destination)
        .is_err());
    assert_eq!(stale_settings, unchanged);

    let mut locked = before.clone();
    locked.set_edit_lock(Lane::V1, true)?;
    assert!(current(&locked).is_err());
    let mut sync = before.clone();
    sync.set_sync_lock(0, true)?;
    assert!(current(&sync).is_err());
    let mut no_native = before.clone();
    no_native.native_v1 = None;
    assert!(current(&no_native).is_err());
    let mut fps30 = before.clone();
    fps30.base.fps = 30;
    fps30.native_v1.as_mut().unwrap().fps = 30;
    assert!(current(&fps30).is_err());
    let mut impact = before.clone();
    impact.set_impact_pulses(vec![theme_impact()])?;
    assert!(
        current(&impact).is_err(),
        "unsupported global nonlinear pipeline"
    );
    let undetached = before.clone();
    let mut trying = before.clone();
    assert!(
        trying.detach_source_audio(TARGET, 1, 0).is_err(),
        "native linked/J/L intentionally inadmissible"
    );
    assert_eq!(trying, undetached);
    let mut unsupported = before.clone();
    unsupported.color_grades.insert(
        TARGET,
        kadrs::grade::ColorGrade {
            brightness: 0.1,
            ..Default::default()
        },
    );
    unsupported.validate()?;
    assert!(current(&unsupported).is_err(), "target-owned grade");

    let mut crowded = before.clone();
    let mut n = native_clock(&crowded).clone();
    for j in 0..4 {
        let id = 700 + j;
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
    n.apply_projection(&mut crowded)?;
    crowded.native_v1 = Some(n);
    crowded.validate()?;
    assert_eq!(native_clock(&crowded).clips.len(), 7);
    assert!(current(&crowded).is_err(), "9 pending pieces exceed cap8");
    // Pure project-budget test deliberately uses a long declared clock to
    // prove early limit, separately from physically probed short media.
    let mut budget = before.clone();
    let mut n = native_clock(&budget).clone();
    n.clips[0].source_in = 5930;
    n.clips[0].source_out = 5960;
    n.clips[1].source_in = 5990;
    n.clips[1].source_out = 6050;
    n.clips[2].source_in = 5730;
    n.clips[2].source_out = 5760;
    for c in &mut budget.base.clips {
        c.media.duration_ms = 120_000;
    }
    n.apply_projection(&mut budget)?;
    budget.native_v1 = Some(n);
    budget.validate()?;
    assert!(
        current(&budget).is_err(),
        "actual aggregate prefix exceeds 18000 after adding right split"
    );

    let vpath = i.path(&t, fps, Role::Vfr)?;
    let vfr = t.probe(&vpath)?;
    let p = clock(&t, &vpath)?.2;
    let fids = ids(&rgb(&t, &vpath)?);
    assert_eq!(fids[20], 405);
    assert_eq!(int(&p[20]["pts"])?, 42_000);
    assert!(SourceProof::verify(&t, &vfr, fps, &RUN).is_err());
    // Keep both link names on the same filesystem even in private
    // comparative mode (the original fixture can live on another mount).
    let local_target = i.work.path().join("alias-test-target.mp4");
    fs::copy(&target(&before).path, &local_target)?;
    let mut alias_state = before.clone();
    alias_state.base.clips[1].media = t.probe(&local_target)?;
    let aliased = i.work.path().join("linked-same-object.mp4");
    fs::hard_link(&local_target, &aliased)?;
    // Creating the link itself changes the inode ctime; acquire both
    // separate witnesses only after both names already exist.
    let alias_target = SourceProof::verify(&t, target(&alias_state), fps, &RUN)?;
    let alias = t.probe(&aliased)?;
    let alias_proof = SourceProof::verify(&t, &alias, fps, &RUN)?;
    assert!(alias_proof.same_file(&alias_target)?);
    let alias_plan = candidate(&alias_state, &alias, src.start, src.end, prog.start)?;
    let mut alias_attempt = alias_state.clone();
    assert!(alias_plan
        .apply(&mut alias_attempt, &alias_proof, &alias_target)
        .is_err());
    assert_eq!(alias_attempt, alias_state);
    let mut victim = before.clone();

    let replacement = i.work.path().join("selected-original.mp4");
    fs::copy(&incoming.path, &replacement)?;
    let m = t.probe(&replacement)?;
    let original_proof = SourceProof::verify(&t, &m, fps, &RUN)?;
    let staged = candidate(&before, &m, src.start, src.end, prog.start)?;
    let second = i.work.path().join("same-bytes-new-object.mp4");
    fs::copy(&replacement, &second)?;
    fs::rename(second, &replacement)?;
    assert_eq!(sha(&replacement)?, sha(&incoming.path)?);
    assert!(original_proof.revalidate(&m).is_err());
    assert!(staged
        .apply(&mut victim, &original_proof, &destination)
        .is_err());
    assert_eq!(victim, before);
    eprintln!("real VFR gap ordinal20 @42000 (barcode405), cancel/alias/stale same-byte inode; all refusals leave exact snapshot, lock/sync/grade/global Impact, range and both 8-clip/18000-prefix budgets");
    Ok(())
}
