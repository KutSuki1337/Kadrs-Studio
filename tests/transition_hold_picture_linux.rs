//! Physical outgoing hold oracle. Independent source IDs, colour codes,
//! timebase products and selector masks, measured after real FFmpeg export.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    foundation::graph::{GraphEase, HoldRect, OutgoingHold, TransitionGraph, TransitionPreset},
    media::{command, MediaTools},
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    ops::Range,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const W: usize = 160;
const H: usize = 96;
const Y: usize = W * H;
const FRAME: usize = Y * 3 / 2;
const OVERLAP_MS: u64 = 500;
const RAILS: [(usize, usize); 2] = [(8, 4), (82, 32)];
// Rectangles' pixel coordinates below are separately authored values, not
// produced by the production projection helper. EDIT straddles the floor.
const FIRST: HoldRect = HoldRect {
    x0: 2_500,
    y0: 2_500,
    x1: 7_500,
    y1: 7_500,
};
const EDIT: HoldRect = HoldRect {
    x0: 5_013,
    y0: 1_298,
    x1: 8_749,
    y1: 6_367,
};
const FIRST_PX: (Range<usize>, Range<usize>) = (40..120, 24..72);
const EDIT_PX: (Range<usize>, Range<usize>) = (80..138, 12..60);

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut c = command(tools.ffmpeg());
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

fn authored(side_b: bool, ordinal: usize, raster: &mut [u8]) {
    // Every plane's codes lie on a step-60 lattice: our seam lengths
    // 12/30/60 divide 60, so a linear Graph's nominal A/B result is always
    // an exact integer. There is deliberately no one-codepoint allowance.
    for y in 0..H {
        for x in 0..W {
            let code = (x / 13 + 2 * (y / 7) + ordinal / 2) % 3;
            raster[y * W + x] = if side_b {
                [210, 150, 90][code]
            } else {
                [30, 90, 150][code]
            };
        }
    }
    let chroma = if side_b {
        [188 - 60 * (ordinal % 2), 68 + 60 * (ordinal % 2)]
    } else {
        [68 + 60 * (ordinal % 3), 68 + 60 * ((ordinal + 1) % 3)]
    };
    raster[Y..Y + Y / 4].fill(chroma[0] as u8);
    raster[Y + Y / 4..].fill(chroma[1] as u8);
    // Duplicate guarded 8-bit ordinal and side signature: one fully in
    // both tested masks, the other in neither. Real spatial moving pixels.
    for (x0, y0) in RAILS {
        for cell in 0..12 {
            let high = match cell {
                0 => true,
                1 => side_b,
                2..=9 => (ordinal >> (cell - 2)) & 1 != 0,
                10 => !side_b,
                _ => false,
            };
            let x = x0 + 3 * cell;
            for y in y0..y0 + 7 {
                raster[y * W + x..y * W + x + 3].fill(if high { 210 } else { 30 });
            }
        }
    }
}

fn identity(raw: &[u8], rail: (usize, usize)) -> Result<(bool, usize)> {
    let (x, y) = rail;
    let mut bits = [false; 12];
    for (i, flag) in bits.iter_mut().enumerate() {
        let v = raw[(y + 3) * W + x + i * 3 + 1];
        ensure!(
            matches!(v, 30 | 210),
            "indeterminate physical ID bit {i}: {v}"
        );
        *flag = v == 210;
    }
    ensure!(
        bits[0] && !bits[11] && bits[1] != bits[10],
        "invalid ID guards"
    );
    let id = (0..8).fold(0, |id, b| id | (usize::from(bits[b + 2]) << b));
    Ok((bits[1], id))
}

fn make_source(tools: &MediaTools, path: &Path, fps: usize, side_b: bool) -> Result<()> {
    let mut child = ffmpeg(tools)
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            "160x96",
        ])
        .arg("-framerate")
        .arg(fps.to_string())
        .args([
            // Mark raw samples as already limited to avoid range inference
            // followed by a conversion to our identical output tag.
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-i",
            "pipe:0",
            "-an",
            "-vf",
            // Tag the frame itself as well as the encoder/container: with
            // setsar alone, x264 can inherit unknown primaries and transfer.
            "setsar=1,setparams=range=limited:colorspace=bt709:color_primaries=bt709:color_trc=bt709",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-qp",
            "0",
            "-bf",
            "0",
            "-threads:v",
            "1",
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-color_trc",
            "bt709",
            "-color_primaries",
            "bt709",
            "-movflags",
            "+write_colr",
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
        let mut frame = vec![0; FRAME];
        for i in 0..2 * fps {
            authored(side_b, i, &mut frame);
            writer.write_all(&frame)?;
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
    if let Some(n) = v.as_str() {
        Ok(n.parse()?)
    } else {
        Ok(i128::from(v.as_i64().context("expected FFprobe integer")?))
    }
}

fn physical_clock(tools: &MediaTools, path: &Path, fps: usize, frames: usize) -> Result<Value> {
    let bin = tools.ffmpeg().with_file_name("ffprobe");
    let bin = if bin.is_file() {
        bin.as_path()
    } else {
        Path::new("ffprobe")
    };
    let get = |flag, fields| -> Result<Value> {
        Ok(serde_json::from_slice(&read_output(
            command(bin)
                .args(["-v", "error", "-select_streams", "v:0", flag])
                .args(["-show_entries", fields, "-of", "json"])
                .arg(path),
        )?)?)
    };
    let s = get(
        "-show_streams",
        "stream=time_base,r_frame_rate,avg_frame_rate,duration_ts,nb_frames,width,height,start_pts,codec_name,pix_fmt,color_range,color_space,color_transfer,color_primaries,field_order,sample_aspect_ratio",
    )?;
    let v = &s["streams"][0];
    ensure!(
        int(&v["width"])? == W as i128
            && int(&v["height"])? == H as i128
            && int(&v["nb_frames"])? == frames as i128
            && int(&v["start_pts"])? == 0
            && v["r_frame_rate"] == format!("{fps}/1")
            && v["avg_frame_rate"] == format!("{fps}/1"),
        "stream is not the expected {frames} physical {fps}p pictures: {path:?} {v}"
    );
    let (a, b) = v["time_base"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("stream time base")?;
    let (a, b) = (a.parse::<i128>()?, b.parse::<i128>()?);
    ensure!(a > 0 && b > 0 && int(&v["duration_ts"])? * a * fps as i128 == frames as i128 * b);
    let fs = get("-show_frames", "frame=pts,best_effort_timestamp")?;
    let fs = fs["frames"].as_array().context("decoded frame PTS")?;
    let ps = get("-show_packets", "packet=pts,duration")?;
    let ps = ps["packets"].as_array().context("packet PTS")?;
    ensure!(fs.len() == frames && ps.len() == frames);
    let mut pts = ps
        .iter()
        .map(|p| {
            ensure!(int(&p["duration"])? * a * fps as i128 == b);
            int(&p["pts"])
        })
        .collect::<Result<Vec<_>>>()?;
    pts.sort_unstable();
    for (n, (f, p)) in fs.iter().zip(pts).enumerate() {
        for t in [int(&f["pts"])?, int(&f["best_effort_timestamp"])?, p] {
            ensure!(
                t * a * fps as i128 == n as i128 * b,
                "{path:?}: {fps}p ordinal {n}, observed {t}×{a}/{b}"
            );
        }
    }
    Ok(v.clone())
}

fn picture(tools: &MediaTools, path: &Path, frames: usize) -> Result<Vec<u8>> {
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
    ensure!(v.len() == FRAME * frames, "short/excess raw {path:?}");
    Ok(v)
}

fn source(tools: &MediaTools, path: &Path, fps: usize, b: bool) -> Result<Vec<u8>> {
    make_source(tools, path, fps, b)?;
    let v = physical_clock(tools, path, fps, 2 * fps)?;
    for (k, expected) in [
        ("codec_name", "h264"),
        ("pix_fmt", "yuv420p"),
        ("color_range", "tv"),
        ("color_space", "bt709"),
        ("color_transfer", "bt709"),
        ("color_primaries", "bt709"),
        ("field_order", "progressive"),
        ("sample_aspect_ratio", "1:1"),
    ] {
        ensure!(v[k] == expected, "source {path:?} profile {k}: {}", v[k]);
    }
    let p = picture(tools, path, 2 * fps)?;
    let mut oracle = vec![0; FRAME];
    for (i, f) in p.chunks_exact(FRAME).enumerate() {
        authored(b, i, &mut oracle);
        ensure!(
            f == oracle && identity(f, RAILS[0])? == (b, i) && identity(f, RAILS[1])? == (b, i)
        );
    }
    Ok(p)
}

fn baseline_preset() -> Result<TransitionPreset> {
    let mut p = TransitionPreset::twin_drift();
    p.name = "Physical outgoing hold control".into();
    p.graph = TransitionGraph::crossfade(GraphEase::Linear);
    p.graph.version = 1;
    p.validate()?;
    Ok(p)
}

fn get(raw: &[u8], n: usize) -> &[u8] {
    &raw[n * FRAME..(n + 1) * FRAME]
}

fn verify_ordinary(baseline: &[u8], a: &[u8], b: &[u8], fps: usize) -> Result<()> {
    let seam = fps / 2;
    for (n, actual) in baseline.chunks_exact(FRAME).enumerate() {
        if n <= seam {
            let expected = n + fps / 4;
            ensure!(identity(actual, RAILS[0])? == (false, expected));
            ensure!(
                actual == get(a, expected),
                "{fps}p #{n}: support before/at seam differs from original A"
            );
        } else if n >= fps {
            // B trim IN and Program overlap start both .5s.
            ensure!(identity(actual, RAILS[0])? == (true, n));
            ensure!(
                actual == get(b, n),
                "{fps}p #{n}: B after overlap not physically paired"
            );
        } else {
            let k = n - seam;
            for (p, (&left, &right)) in get(a, n + fps / 4).iter().zip(get(b, n)).enumerate() {
                let numerator = usize::from(left) * (seam - k) + usize::from(right) * k;
                ensure!(
                    numerator % seam == 0,
                    "oracle must not be near codec rounding ties"
                );
                let want = (numerator / seam) as u8;
                ensure!(
                    actual[p] == want,
                    "{fps}p ordinary A/B #{n} byte {p}: {} != physical A {left} / B {right} weighted at {k}/{seam} -> {want}",
                    actual[p]
                );
            }
        }
    }
    Ok(())
}

fn verify_hold(
    ordinary: &[u8],
    held: &[u8],
    donor: &[u8],
    fps: usize,
    rect: (Range<usize>, Range<usize>),
) -> Result<[usize; 3]> {
    let mut changed = [0; 3];
    let seam = fps / 2;
    let pool = (seam + 1)..(fps - 1);
    ensure!(pool.len() == seam - 2);
    for (n, (base, got)) in ordinary
        .chunks_exact(FRAME)
        .zip(held.chunks_exact(FRAME))
        .enumerate()
    {
        if !pool.contains(&n) {
            ensure!(
                got == base,
                "{fps}p #{n}: entire picture before/after hold or first/last overlap guard changed"
            );
            continue;
        }
        ensure!(
            identity(got, RAILS[1])? == (false, 3 * fps / 4),
            "{fps}p #{n}: held emitter is not first original A overlap picture"
        );
        let mut y_changed = false;
        for (plane, (start, width, height, pitch)) in [
            (0, W, H, 1),
            (Y, W / 2, H / 2, 2),
            (Y + Y / 4, W / 2, H / 2, 2),
        ]
        .into_iter()
        .enumerate()
        {
            for y in 0..height {
                for x in 0..width {
                    let p = start + y * width + x;
                    // Coordinates are of native planes, no viewer RGB
                    // upsampling. All rectangle edges are even on luma.
                    let inside = rect.0.contains(&(pitch * x)) && rect.1.contains(&(pitch * y));
                    let expected = if inside { donor[p] } else { base[p] };
                    ensure!(
                        got[p] == expected,
                        "{fps}p #{n}, plane {plane} ({x},{y}) in hold rect={inside}: {} != {expected} (ordinary {}, immutable A {})",
                        got[p], base[p], donor[p]
                    );
                    if got[p] != base[p] {
                        changed[plane] += 1;
                        y_changed |= plane == 0;
                    }
                }
            }
        }
        ensure!(y_changed, "{fps}p #{n}: no physical change inside hold");
    }
    ensure!(
        changed.iter().all(|&n| n > 0),
        "need changed Y/Cb/Cr: {changed:?}"
    );
    Ok(changed)
}

#[test]
fn outgoing_hold_tracks_one_physical_a_picture_and_preserves_every_native_mask_exterior(
) -> Result<()> {
    let tools = MediaTools::discover().context("stock FFmpeg/FFprobe required")?;
    let d = tempfile::tempdir()?;
    for fps in [24_usize, 60, 120] {
        let ap = d.path().join(format!("A-{fps}.mp4"));
        let bp = d.path().join(format!("B-{fps}.mp4"));
        let a = source(&tools, &ap, fps, false)?;
        let b = source(&tools, &bp, fps, true)?;
        let mut ordinary = Timeline::default();
        ordinary.base.width = W as u32;
        ordinary.base.height = H as u32;
        ordinary.base.fps = fps as u32;
        let seam = ordinary.append_video(tools.probe(&ap)?)?;
        ordinary.append_video(tools.probe(&bp)?)?;
        ordinary.base.trim(0, 250, 1_250)?;
        ordinary.base.trim(1, 500, 1_500)?;
        let p = baseline_preset()?;
        ordinary.set_transition_graph(seam, OVERLAP_MS, p.clone())?;
        ensure!(ordinary.duration_ms() == 1_500);
        let mut h = p.clone();
        h.set_outgoing_hold(Some(OutgoingHold::FirstOverlapA { rect: FIRST }))?;
        ensure!(h.version == 6);
        let mut initial = ordinary.clone();
        initial.set_transition_graph(seam, OVERLAP_MS, h.clone())?;
        h.set_outgoing_hold(Some(OutgoingHold::FirstOverlapA { rect: EDIT }))?;
        let mut edited = initial.clone();
        edited.set_transition_graph(seam, OVERLAP_MS, h.clone())?;
        ensure!(
            initial.video_spans() == ordinary.video_spans()
                && edited.video_spans() == ordinary.video_spans()
        );

        if fps == 60 {
            let file = d.path().join("hold edit reopened.kadrs");
            edited.save(&file)?;
            let wire: Value = serde_json::from_slice(&fs::read(&file)?)?;
            ensure!(wire["version"] == 56 && wire["timeline"].is_object());
            edited = Timeline::load(&file)?;
            ensure!(edited.transition_graph(seam) == Some(&h));
        }
        h.set_outgoing_hold(None)?;
        ensure!(h == p);
        let mut cleared = edited.clone();
        cleared.set_transition_graph(seam, OVERLAP_MS, h)?;
        ensure!(cleared.transition_graph(seam) == ordinary.transition_graph(seam));

        let cfg = ExportSettings {
            width: W as u32,
            height: H as u32,
            fps: fps as u32,
            video_rate: VideoRate::Crf(0),
            audio_kbps: 96,
        };
        let render = |name, timeline: &Timeline| {
            let output = d.path().join(format!("{name}-{fps}.mp4"));
            render_with_settings(&tools, timeline, &output, &cfg, |_| {})
                .with_context(|| format!("{fps}p {name} export"))?;
            Ok::<PathBuf, anyhow::Error>(output)
        };
        let p0 = render("ordinary", &ordinary)?;
        let p1 = render("hold", &initial)?;
        let p2 = render("hold-edit", &edited)?;
        let p3 = render("cleared", &cleared)?;
        ensure!(
            fs::read(&p0)? == fs::read(&p3)?,
            "{fps}p: clear failed old whole-file identity"
        );

        let n = 3 * fps / 2;
        let v0 = physical_clock(&tools, &p0, fps, n)?;
        for path in [&p1, &p2] {
            let v = physical_clock(&tools, path, fps, n)?;
            for k in [
                "pix_fmt",
                "color_range",
                "color_space",
                "color_primaries",
                "color_transfer",
            ] {
                ensure!(v[k] == v0[k], "{fps}p hold changed output signal tag {k}");
            }
        }
        let bl = picture(&tools, &p0, n)?;
        verify_ordinary(&bl, &a, &b, fps)?;
        let witness = get(&a, 3 * fps / 4);
        ensure!(get(&bl, fps / 2) == witness);
        let x = verify_hold(&bl, &picture(&tools, &p1, n)?, witness, fps, FIRST_PX)?;
        let y = verify_hold(&bl, &picture(&tools, &p2, n)?, witness, fps, EDIT_PX)?;
        if fps == 24 {
            let wrong_fps = ExportSettings { fps: 30, ..cfg };
            let bad = d.path().join("no cross-rate hold.mp4");
            ensure!(
                render_with_settings(&tools, &initial, &bad, &wrong_fps, |_| {}).is_err()
                    && !bad.exists(),
                "active hold silently rendered at an unsupported effective rate"
            );
        }
        eprintln!(
            "{fps}p all {n} frame/packet positions exact; held A#{} only across [{}..{}), changed Y/Cb/Cr={x:?}, edited={y:?}; 2 guards, full exterior and clear byte-exact",
            3 * fps / 4,
            fps / 2 + 1,
            fps - 1
        );
    }
    Ok(())
}
