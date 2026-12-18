//! Independent integer waveform oracle driven by actual composed Program
//! RGBA8, not authored source Y' or a UI screenshot. Separate sequential
//! FFmpeg physical-index decode + FFprobe ledger; no production seek in
//! the oracle. Default tests author their own original picture and PCM.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    catalog_portable::{verify_portable_copy, write_portable_copy},
    compose,
    grade::ColorGrade,
    media::{command, MediaTools},
    model::Clip,
    program_scope::{from_rgba, Waveform},
    timeline::{Overlay, Timeline, Title},
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::AtomicBool,
    time::Instant,
};
use tempfile::{tempdir, TempDir};

const SW: usize = 320;
const SH: usize = 180;
const SR: usize = 48_000;
const FULL: (u32, u32) = (704, 396);
const DRAFT: (u32, u32) = (512, 288);
static ALIVE: AtomicBool = AtomicBool::new(false);

fn checked(c: &mut Command) -> Result<Output> {
    let o = c.output().with_context(|| format!("{c:?}"))?;
    ensure!(
        o.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    Ok(o)
}
fn ff(t: &MediaTools) -> Command {
    let mut c = command(t.ffmpeg());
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
fn ffprobe(t: &MediaTools, p: &Path, args: &[&str]) -> Result<Value> {
    let near = t.ffmpeg().with_file_name("ffprobe");
    let bin = if near.is_file() {
        near.as_path()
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
    if let Some(x) = v.as_i64() {
        Ok(x)
    } else {
        Ok(v.as_str().context("no integer FFprobe field")?.parse()?)
    }
}

#[derive(Clone, Copy, Debug)]
enum Role {
    Bars,
    Grade,
    Overlay,
}
impl Role {
    fn name(self) -> &'static str {
        match self {
            Self::Bars => "bars",
            Self::Grade => "grade",
            Self::Overlay => "overlay",
        }
    }
    fn base(self) -> u16 {
        match self {
            Self::Bars => 0,
            Self::Grade => 256,
            Self::Overlay => 512,
        }
    }
    fn audio(self) -> Option<(u32, u32)> {
        match self {
            Self::Bars => Some((431, 547)),
            Self::Grade => Some((761, 907)),
            Self::Overlay => None,
        }
    }
    fn cols(self) -> [[u8; 3]; 8] {
        match self {
            Self::Bars => [
                [247, 10, 12],
                [11, 247, 14],
                [11, 16, 246],
                [29, 32, 30],
                [239, 240, 235],
                [126, 125, 128],
                [222, 210, 11],
                [104, 199, 204],
            ],
            Self::Grade => [
                [192, 24, 140],
                [22, 214, 169],
                [167, 30, 216],
                [23, 138, 225],
                [202, 149, 21],
                [43, 117, 127],
                [246, 101, 23],
                [33, 38, 45],
            ],
            Self::Overlay => [
                [229, 234, 38],
                [244, 46, 116],
                [228, 232, 33],
                [232, 50, 114],
                [232, 239, 45],
                [229, 40, 123],
                [232, 230, 21],
                [235, 35, 112],
            ],
        }
    }
}
fn fill(p: &mut [u8], x: usize, y: usize, w: usize, h: usize, rgb: [u8; 3]) {
    for yy in y..y + h {
        for xx in x..x + w {
            let i = 3 * (yy * SW + xx);
            p[i..i + 3].copy_from_slice(&rgb);
        }
    }
}
fn author(t: &MediaTools, p: &Path, scratch: &Path, rate: u32, role: Role) -> Result<()> {
    let rgb = scratch.join("authored-source.rgb");
    let audio = scratch.join("authored-source.pcm");
    let mut writer = BufWriter::new(File::create(&rgb)?);
    let colors = role.cols();
    for y in 0..rate {
        let n = y as usize;
        let mut a = vec![0; SW * SH * 3];
        for (b, c) in colors.into_iter().enumerate() {
            fill(&mut a, 40 * b, 0, 40, SH, c);
        }
        fill(&mut a, (n * 11 + 13) % 289, 45, 26, 21, [181, 121, 65]);
        fill(&mut a, 8, 146, 272, 22, [35, 36, 39]);
        let b = role.base() + y as u16;
        for j in 0..12 {
            let on = j == 0 || (j != 11 && (b & (1 << (j - 1))) != 0);
            let v = if on { 248 } else { 13 };
            fill(&mut a, 16 + j * 22, 149, 16, 16, [v; 3]);
        }
        writer.write_all(&a)?;
    }
    writer.flush()?;
    drop(writer);
    let mut cmd = ff(t);
    cmd.args([
        "-f",
        "rawvideo",
        "-pixel_format",
        "rgb24",
        "-video_size",
        "320x180",
        "-framerate",
    ])
    .arg(rate.to_string())
    .arg("-i")
    .arg(rgb);
    if let Some((l, r)) = role.audio() {
        let mut p = BufWriter::new(File::create(&audio)?);
        for i in 0..SR {
            let s = i as f64 / SR as f64;
            let g = (s / 0.018).min((1. - s) / 0.019).min(1.);
            for (ch, f) in [l, r].into_iter().enumerate() {
                let v = (g
                    * (if ch == 0 { 3500. } else { 2700. })
                    * (std::f64::consts::TAU * f64::from(f) * s + 0.12 * ch as f64).sin())
                .round() as i16;
                p.write_all(&v.to_le_bytes())?;
            }
        }
        p.flush()?;
        drop(p);
        cmd.args(["-f", "s16le", "-ar", "48000", "-ac", "2", "-i"])
            .arg(audio);
    }
    cmd.args([
        "-map",
        "0:v:0",
        "-vf",
        "scale=out_color_matrix=bt709,format=yuv420p,setsar=1",
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "10",
        "-threads:v",
        "1",
        "-bf",
        "2",
        "-x264-params",
        "b-adapt=0:scenecut=0",
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-color_range",
        "tv",
        "-video_track_timescale",
        "120000",
        "-movie_timescale",
        "48000",
        "-enc_time_base:v",
    ])
    .arg(format!("1:{rate}"))
    .args(["-fps_mode", "passthrough", "-movflags", "+faststart"]);
    if role.audio().is_some() {
        cmd.args(["-map", "1:a:0", "-c:a", "aac", "-b:a", "160k"]);
    }
    checked(cmd.arg(p))?;
    Ok(())
}
struct Inputs {
    tmp: TempDir,
    baseline: Option<PathBuf>,
}
impl Inputs {
    fn new() -> Result<Self> {
        let baseline = std::env::var_os("KADRS56_QA_ROOT").map(PathBuf::from);
        if let Some(p) = &baseline {
            assert_eq!(
                p,
                &std::env::current_dir()?.join("kadrs-v56-release/independent")
            );
        }
        Ok(Self {
            tmp: tempdir()?,
            baseline,
        })
    }
    fn media(&self, t: &MediaTools, r: u32, role: Role) -> Result<PathBuf> {
        let name = format!("{}-{r}.mp4", role.name());
        if let Some(root) = &self.baseline {
            return Ok(root.join("media").join(name).canonicalize()?);
        }
        let p = self.tmp.path().join(name);
        if !p.exists() {
            author(t, &p, self.tmp.path(), r, role)?;
        }
        Ok(p)
    }
}
fn build(t: &MediaTools, paths: &[PathBuf; 3], fps: u32) -> Result<Timeline> {
    let mut t0 = Timeline::default();
    t0.base.width = 800;
    t0.base.height = 450;
    t0.base.fps = fps;
    for (p, id, start) in [(&paths[0], 11, 250), (&paths[1], 22, 500)] {
        let media = t.probe(p)?;
        assert!(media.has_audio);
        t0.base.clips.push(Clip {
            id,
            media,
            in_ms: start,
            out_ms: start + 500,
            blur_frames: 0,
            volume: 0.8,
        });
    }
    t0.set_gap_before(22, 250)?;
    t0.set_color_grade(
        22,
        ColorGrade {
            brightness: 0.13,
            contrast: 1.15,
            saturation: 0.62,
            gamma: 1.0,
        },
    )?;
    let media = t.probe(&paths[2])?;
    assert!(!media.has_audio);
    t0.overlays.push(Overlay {
        id: 40,
        media,
        in_ms: 100,
        out_ms: 350,
        start_ms: 875,
        x: 0.56,
        y: 0.12,
        width: 0.28,
        opacity: 0.85,
    });
    t0.overlay_tracks.insert(40, 0);
    t0.titles.push(Title {
        id: 41,
        text: "ВОЛНА".into(),
        start_ms: 875,
        end_ms: 1125,
        x: 0.10,
        y: 0.49,
        size: 0.12,
        color: [250, 247, 230],
    });
    t0.validate()?;
    Ok(t0)
}

fn frames(
    t: &MediaTools,
    p: &Path,
    ordinals: &[u64],
    w: u32,
    h: u32,
) -> Result<BTreeMap<u64, Vec<u8>>> {
    assert!(!ordinals.is_empty() && ordinals.windows(2).all(|v| v[0] < v[1]));
    let query = ordinals
        .iter()
        .map(|i| format!(r"eq(n\,{i})"))
        .collect::<Vec<_>>()
        .join("+");
    // No seek. Every preceding physical frame passes through the actual
    // FFmpeg decoder (including B frames); select by independent raw n.
    let filter = format!("select={query},scale={w}:{h}:flags=bilinear,setsar=1,format=rgba");
    let data = checked(ff(t).arg("-i").arg(p).args([
        "-map",
        "0:v:0",
        "-an",
        "-vf",
        &filter,
        "-enc_time_base",
        "filter",
        "-fps_mode",
        "passthrough",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "-",
    ]))?
    .stdout;
    let n = 4 * w as usize * h as usize;
    assert_eq!(data.len(), n * ordinals.len());
    Ok(ordinals
        .iter()
        .copied()
        .zip(data.chunks_exact(n).map(Vec::from))
        .collect())
}

fn barcode(p: &[u8], w: u32, h: u32) -> u16 {
    let code = (0..12)
        .map(|j| {
            let x = (24 + 22 * j) * w as usize / SW;
            let y = 156 * h as usize / SH;
            let off = 4 * (y * w as usize + x);
            let z = &p[off..off + 4];
            assert_eq!(z[3], 255);
            assert!(
                z[..3].iter().all(|n| *n > 155) || z[..3].iter().all(|n| *n < 111),
                "inexact physical barcode bit {j}: {z:?}"
            );
            z[0] >= 128
        })
        .collect::<Vec<_>>();
    assert!(code[0]);
    assert!(!code[11]);
    (1..=10).map(|j| u16::from(code[j]) << (j - 1)).sum()
}
fn raw_physical_clock(t: &MediaTools, p: &Path, r: u32, n: usize) -> Result<(Vec<i64>, usize)> {
    let a = ffprobe(
        t,
        p,
        &[
            "-select_streams",
            "v:0",
            "-show_streams",
            "-show_frames",
            "-show_entries",
            "stream=time_base:frame=pts,best_effort_timestamp,duration,pict_type",
        ],
    )?;
    let (a0, b0) = a["streams"][0]["time_base"]
        .as_str()
        .and_then(|v| v.split_once('/'))
        .context("no physical clock")?;
    let (a0, b0) = (a0.parse::<i64>()?, b0.parse::<i64>()?);
    let all = a["frames"].as_array().context("no physical raster rows")?;
    assert_eq!(all.len(), n);
    let b = all.iter().filter(|p| p["pict_type"] == "B").count();
    let mut res = vec![];
    for (i, v) in all.iter().enumerate() {
        let timestamp = int(&v["pts"])?;
        assert_eq!(timestamp, int(&v["best_effort_timestamp"])?);
        assert_eq!(timestamp * a0 * i64::from(r), i as i64 * b0);
        assert_eq!(int(&v["duration"])? * a0 * i64::from(r), b0);
        res.push(timestamp);
    }
    Ok((res, b))
}
fn output_audio(t: &MediaTools, p: &Path, r: u32, n: usize) -> Result<(Vec<u8>, Vec<i64>)> {
    let val=ffprobe(t,p,&["-select_streams","a:0","-show_streams","-show_frames",
        "-show_entries","stream=start_pts,codec_name,sample_rate,channels,time_base,duration_ts:frame=pts,nb_samples"])?;
    let a = &val["streams"][0];
    assert_eq!(a["codec_name"], "aac");
    assert_eq!(a["sample_rate"], "48000");
    assert_eq!(a["channels"], 2);
    assert_eq!(a["time_base"], "1/48000");
    assert_eq!(int(&a["start_pts"])?, 0);
    assert_eq!(int(&a["duration_ts"])?, (n * (SR / r as usize)) as i64);
    let mut pts = vec![];
    for (i, v) in val["frames"].as_array().unwrap().iter().enumerate() {
        let p = int(&v["pts"])?;
        assert_eq!(p, 1024 * i as i64);
        assert_eq!(int(&v["nb_samples"])?, 1024);
        pts.push(p);
    }
    let pcm = checked(ff(t).arg("-i").arg(p).args([
        "-vn",
        "-map",
        "0:a:0",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "-",
    ]))?
    .stdout;
    assert_eq!(pcm.len(), pts.len() * 1024 * 4);
    Ok((pcm, pts))
}
fn dft(pcm: &[u8], range: std::ops::Range<usize>, channel: usize, hz: u32) -> f64 {
    let (a, b) = pcm[range.start * 4..range.end * 4]
        .chunks_exact(4)
        .enumerate()
        .fold((0., 0.), |(a, b), (i, row)| {
            let s = f64::from(i16::from_le_bytes([row[channel * 2], row[channel * 2 + 1]]));
            let phase = std::f64::consts::TAU * f64::from(hz) * i as f64 / SR as f64;
            (a + s * phase.cos(), b + s * phase.sin())
        });
    2. * a.hypot(b) / range.len() as f64
}

#[derive(Debug)]
struct Oracle {
    columns: usize,
    counts: Vec<u32>,
    peak: u32,
}
fn levels(p: &[u8], w: usize, h: usize) -> Oracle {
    assert_eq!(p.len(), w * h * 4);
    let c = w.min(160);
    let mut by_column = vec![[0u32; 256]; c];
    for (i, counts) in by_column.iter_mut().enumerate() {
        // Invert the allowed x-to-bin mapping first, independently of the
        // product's forward mapping. Visits entire interval of every row.
        let lo = (i * w).div_ceil(c);
        let hi = ((i + 1) * w).div_ceil(c);
        assert!(lo < hi);
        for y in 0..h {
            for px in p[4 * (y * w + lo)..4 * (y * w + hi)].chunks_exact(4) {
                assert_eq!(px[3], 255);
                // Quotient/remainder separate half-up rule.
                let dot =
                    2126 * u32::from(px[0]) + 7152 * u32::from(px[1]) + 722 * u32::from(px[2]);
                let gray = (dot / 10_000) + u32::from(dot % 10_000 * 2 >= 10_000);
                counts[gray as usize] += 1;
            }
        }
    }
    let counts = (0..256)
        .flat_map(|level| by_column.iter().map(move |column| column[level]))
        .collect::<Vec<_>>();
    for (i, row) in by_column.iter().enumerate() {
        assert_eq!(
            row.iter().sum::<u32>() as usize,
            h * (((i + 1) * w).div_ceil(c) - (i * w).div_ceil(c))
        );
    }
    Oracle {
        columns: c,
        peak: *counts.iter().max().unwrap(),
        counts,
    }
}
fn equals_histogram(witness: &Waveform, a: &Oracle, w: u32, h: u32) {
    assert_eq!(witness.columns(), a.columns);
    assert_eq!(witness.pixels(), w * h);
    assert_eq!(witness.peak(), a.peak);
    assert_eq!(witness.counts().len(), a.counts.len());
    assert!(
        witness.counts() == a.counts,
        "at least one independently computed waveform cell differs"
    );
    for (i, count) in a.counts.iter().enumerate() {
        assert_eq!(
            witness.count_at(i % a.columns, (i / a.columns) as u8),
            Some(*count)
        );
    }
    assert!(witness.count_at(a.columns, 0).is_none());
}

fn regime(fps: u32, n: u64) -> Option<u16> {
    let f = u64::from(fps);
    if n < f / 2 {
        Some((f / 4 + n) as u16)
    } else if n < 3 * f / 4 {
        None
    } else {
        Some((256 + f / 2 + n - 3 * f / 4) as u16)
    }
}
fn diff_in(a: &[u8], b: &[u8], w: u32, h: u32, area: [f64; 4]) -> usize {
    let [x1, y1, x2, y2] = area;
    let (x1, x2) = ((x1 * f64::from(w)) as usize, (x2 * f64::from(w)) as usize);
    let (y1, y2) = ((y1 * f64::from(h)) as usize, (y2 * f64::from(h)) as usize);
    (y1..y2)
        .map(|y| {
            (x1..x2)
                .filter(|&x| {
                    let at = 4 * (y * w as usize + x);
                    a[at..at + 3]
                        .iter()
                        .zip(&b[at..at + 3])
                        .any(|(l, r)| l.abs_diff(*r) > 20)
                })
                .count()
        })
        .sum()
}

#[test]
fn independent_integer_extremes_sparse_placement_and_remainder_columns() -> Result<()> {
    let fixed = [
        [0, 0, 0, 255],
        [255, 255, 255, 255],
        [255, 0, 0, 255],
        [0, 255, 0, 255],
        [0, 0, 255, 255],
        [91, 91, 91, 255],
        [13, 93, 217, 255],
    ];
    let actual = from_rgba(7, 1, &fixed.as_flattened())?;
    for (x, v) in [0, 255, 54, 182, 18, 91, 85].into_iter().enumerate() {
        assert_eq!(actual.count_at(x, v), Some(1));
    }
    let (w, h) = (163, 7);
    let mut bytes = vec![0u8; w * h * 4];
    for (n, r) in bytes.chunks_exact_mut(4).enumerate() {
        let i = if n % 67 == 0 {
            1
        } else if n % 47 == 0 {
            3
        } else if n % 3 == 0 {
            2
        } else {
            0
        };
        r.copy_from_slice(&fixed[i]);
    }
    let answer = levels(&bytes, w, h);
    let v = from_rgba(w as u32, h as u32, &bytes)?;
    equals_histogram(&v, &answer, w as u32, h as u32);
    bytes[3] = 100;
    assert!(from_rgba(w as u32, h as u32, &bytes).is_err());
    assert!(from_rgba(w as u32, h as u32, &bytes[4..]).is_err());
    assert!(from_rgba(721, 1, &[255u8; 721 * 4]).is_err());
    Ok(())
}

fn stats(times: &mut [u128]) -> [u128; 3] {
    times.sort_unstable();
    [
        times[times.len() / 2],
        times[(95 * times.len()).div_ceil(100) - 1],
        *times.last().unwrap(),
    ]
}
#[test]
fn actual_portable_full_draft_24_60_120_all_cells_audio_and_render_bytes() -> Result<()> {
    let t = MediaTools::discover()?;
    let i = Inputs::new()?;
    let mut seek = vec![];
    let mut tally = vec![];
    for fps in [24, 60, 120] {
        let f = u64::from(fps);
        let total = 5 * f / 4;
        let paths = [
            i.media(&t, fps, Role::Bars)?,
            i.media(&t, fps, Role::Grade)?,
            i.media(&t, fps, Role::Overlay)?,
        ];
        let mut originals = vec![];
        for (p, role) in paths.iter().zip([Role::Bars, Role::Grade, Role::Overlay]) {
            let (_, b) = raw_physical_clock(&t, p, fps, fps as usize)?;
            assert!(b > 0);
            // Independent source ID boxes are ungraded here. Their
            // code is checked again physically after the Program effects.
            for (n, frame) in frames(&t, p, &[0, f / 4, f / 2, f - 1], SW as u32, SH as u32)? {
                assert_eq!(
                    barcode(&frame, SW as u32, SH as u32),
                    role.base() + n as u16
                );
            }
            originals.push(sha(p)?);
        }
        let author = build(&t, &paths, fps)?;
        assert_eq!(
            (author.base.width, author.base.height, author.base.fps),
            (800, 450, fps)
        );
        let stored = i.tmp.path().join(format!("untouched-{fps}.kadrs"));
        author.save(&stored)?;
        let serialized = fs::read(&stored)?;
        if let Some(p) = &i.baseline {
            assert!(
                serialized
                    == fs::read(
                        p.join("baseline-0.55")
                            .join(format!("original-{fps}.kadrs"))
                    )?
            );
        }

        let dest = i.tmp.path().join(format!("portable-{fps}"));
        let receipt = write_portable_copy(&author, &dest, &ALIVE)?;
        assert_eq!(receipt.assets, 3);
        assert_eq!(verify_portable_copy(&dest, &ALIVE)?, receipt);
        let working = Timeline::load(&receipt.project_file)?;
        let original_working = working.clone();
        let portable_file = fs::read(&receipt.project_file)?;
        let mut sample_ord = [
            0,
            f / 4,
            f / 2 - 1,
            f / 2,
            3 * f / 4 - 1,
            3 * f / 4,
            f - 1,
            f,
            f + 1,
            total - 1,
        ]
        .to_vec();
        sample_ord.sort_unstable();
        sample_ord.dedup();

        let mut full_audio = None;
        let mut full_rgb_count = 0;
        let mut full_cells = None;
        for (layout, view, grid) in [("full", FULL, (800, 450)), ("draft", DRAFT, DRAFT)] {
            let mut project = working.clone();
            project.base.width = grid.0;
            project.base.height = grid.1;
            let out = i.tmp.path().join(format!("{layout}-{fps}.mp4"));
            compose::render(&t, &project, &out, |_| {})?;
            let before_scope_bytes = fs::read(&out)?;
            if let Some(p) = &i.baseline {
                let old = p.join("baseline-0.55").join(format!("{layout}-{fps}.mp4"));
                assert!(
                    fs::read(old)? == before_scope_bytes,
                    "legacy .55 {layout}/{fps} changed"
                );
            }
            let (ticks, _) = raw_physical_clock(&t, &out, fps, total as usize)?;
            let (media, clock) = t.probe_baked_program(&out, fps)?;
            assert_eq!(clock.fps(), fps);
            assert_eq!(clock.frames(), total);
            assert_eq!(ticks.len(), clock.frames() as usize);
            assert!(t
                .preview_baked_program_frame(&media, clock, total, view.0, view.1)
                .is_err());

            let oracle_frames = frames(&t, &out, &sample_ord, view.0, view.1)?;
            let mut checked_cells = 0usize;
            let mut distinct = 0usize;
            for (ordinal, oracle) in &oracle_frames {
                let start = Instant::now();
                let got = t.preview_baked_program_frame(&media, clock, *ordinal, view.0, view.1)?;
                seek.push(start.elapsed().as_micros());
                assert!(
                    got == *oracle,
                    "baked Program ordinal {ordinal} physical RGBA disagrees in {layout}/{fps}"
                );
                if let Some(code) = regime(fps, *ordinal) {
                    assert_eq!(barcode(oracle, view.0, view.1), code);
                } else {
                    // Baked H.264/scaling can leave 1–2 RGB codes in a
                    // few pixels of the black gap; the integer oracle still
                    // uses each actual code, never clamps them as a scope.
                    assert!(
                        oracle
                            .chunks_exact(4)
                            .all(|r| r[3] == 255 && r[..3].iter().all(|v| *v <= 3)),
                        "black gap must be baked, not eye-layout black ({layout}/{fps}/{ordinal})"
                    );
                }
                let q = levels(oracle, view.0 as usize, view.1 as usize);
                let start = Instant::now();
                let found = from_rgba(view.0, view.1, &got)?;
                tally.push(start.elapsed().as_micros());
                equals_histogram(&found, &q, view.0, view.1);
                checked_cells += q.counts.len();
                if regime(fps, *ordinal).is_none() {
                    assert_eq!(q.counts.iter().skip(2 * q.columns).sum::<u32>(), 0);
                    assert!(
                        q.counts[..q.columns].iter().sum::<u32>() * 100 >= 99 * view.0 * view.1
                    );
                } else {
                    assert!(q.counts.iter().filter(|v| **v > 0).count() > 250);
                }
                if *ordinal == f / 4 {
                    distinct = q.counts.iter().filter(|v| **v > 0).count();
                    if layout == "full" {
                        full_cells = Some(q.counts.clone());
                    } else {
                        assert_ne!(full_cells.as_ref().unwrap(), &q.counts);
                    }
                }
            }
            let (pcm, pcm_pts) = output_audio(&t, &out, fps, total as usize)?;
            let left = dft(&pcm, 8640..17280, 0, 431);
            let right = dft(&pcm, 8640..17280, 1, 547);
            let later_l = dft(&pcm, 44_000..51_000, 0, 761);
            let later_r = dft(&pcm, 44_000..51_000, 1, 907);
            let gap_rms = (pcm[26_400 * 4..33_600 * 4]
                .chunks_exact(2)
                .map(|v| f64::from(i16::from_le_bytes([v[0], v[1]])).powi(2))
                .sum::<f64>()
                / (2. * 7200.))
                .sqrt();
            assert!(
                left > 2000. && right > 1500. && later_l > 1300. && later_r > 950.,
                "unexpected actual stereo {left}/{right}/{later_l}/{later_r}"
            );
            assert!(gap_rms < 3., "quiet physical extent gap {gap_rms}");
            let audio_decoded = pcm.len() / 4;
            let ap = pcm_pts.len();
            if layout == "full" {
                full_audio = Some((pcm, pcm_pts));
                full_rgb_count = oracle_frames.len();
            } else {
                assert!(
                    full_audio.as_ref().unwrap() == &(pcm, pcm_pts),
                    "preview scale changed stereo samples or integer PTS"
                );
            }
            assert!(
                fs::read(&out)? == before_scope_bytes,
                "scope writes the baked frame source"
            );
            assert_eq!(
                fs::read(&receipt.project_file)?,
                portable_file,
                "scope writes project"
            );
            eprintln!("physical {fps}/{layout} {:?} grid {:?}, full PTS {total}, {} stopped RGBA byte exact, {checked_cells} scope cells, {distinct} occupied bars cells, stereo {audio_decoded} frames incl tail/{ap} AAC pts, quiet RMS {gap_rms:.5}, file {}",
                view,grid,oracle_frames.len(),sha(&out)?);
            if fps == 24 && layout == "full" {
                // An actual no-foreground negative, preserving the same
                // color grade, isolates title and overlay visually.
                let mut no_fg = project.clone();
                no_fg.titles.clear();
                no_fg.overlays.clear();
                no_fg.overlay_tracks.clear();
                let forgone = i.tmp.path().join("no-fg.mp4");
                compose::render(&t, &no_fg, &forgone, |_| {})?;
                let non = frames(&t, &forgone, &[f], view.0, view.1)?;
                let shown = &oracle_frames[&f];
                let absent = &non[&f];
                let title = diff_in(shown, absent, view.0, view.1, [0.10, 0.49, 0.40, 0.68]);
                let overlay = diff_in(shown, absent, view.0, view.1, [0.57, 0.13, 0.83, 0.39]);
                assert!(
                    title > 100 && overlay > 2000,
                    "title/overlay did not really composite {title}/{overlay}"
                );
                no_fg.color_grades.clear();
                let bare = i.tmp.path().join("no-grade.mp4");
                compose::render(&t, &no_fg, &bare, |_| {})?;
                let raw = frames(&t, &bare, &[f], view.0, view.1)?;
                let count = diff_in(absent, &raw[&f], view.0, view.1, [0.05, 0.05, 0.95, 0.90]);
                assert!(count > 40_000, "no actual color grade {count}");
                eprintln!("independent 24 Full same physical ordinal {f}: remove title+overlay changes region pixels {title}/{overlay}; remove grade only {count}");
            }
        }
        assert_eq!(full_rgb_count, sample_ord.len());
        // Actual ordinary project export after all live-like still/scope
        // reads. Compare separately authored before bytes; function has no
        // projection/display impact.
        let after = i.tmp.path().join(format!("export-after-scope-{fps}.mp4"));
        compose::render(&t, &working, &after, |_| {})?;
        assert!(fs::read(after)? == fs::read(i.tmp.path().join(format!("full-{fps}.mp4")))?);
        assert_eq!(working, original_working);
        assert_eq!(author.base.fps, fps);
        assert_eq!(fs::read(&stored)?, serialized);
        assert_eq!(fs::read(&receipt.project_file)?, portable_file);
        for (p, hash) in paths.iter().zip(originals) {
            assert_eq!(sha(p)?, hash);
        }
    }
    eprintln!("independent direct APIs on measured stopped profiles, warm seek median/p95/max µs {:?}; separate waveform median/p95/max µs {:?} (not app/GUI)",stats(&mut seek),stats(&mut tally));
    Ok(())
}
