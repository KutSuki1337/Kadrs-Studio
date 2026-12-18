//! Original-file SDR LUT cross-check, deliberately independent of the renderer's
//! extraction/seek, pixel math, and A/V clock implementation. No third-party media.
#![cfg(target_os = "linux")]
use anyhow::{bail, ensure, Context, Result};
use kadrs::{
    catalog_portable::{verify_portable_copy, write_portable_copy},
    compose,
    export_settings::{ExportSettings, VideoRate},
    media::{command, MediaTools},
    sdr_lut::CubeLut,
    sdr_lut_model::SdrLutApplication,
    timeline::Timeline,
    track_locks::Lane,
};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::AtomicBool,
};
use tempfile::tempdir;

const W: usize = 160;
const H: usize = 96;
const SRC: u64 = 120_000;
const SR: u64 = 48_000;
const RGB_BYTES: usize = W * H * 3;
const YUV_BYTES: usize = W * H * 3 / 2;
static RUN: AtomicBool = AtomicBool::new(false);

fn checked(c: &mut Command) -> Result<Output> {
    let output = c.output().with_context(|| format!("{c:?}"))?;
    ensure!(
        output.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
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

fn probe(t: &MediaTools, p: &Path, args: &[&str]) -> Result<Value> {
    let own = t.ffmpeg().with_file_name("ffprobe");
    let bin = if own.is_file() {
        own.as_path()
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

fn i(v: &Value) -> Result<i64> {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .with_context(|| format!("expected physical integer, got {v}"))
}

fn cell(r: f64, g: f64, b: f64) -> [f64; 3] {
    [
        0.06 + 0.47 * r + 0.15 * g + 0.14 * g * b,
        0.12 + 0.39 * g + 0.22 * b + 0.18 * r * b,
        0.10 + 0.55 * b + 0.19 * r + 0.13 * r * g,
    ]
}

fn cube_text(identity: bool) -> String {
    let mut s = String::from(
        "TITLE \"Original Prism Cells\"\nLUT_3D_SIZE 3\nDOMAIN_MIN 0 0 0\nDOMAIN_MAX 1 1 1\n",
    );
    for b in 0..3 {
        for g in 0..3 {
            for r in 0..3 {
                let rgb = [r as f64 / 2., g as f64 / 2., b as f64 / 2.];
                let result = if identity {
                    rgb
                } else {
                    cell(rgb[0], rgb[1], rgb[2])
                };
                s.push_str(&format!(
                    "{:.8} {:.8} {:.8}\n",
                    result[0], result[1], result[2]
                ));
            }
        }
    }
    s
}

/// Mathematical independent barycentric sum; detects red-fastest order,
/// quantized lattice nodes, axis swaps, channel cross coupling and mid-strength.
fn expect(pixel: [u8; 3], percent: u8) -> [u8; 3] {
    let pos = pixel.map(|v| f64::from(v) * 2. / 255.);
    let base = pos.map(|v| v.floor().min(1.));
    let alpha = std::array::from_fn::<_, 3, _>(|k| pos[k] - base[k]);
    let mut out = [0.; 3];
    for dz in 0..=1 {
        for dy in 0..=1 {
            for dx in 0..=1 {
                let q = [dx, dy, dz];
                let p = std::array::from_fn::<_, 3, _>(|k| (base[k] + f64::from(q[k])) / 2.);
                let weight: f64 = (0..3)
                    .map(|k| if q[k] == 0 { 1. - alpha[k] } else { alpha[k] })
                    .product();
                for (k, n) in cell(p[0], p[1], p[2]).into_iter().enumerate() {
                    out[k] += weight * (n * 65535.).round() / 65535.;
                }
            }
        }
    }
    std::array::from_fn(|k| {
        ((f64::from(pixel[k]) * f64::from(100 - percent) + out[k] * 255. * f64::from(percent))
            / 100.)
            .round()
            .clamp(0., 255.) as u8
    })
}

#[derive(Clone, Copy)]
enum Metadata {
    Good,
    Absent,
    Pq,
    Full,
    Depth,
}
fn author(t: &MediaTools, dir: &Path, fps: u32, name: &str, tag: Metadata) -> Result<PathBuf> {
    let raw = dir.join(format!("{name}.rgb"));
    let snd = dir.join(format!("{name}.pcm"));
    let dst = dir.join(format!("{name}.mp4"));
    let colors = [
        [225, 40, 61],
        [21, 223, 61],
        [53, 65, 221],
        [213, 177, 23],
        [80, 151, 174],
        [183, 75, 121],
        [209, 226, 233],
        [54, 57, 63],
    ];
    let mut out = BufWriter::new(File::create(&raw)?);
    for f in 0..(fps * 5 / 4) {
        for y in 0..H {
            for x in 0..W {
                let mut p = colors[(y / 35).min(1) * 4 + x / 40];
                if (64..70).contains(&y) && (x + usize::try_from(f)? * 3) % 89 < 11 {
                    p = [232, 137, 36];
                }
                if (76..92).contains(&y) {
                    let j = (x.saturating_sub(8)) / 12;
                    let rem = x.saturating_sub(8) % 12;
                    let one = j == 0 || (1..=10).contains(&j) && (f >> (j - 1)) & 1 != 0;
                    let code = if one && x >= 8 && rem >= 2 && j <= 11 {
                        245
                    } else {
                        13
                    };
                    p = [code; 3];
                }
                out.write_all(&p)?;
            }
        }
    }
    out.flush()?;
    drop(out);
    let mut out = BufWriter::new(File::create(&snd)?);
    for n in 0..(SR * 5 / 4) {
        let ts = n as f64 / SR as f64;
        let env = 0.7 + 0.22 * (std::f64::consts::TAU * 5. * ts).cos();
        for hz in [349., 613.] {
            let p = (5600. * env * (std::f64::consts::TAU * hz * ts).sin()).round() as i16;
            out.write_all(&p.to_le_bytes())?;
        }
    }
    out.flush()?;
    drop(out);
    let rate = fps.to_string();
    let enc_tb = format!("1:{fps}");
    let matrix_range = if matches!(tag, Metadata::Full) {
        "pc"
    } else {
        "tv"
    };
    let range = if matches!(tag, Metadata::Full) {
        "full"
    } else {
        "limited"
    };
    let trc = if matches!(tag, Metadata::Pq) {
        "smpte2084"
    } else {
        "bt709"
    };
    let pix = if matches!(tag, Metadata::Depth) {
        "yuv420p10le"
    } else {
        "yuv420p"
    };
    let mut filters =
        format!("scale=out_color_matrix=bt709:out_range={matrix_range},format={pix},setsar=1");
    if !matches!(tag, Metadata::Absent) {
        filters.push_str(&format!(
            ",setparams=range={range}:color_primaries=bt709:color_trc={trc}:colorspace=bt709"
        ));
    }
    checked(
        ff(t)
            .args([
                "-f",
                "rawvideo",
                "-pixel_format",
                "rgb24",
                "-video_size",
                "160x96",
                "-framerate",
                &rate,
                "-i",
            ])
            .arg(&raw)
            .args(["-f", "s16le", "-ac", "2", "-ar", "48000", "-i"])
            .arg(&snd)
            .args([
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-vf",
                &filters,
                "-c:v",
                "libx264",
                "-crf",
                "13",
                "-threads:v",
                "1",
                "-bf",
                "2",
                "-x264-params",
                "b-adapt=0:scenecut=0",
                "-c:a",
                "aac",
                "-b:a",
                "160k",
                "-video_track_timescale",
                "120000",
                "-movie_timescale",
                "48000",
                "-enc_time_base:v",
                &enc_tb,
                "-fps_mode",
                "passthrough",
            ])
            .arg(&dst),
    )?;
    fs::remove_file(raw)?;
    fs::remove_file(snd)?;
    let v = probe(t, &dst, &["-select_streams", "v:0", "-show_streams"])?;
    let m = &v["streams"][0];
    ensure!(
        m["codec_name"] == "h264"
            && m["pix_fmt"]
                == (if matches!(tag, Metadata::Full) {
                    "yuvj420p"
                } else {
                    pix
                })
            && m["field_order"] == "progressive"
            && m["sample_aspect_ratio"] == "1:1"
            && m["time_base"] == "1/120000",
        "{m}"
    );
    match tag {
        Metadata::Absent => ensure!(
            !matches!(m["color_transfer"].as_str(), Some("bt709"))
                && !matches!(m["color_primaries"].as_str(), Some("bt709")),
            "{m}"
        ),
        _ => ensure!(
            m["color_space"] == "bt709"
                && m["color_primaries"] == "bt709"
                && m["color_transfer"] == trc
                && m["color_range"] == matrix_range,
            "{m}"
        ),
    }
    video_pts(t, &dst, SRC, fps, (fps * 5 / 4) as usize)?;
    Ok(dst)
}

fn video_pts(t: &MediaTools, p: &Path, base: u64, fps: u32, count: usize) -> Result<()> {
    let d = probe(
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
    ensure!(d["streams"][0]["time_base"] == format!("1/{base}"), "{d}");
    let f = d["frames"].as_array().context("decoded video frames")?;
    ensure!(f.len() == count, "{p:?}: {} != {count}", f.len());
    let dt = base / u64::from(fps);
    for (n, f) in f.iter().enumerate() {
        let pts = (n as u64 * dt) as i64;
        ensure!(
            i(&f["pts"])? == pts
                && i(&f["best_effort_timestamp"])? == pts
                && i(&f["duration"])? == dt as i64,
            "{f}"
        );
    }
    Ok(())
}

fn pcm(t: &MediaTools, p: &Path) -> Result<Vec<u8>> {
    Ok(checked(ff(t).arg("-i").arg(p).args([
        "-map",
        "0:a:0",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))?
    .stdout)
}
fn exact_pcm_clock(t: &MediaTools, p: &Path) -> Result<Vec<u8>> {
    let d = probe(
        t,
        p,
        &[
            "-select_streams",
            "a:0",
            "-show_packets",
            "-show_streams",
            "-show_entries",
            "stream=channels,sample_rate,time_base,duration_ts:packet=pts,duration",
        ],
    )?;
    let m = &d["streams"][0];
    let packets = d["packets"].as_array().context("AAC packets")?;
    ensure!(
        m["channels"] == 2
            && m["sample_rate"] == "48000"
            && m["time_base"] == "1/48000"
            && i(&m["duration_ts"])? == 60_000,
        "{m}"
    );
    let mut at = -1024;
    for pkt in packets {
        ensure!(i(&pkt["pts"])? == at, "{pkt}");
        at += i(&pkt["duration"])?;
    }
    ensure!(at == 60_000, "{at}");
    let raw = pcm(t, p)?;
    ensure!(
        raw.len() >= 60_000 * 4 && raw.iter().any(|&v| v != 0),
        "missing or silence"
    );
    Ok(raw)
}

fn rgb(t: &MediaTools, p: &Path) -> Result<Vec<u8>> {
    Ok(checked(ff(t).arg("-i").arg(p).args(["-map", "0:v:0", "-vf",
        "scale=iw:ih:flags=bilinear+accurate_rnd:in_color_matrix=bt709:in_range=tv:out_range=pc,format=rgb24",
        "-fps_mode", "passthrough", "-threads", "1", "-f", "rawvideo", "pipe:1"]))?.stdout)
}
fn yuv(t: &MediaTools, p: &Path) -> Result<Vec<u8>> {
    Ok(checked(ff(t).arg("-i").arg(p).args([
        "-map",
        "0:v:0",
        "-pix_fmt",
        "yuv420p",
        "-fps_mode",
        "passthrough",
        "-threads",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?
    .stdout)
}
fn at(frame: &[u8], x: usize, y: usize) -> [u8; 3] {
    let k = 3 * (W * y + x);
    frame[k..k + 3].try_into().unwrap()
}
fn ids(frames: &[u8]) -> Result<Vec<usize>> {
    ensure!(frames.len() % RGB_BYTES == 0);
    frames
        .chunks_exact(RGB_BYTES)
        .map(|frame| {
            let lum = |j: usize| at(frame, 13 + j * 12, 83)[2];
            ensure!(lum(0) > 172 && lum(11) < 80, "physical contrast guards");
            Ok((1..=10).map(|j| usize::from(lum(j) > 127) << (j - 1)).sum())
        })
        .collect()
}
fn scene(t: &MediaTools, path: &Path, fps: u32) -> Result<Timeline> {
    let m = t.probe(path)?;
    let mut t = Timeline::default();
    t.base.width = W as u32;
    t.base.height = H as u32;
    t.base.fps = fps;
    for (a, b) in [(750, 1000), (250, 1000), (0, 250)] {
        t.append_video(m.clone())?;
        let c = t.base.clips.last_mut().unwrap();
        c.in_ms = a;
        c.out_ms = b;
        c.volume = 0.74;
    }
    t.validate()?;
    Ok(t)
}
fn bind(t: &Timeline, lut: &CubeLut, strength: u8) -> Result<Timeline> {
    let mut p = t.clone();
    p.set_v1_sdr_lut(Some(SdrLutApplication {
        clip_id: t.base.clips[1].id,
        cube: lut.clone(),
        strength,
    }))?;
    Ok(p)
}
fn export(t: &MediaTools, p: &Timeline, d: &Path) -> Result<()> {
    let mut opt = ExportSettings::from_timeline(p);
    opt.video_rate = VideoRate::Crf(0);
    compose::render_with_settings(t, p, d, &opt, |_| ())
}

#[test]
fn real_explicit_709_lut_24_60_120_picture_clocks_and_pcm() -> Result<()> {
    let t = MediaTools::discover()?;
    let d = tempdir()?;
    let cube_path = d.path().join("original-prism.cube");
    fs::write(&cube_path, cube_text(false))?;
    let cube = CubeLut::read(&cube_path)?;
    let identity = CubeLut::parse(cube_text(true).as_bytes())?;
    ensure!(!cube.is_identity() && identity.is_identity() && cube.size() == 3);
    for fps in [24, 60, 120] {
        let sub = d.path().join(fps.to_string());
        fs::create_dir(&sub)?;
        let source = author(&t, &sub, fps, "original", Metadata::Good)?;
        let src_bytes = fs::read(&source)?;
        let old = scene(&t, &source, fps)?;
        let clear = sub.join("old-plain.mp4");
        export(&t, &old, &clear)?;
        let oldbytes = fs::read(&clear)?;
        let tr = old.base.clips[1].id;
        let ku = bind(&old, &identity, 100)?;
        compose::verify_sdr_lut_clip(&t, &ku, tr, &RUN)?;
        let zero = bind(&old, &cube, 0)?;
        compose::verify_sdr_lut_clip(&t, &zero, tr, &RUN)?;
        for (a, f) in [(&ku, "identity"), (&zero, "zero")] {
            let test = sub.join(format!("{f}.mp4"));
            export(&t, a, &test)?;
            ensure!(
                fs::read(&test)? == oldbytes,
                "{fps} {f}: not legacy byte bypass"
            );
        }
        let sample = rgb(&t, &source)?;
        let original_yuv = yuv(&t, &clear)?;
        let original_pcm = exact_pcm_clock(&t, &clear)?;
        let n = fps as usize;
        let expected_ids = (3 * n / 4..n)
            .chain(n / 4..n)
            .chain(0..n / 4)
            .collect::<Vec<_>>();
        ensure!(ids(&rgb(&t, &clear)?)? == expected_ids);
        for strength in [37, 100] {
            let p = bind(&old, &cube, strength)?;
            compose::verify_sdr_lut_clip(&t, &p, tr, &RUN)?;
            let file = sub.join(format!("strength-{strength}.mp4"));
            export(&t, &p, &file)?;
            video_pts(&t, &file, u64::from(fps), fps, 5 * n / 4)?;
            ensure!(exact_pcm_clock(&t, &file)? == original_pcm, "audio changed");
            let rv = yuv(&t, &file)?;
            let a = n / 4 * YUV_BYTES;
            let b = n * YUV_BYTES;
            ensure!(
                original_yuv[..a] == rv[..a] && original_yuv[b..] == rv[b..],
                "non-target raw YUV changed at {fps}/{strength}"
            );
            ensure!(
                original_yuv[a..b] != rv[a..b],
                "target is an unchanged placebo"
            );
            let rr = rgb(&t, &file)?;
            ensure!(
                ids(&rr)? == expected_ids,
                "source pictures shifted at {fps}/{strength}"
            );
            let mut worst = 0;
            let mut count = 0;
            for pos in [n / 4, n / 2, n * 3 / 4, n - 1] {
                let actual = &rr[pos * RGB_BYTES..][..RGB_BYTES];
                let signal = &sample[expected_ids[pos] * RGB_BYTES..][..RGB_BYTES];
                for y in [18, 49] {
                    for x in [19, 59, 99, 139] {
                        let want = expect(at(signal, x, y), strength);
                        let got = at(actual, x, y);
                        worst =
                            worst.max((0..3).map(|k| u8::abs_diff(want[k], got[k])).max().unwrap());
                        count += 1;
                    }
                }
            }
            ensure!(
                worst <= 4,
                "{fps}/{strength}: max {worst} RGB8 codes on {count} flat tile interiors"
            );
            println!("{fps}fps, strength {strength}: {count} flat witnesses, max error {worst} RGB8, exact raw exterior/PTS/PCM");

            if fps == 24 && strength == 100 {
                let proj = sub.join("saved.kadrs");
                p.save(&proj)?;
                let saved = fs::read(&proj)?;
                let wire: Value = serde_json::from_slice(&saved)?;
                ensure!(
                    wire["version"] == 35 && !String::from_utf8_lossy(&saved).contains(".cube")
                );
                ensure!(Timeline::load(&proj)?.v1_sdr_lut == p.v1_sdr_lut);
                let path = sub.join("physical-portable");
                let r = write_portable_copy(&p, &path, &RUN)?;
                verify_portable_copy(&path, &RUN)?;
                let relocated = sub.join("moved");
                fs::rename(&path, &relocated)?;
                let re = relocated.join(r.project_file.file_name().unwrap());
                let src_hidden = sub.join("original-physically-withheld.mp4");
                let cube_hidden = d.path().join("physical-lut-withheld");
                fs::rename(&source, &src_hidden)?;
                fs::rename(&cube_path, &cube_hidden)?;
                let out = sub.join("moved-render.mp4");
                let moved = (|| -> Result<()> {
                    ensure!(!source.exists() && !cube_path.exists());
                    let v = Timeline::load(&re)?;
                    ensure!(v.v1_sdr_lut == p.v1_sdr_lut);
                    export(&t, &v, &out)?;
                    ensure!(fs::read(&out)? == fs::read(&file)?);
                    Ok(())
                })();
                fs::rename(src_hidden, &source)?;
                fs::rename(cube_hidden, &cube_path)?;
                moved?;
                let mut different = ExportSettings::from_timeline(&p);
                different.fps = 60;
                let rejected = sub.join("must-not-change-fps.mp4");
                ensure!(
                    compose::render_with_settings(&t, &p, &rejected, &different, |_| ()).is_err()
                        && !rejected.exists()
                );
            }
        }
        ensure!(fs::read(&source)? == src_bytes);
    }
    Ok(())
}

#[test]
fn strict_media_preflight_and_locked_slot_refuse_without_publication() -> Result<()> {
    let t = MediaTools::discover()?;
    let home = tempdir()?;
    let d = home.path();
    let a = CubeLut::parse(cube_text(false).as_bytes())?;
    let good = d.join("real-local.cube");
    fs::write(&good, cube_text(false))?;
    let link = d.join("linked-local.cube");
    std::os::unix::fs::symlink(&good, &link)?;
    ensure!(CubeLut::read(&link).is_err());
    ensure!(CubeLut::parse(b"LUT_1D_SIZE 2\n0 0 0\n1 1 1\n").is_err());
    for (name, tag) in [
        ("missing", Metadata::Absent),
        ("true-pq-tag", Metadata::Pq),
        ("full-range", Metadata::Full),
        ("ten-bit", Metadata::Depth),
    ] {
        let bad = author(&t, d, 24, name, tag)?;
        let original = scene(&t, &bad, 24)?;
        let before = serde_json::to_vec(&original)?;
        let p = bind(&original, &a, 100)?;
        let id = p.base.clips[1].id;
        ensure!(
            compose::verify_sdr_lut_clip(&t, &p, id, &RUN).is_err(),
            "{name}: accepted unproved signal"
        );
        let absent = d.join(format!("{name}-must-not-publish.mp4"));
        if export(&t, &p, &absent).is_ok() {
            bail!("{name}: render silently accepted unsupported signal");
        }
        ensure!(!absent.exists() && serde_json::to_vec(&original)? == before);
    }
    let ok = author(&t, d, 24, "valid", Metadata::Good)?;
    let mut locked = scene(&t, &ok, 24)?;
    locked.set_edit_lock(Lane::V1, true)?;
    let before = serde_json::to_vec(&locked)?;
    let id = locked.base.clips[1].id;
    ensure!(locked
        .set_v1_sdr_lut(Some(SdrLutApplication {
            clip_id: id,
            cube: a.clone(),
            strength: 100
        }))
        .is_err());
    ensure!(serde_json::to_vec(&locked)? == before);
    let mut unsupported = scene(&t, &ok, 24)?;
    unsupported.base.fps = 25;
    let before = serde_json::to_vec(&unsupported)?;
    ensure!(unsupported
        .set_v1_sdr_lut(Some(SdrLutApplication {
            clip_id: id,
            cube: a,
            strength: 100
        }))
        .is_err());
    ensure!(serde_json::to_vec(&unsupported)? == before);
    Ok(())
}
