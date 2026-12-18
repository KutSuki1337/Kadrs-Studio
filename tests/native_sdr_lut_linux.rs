//! Independent exact Native V1 + SDR LUT integration. Own procedural .57
//! RGB/PCM authoring helpers are reused here with new canonical one-frame
//! trims, first/end frames, two blank gaps, strict wire and stale tests.
//! Derives expected picture identities and final PCM from emitted streams.
#![cfg(target_os = "linux")]
use anyhow::{ensure, Context, Result};
use kadrs::{
    catalog_portable::{verify_portable_copy, write_portable_copy},
    compose,
    export_settings::{ExportSettings, VideoRate},
    media::{command, MediaTools},
    native_v1::{NativeClip, NativeV1},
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
fn exact_pcm_clock(t: &MediaTools, p: &Path, expected: i64) -> Result<Vec<u8>> {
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
            && i(&m["duration_ts"])? == expected,
        "{m}"
    );
    let mut at = -1024;
    for pkt in packets {
        ensure!(i(&pkt["pts"])? == at, "{pkt}");
        at += i(&pkt["duration"])?;
    }
    ensure!(at == expected, "{at}");
    let raw = pcm(t, p)?;
    ensure!(
        raw.len() >= expected as usize * 4 && raw.iter().any(|&v| v != 0),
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
fn ids(frames: &[u8]) -> Result<Vec<i64>> {
    ensure!(frames.len() % RGB_BYTES == 0);
    frames
        .chunks_exact(RGB_BYTES)
        .map(|frame| {
            if frame.iter().all(|&c| c <= 2) {
                return Ok(-1);
            }
            let lum = |j: usize| at(frame, 13 + j * 12, 83)[2];
            ensure!(lum(0) > 172 && lum(11) < 80, "physical contrast guards");
            Ok((1..=10).map(|j| i64::from(lum(j) > 127) << (j - 1)).sum())
        })
        .collect()
}
fn export(t: &MediaTools, p: &Timeline, d: &Path) -> Result<()> {
    let mut opt = ExportSettings::from_timeline(p);
    opt.video_rate = VideoRate::Crf(0);
    compose::render_with_settings(t, p, d, &opt, |_| ())
}

/// Expected entry-point fixture with independently constructed offsets:
/// a first, last, or strictly intermediate single source frame.
fn window(fps: u32) -> u64 {
    match fps {
        24 => 0,
        60 => 74,
        120 => 91,
        _ => 17,
    }
}

fn native(t: &MediaTools, fps: u32, sources: [&Path; 3]) -> Result<(Timeline, Vec<i64>, usize)> {
    let mut p = Timeline::default();
    p.base.width = W as u32;
    p.base.height = H as u32;
    p.base.fps = fps;
    let n = u64::from(fps);
    let mid = window(fps);
    let left = (3_u64, 3 + n / 4);
    let right = (n / 2 + 1, n * 5 / 4 - 1);
    let g1 = n / 30 + 2;
    let g2 = n / 24 + 1;
    let mut clips = Vec::new();
    for (i, (span, gap)) in [(left, 0), ((mid, mid + 1), g1), (right, g2)]
        .into_iter()
        .enumerate()
    {
        let id = p.append_video(t.probe(sources[i])?)?;
        p.base.clips.last_mut().unwrap().volume = 0.7;
        clips.push(NativeClip {
            id,
            gap,
            source_in: span.0,
            source_out: span.1,
        });
    }
    let sidecar = NativeV1 { fps, clips };
    sidecar.apply_projection(&mut p)?;
    p.native_v1 = Some(sidecar);
    p.validate()?;
    let mut expected = (left.0..left.1).map(|n| n as i64).collect::<Vec<_>>();
    expected.extend([-1].repeat(g1 as usize));
    let target = expected.len();
    expected.push(mid as i64);
    expected.extend([-1].repeat(g2 as usize));
    expected.extend((right.0..right.1).map(|n| n as i64));
    Ok((p, expected, target))
}

fn app(p: &Timeline, cube: &CubeLut, strength: u8) -> SdrLutApplication {
    SdrLutApplication {
        clip_id: p.base.clips[1].id,
        cube: cube.clone(),
        strength,
    }
}

#[test]
fn native_exact_24_60_120_first_last_non_grid_physical_A_B() -> Result<()> {
    let t = MediaTools::discover()?;
    let tmp = tempdir()?;
    let own_cube = tmp.path().join("prism-native-58.cube");
    fs::write(&own_cube, cube_text(false))?;
    let cube = CubeLut::read(&own_cube)?;
    let identity = CubeLut::parse(cube_text(true).as_bytes())?;
    for fps in [24, 60, 120] {
        let d = tmp.path().join(fps.to_string());
        fs::create_dir(&d)?;
        let path = author(&t, &d, fps, "strict-original", Metadata::Good)?;
        let bytes = fs::read(&path)?;
        let (original, want_ids, target) = native(&t, fps, [&path, &path, &path])?;
        let total = want_ids.len();
        let audio_pairs = total as i64 * 48_000 / i64::from(fps);
        let id = original.base.clips[1].id;
        let s = original
            .sdr_lut_native_span(id)?
            .context("authoritative exact sidecar span")?;
        ensure!(
            [s.start, s.end, s.source_in, s.source_out]
                == [
                    target as u64,
                    target as u64 + 1,
                    window(fps),
                    window(fps) + 1
                ]
        );
        if fps == 120 {
            let shadow = &original.base.clips[1];
            ensure!(
                shadow.in_ms == 758
                    && shadow.in_ms * 120 % 1000 != 0
                    && shadow.out_ms * 120 % 1000 != 0
            );
        }

        let orig_file = d.join("pure-native-v18.kadrs");
        original.save(&orig_file)?;
        ensure!(serde_json::from_slice::<Value>(&fs::read(&orig_file)?)?["version"] == 18);
        let base = d.join("pure-native-v18.mp4");
        export(&t, &original, &base)?;
        let baseline_file = fs::read(&base)?;
        video_pts(&t, &base, u64::from(fps), fps, total)?;
        let base_yuv = yuv(&t, &base)?;
        let base_pcm = exact_pcm_clock(&t, &base, audio_pairs)?;
        ensure!(ids(&rgb(&t, &base)?)? == want_ids);
        let source = rgb(&t, &path)?;
        let source_exact = &source[usize::try_from(window(fps))? * RGB_BYTES..][..RGB_BYTES];
        let mut scene = original.clone();
        for (lut, amount, label) in [(&identity, 100, "identity"), (&cube, 0, "zero")] {
            scene.set_v1_sdr_lut(Some(app(&original, lut, amount)))?;
            compose::verify_sdr_lut_clip(&t, &scene, id, &RUN)?;
            let f = d.join(format!("bypass-{label}.mp4"));
            export(&t, &scene, &f)?;
            ensure!(
                fs::read(&f)? == baseline_file,
                "{fps}: {label} changed old native bytes"
            );
        }

        for strength in [37, 100] {
            scene.set_v1_sdr_lut(Some(app(&original, &cube, strength)))?;
            compose::verify_sdr_lut_clip(&t, &scene, id, &RUN)?;
            let file = d.join(format!("{fps}-active-{strength}.mp4"));
            export(&t, &scene, &file)?;
            video_pts(&t, &file, u64::from(fps), fps, total)?;
            ensure!(
                exact_pcm_clock(&t, &file, audio_pairs)? == base_pcm,
                "{fps}/{strength} changed actual decoded AAC PCM"
            );
            let cur_yuv = yuv(&t, &file)?;
            ensure!(base_yuv.len() == cur_yuv.len() && cur_yuv.len() == total * YUV_BYTES);
            let changed = base_yuv
                .chunks_exact(YUV_BYTES)
                .zip(cur_yuv.chunks_exact(YUV_BYTES))
                .enumerate()
                .filter_map(|(i, (before, after))| (before != after).then_some(i))
                .collect::<Vec<_>>();
            ensure!(
                changed == [target],
                "{fps}/{strength} changed physical frames: {changed:?}"
            );
            let cur_rgb = rgb(&t, &file)?;
            ensure!(
                ids(&cur_rgb)? == want_ids,
                "{fps}/{strength} source ids, neighbor or blank gap changed"
            );
            let actual = &cur_rgb[target * RGB_BYTES..][..RGB_BYTES];
            let mut worst = 0;
            for y in [18, 49] {
                for x in [19, 59, 99, 139] {
                    let probe = expect(at(source_exact, x, y), strength);
                    let real = at(actual, x, y);
                    worst = worst.max(
                        (0..3)
                            .map(|k| u8::abs_diff(probe[k], real[k]))
                            .max()
                            .unwrap(),
                    );
                }
            }
            ensure!(
                worst <= 4,
                "{fps}/{strength} max {worst} RGB8 codes on decoded flat source tiles"
            );
            println!("{fps}p {strength}% affected only program #{} source #{} (target ms shadow {:?}), max {worst} RGB8, unchanged actual audio/clock/gaps",
                target,window(fps),(original.base.clips[1].in_ms,original.base.clips[1].out_ms));
            if strength == 100 {
                let p = d.join("with-native-lut-v36.kadrs");
                scene.save(&p)?;
                let wire: Value = serde_json::from_slice(&fs::read(&p)?)?;
                ensure!(wire["version"] == 36 && wire["timeline"]["native_v1"]["fps"] == fps);
                let reopened = Timeline::load(&p)?;
                ensure!(
                    reopened.native_v1 == original.native_v1
                        && reopened.v1_sdr_lut == scene.v1_sdr_lut
                );
                let write_invalid =
                    |mut candidate: Value, ver: u32, name: &str| -> Result<PathBuf> {
                        candidate["version"] = Value::from(ver);
                        let bad = d.join(name);
                        fs::write(&bad, serde_json::to_vec(&candidate)?)?;
                        Ok(bad)
                    };
                let mismatch = write_invalid(wire.clone(), 35, "older-false-label.kadrs")?;
                ensure!(
                    Timeline::load(&mismatch).is_err(),
                    "v35 wrongly accepted both scopes"
                );
                let mut only = wire.clone();
                only["timeline"]
                    .as_object_mut()
                    .unwrap()
                    .remove("v1_sdr_lut");
                ensure!(
                    Timeline::load(&write_invalid(only, 36, "v36-without-lut.kadrs")?).is_err()
                );
                let mut only = wire.clone();
                only["timeline"]
                    .as_object_mut()
                    .unwrap()
                    .remove("native_v1");
                ensure!(
                    Timeline::load(&write_invalid(only, 36, "v36-without-native.kadrs")?).is_err()
                );
                let mut wrong = wire;
                wrong["timeline"]["base"]["clips"][1]["in_ms"] =
                    Value::from(original.base.clips[1].in_ms + 1);
                ensure!(
                    Timeline::load(&write_invalid(wrong, 36, "wrong-compat-shadow.kadrs")?)
                        .is_err()
                );
                if fps == 120 {
                    let stage = d.join("portable");
                    let receipt = write_portable_copy(&scene, &stage, &RUN)?;
                    verify_portable_copy(&stage, &RUN)?;
                    let moved = d.join("native-portable-moved");
                    fs::rename(&stage, &moved)?;
                    let hidden = d.join("source-absent.mp4");
                    let cube_hidden = tmp.path().join("cube-absent");
                    fs::rename(&path, &hidden)?;
                    fs::rename(&own_cube, &cube_hidden)?;
                    let checked = (|| -> Result<()> {
                        ensure!(!path.exists() && !own_cube.exists());
                        let v =
                            Timeline::load(&moved.join(receipt.project_file.file_name().unwrap()))?;
                        ensure!(
                            v.v1_sdr_lut == scene.v1_sdr_lut && v.native_v1 == original.native_v1
                        );
                        let res = moved.join("native-v36-render.mp4");
                        export(&t, &v, &res)?;
                        ensure!(fs::read(&res)? == fs::read(&file)?);
                        Ok(())
                    })();
                    fs::rename(hidden, &path)?;
                    fs::rename(cube_hidden, &own_cube)?;
                    checked?;
                }
                scene.set_v1_sdr_lut(None)?;
                let clear = d.join("cleared-native-v18.kadrs");
                scene.save(&clear)?;
                ensure!(serde_json::from_slice::<Value>(&fs::read(&clear)?)?["version"] == 18);
            }
        }
        ensure!(fs::read(&path)? == bytes);
    }
    Ok(())
}

#[test]
fn strict_30_untagged_and_same_extent_source_swap_refuse_no_partial_output() -> Result<()> {
    let t = MediaTools::discover()?;
    let d = tempdir()?;
    let cube = CubeLut::parse(cube_text(false).as_bytes())?;
    let good30 = author(&t, d.path(), 30, "thirty", Metadata::Good)?;
    let (mut legacy30, _, _) = native(&t, 30, [&good30, &good30, &good30])?;
    let oldbytes = serde_json::to_vec(&legacy30)?;
    let candidate = app(&legacy30, &cube, 100);
    ensure!(
        legacy30.set_v1_sdr_lut(Some(candidate)).is_err()
            && serde_json::to_vec(&legacy30)? == oldbytes
    );
    let good = author(&t, d.path(), 24, "strict24", Metadata::Good)?;
    let bad = author(&t, d.path(), 24, "matrix-only", Metadata::Absent)?;
    let (mut reject, _, _) = native(&t, 24, [&good, &bad, &good])?;
    let bound = app(&reject, &cube, 100);
    let scope = bound.clip_id;
    reject.set_v1_sdr_lut(Some(bound))?;
    ensure!(compose::verify_sdr_lut_clip(&t, &reject, scope, &RUN).is_err());
    let absent = d.path().join("must-not-publish-untagged.mp4");
    ensure!(export(&t, &reject, &absent).is_err() && !absent.exists());

    let stable = d.path().join("visually-equivalent-source.mp4");
    let replacement = d.path().join("same-size-other-identity.mp4");
    let mut b = fs::read(&good)?;
    b.extend_from_slice(b"\0\0\0\x14freeQA58-ORIG__!");
    fs::write(&stable, &b)?;
    *b.last_mut().context("inert free box")? = b'?';
    fs::write(&replacement, &b)?;
    ensure!(fs::metadata(&stable)?.len() == fs::metadata(&replacement)?.len());
    ensure!(ids(&rgb(&t, &stable)?)? == ids(&rgb(&t, &replacement)?)?);
    ensure!(pcm(&t, &stable)? == pcm(&t, &replacement)?);
    let (mut verified, _, _) = native(&t, 24, [&good, &stable, &good])?;
    let bind = app(&verified, &cube, 100);
    let id = bind.clip_id;
    verified.set_v1_sdr_lut(Some(bind))?;
    compose::verify_sdr_lut_clip(&t, &verified, id, &RUN)?;
    let before = serde_json::to_vec(&verified)?;
    let out = d.path().join("must-not-publish-swap.mp4");
    let saved_source = d.path().join("moved-at-progress-before-spool.mp4");
    let mut swap = None;
    let result = compose::render_with_settings(
        &t,
        &verified,
        &out,
        &ExportSettings::from_timeline(&verified),
        |progress| {
            if progress == 0. && swap.is_none() {
                swap = Some(
                    fs::rename(&stable, &saved_source)
                        .and_then(|()| fs::rename(&replacement, &stable)),
                );
            }
        },
    );
    swap.context("didn't reach physical preparation-time replacement")??;
    let refusal = result.expect_err("stale same-length source published!");
    ensure!(
        !out.exists() && serde_json::to_vec(&verified)? == before,
        "published/mutated stale source"
    );
    println!(
        "Stale after proof refused (equal file extent and same RGB/PCM), no output: {refusal:#}"
    );
    Ok(())
}
