//! Independent physical A/B and procedural stereo witness for the original
//! Transition Lab recipes. No authored source or expected pixel comes from
//! the graph renderer/preview or catalogue implementation.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    foundation::graph::{GraphNodeKind, PublishedCurveKey, PublishedField, TransitionPreset},
    media::MediaTools,
    timeline::{Timeline, TransitionKind},
    track_locks::Lane,
    transition_catalog_draft::TransitionCatalogDraft,
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

const W: usize = 160;
const H: usize = 96;
const Y: usize = W * H;
const BYTES: usize = Y + Y / 2;
const R: usize = 48_000;
const OVERLAP: u64 = 500;
const TONES: [[usize; 2]; 2] = [[383, 619], [881, 1151]];

#[derive(Clone, Copy, Debug)]
enum Geometry {
    Up,
    Left,
    Diagonal,
    Radial,
}
const SHAPES: [(Geometry, &str, f32, bool); 4] = [
    (Geometry::Up, "ember-rise", 0.095, true),
    (Geometry::Left, "edge-return", 0.140, false),
    (Geometry::Diagonal, "facet-cross", 0.055, true),
    (Geometry::Radial, "pulse-aperture", 0.195, false),
];

fn run(c: &mut Command) -> Result<Vec<u8>> {
    let o = c.output().with_context(|| format!("start {c:?}"))?;
    ensure!(
        o.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    Ok(o.stdout)
}

fn ff(t: &MediaTools) -> Command {
    let mut c = Command::new(t.ffmpeg());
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
    Ok(serde_json::from_slice(&run(Command::new(
        t.ffmpeg().with_file_name("ffprobe"),
    )
    .args(["-v", "error"])
    .args(args)
    .args(["-of", "json"])
    .arg(p))?)?)
}

fn wide_bits(right: usize, n: usize, x: usize) -> u8 {
    let b = match x / 12 {
        0 => 1,
        1 => right,
        i @ 2..=10 => (n >> (i - 2)) & 1,
        11 => 1 - right,
        _ => 0,
    };
    if b == 1 {
        208
    } else {
        38
    }
}

fn authored_y(right: usize, n: usize, x: usize, y: usize) -> u8 {
    if !(8..H - 8).contains(&y) {
        return wide_bits(right, n, x);
    }
    // Two independently moving silhouettes against different asymmetric
    // luma and chroma backgrounds. Adjacent frames need not share pixels.
    let k = (x / 11 * 7 + y / 7 * 11 + n * 3) % 29;
    if right == 0 {
        let tx = 20 + n * 3 % 100;
        if (28..58).contains(&y) && x.abs_diff(tx) < 11 {
            (109 + k) as u8
        } else {
            (44 + y / 4 + k) as u8
        }
    } else {
        let tx = 20 + n * 5 % 112;
        if (37..75).contains(&y) && x.abs_diff(tx) < 9 {
            (112 + k) as u8
        } else {
            (148 + (W - x) / 8 + k) as u8
        }
    }
}

fn author(t: &MediaTools, path: &Path, fps: usize, right: usize) -> Result<()> {
    let [fl, fr] = TONES[right];
    let audio = format!("aevalsrc=0.185*sin(2*PI*{fl}*t)|0.151*sin(2*PI*{fr}*t):s=48000:d=2");
    let r = fps.to_string();
    let mut proc = ff(t)
        .args([
            "-f", "rawvideo", "-pix_fmt", "yuv420p", "-s", "160x96", "-r", &r,
            "-i", "pipe:0", "-f", "lavfi", "-i", &audio, "-map", "0:v:0", "-map", "1:a:0",
            "-vf", "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
            "-c:v", "libx264", "-preset", "ultrafast", "-crf", "0", "-threads:v", "1",
            "-enc_time_base:v", &format!("1:{r}"), "-video_track_timescale", "120000",
            "-movie_timescale", "48000", "-c:a", "alac", "-movflags", "+write_colr"
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let feed = (|| -> Result<()> {
        let mut pipe = proc.stdin.take().context("raw video pipe")?;
        let mut frame = vec![0_u8; BYTES];
        frame[Y..Y + Y / 4].fill([116, 154][right]);
        frame[Y + Y / 4..].fill([153, 105][right]);
        for n in 0..2 * fps {
            for y in 0..H {
                for x in 0..W {
                    frame[y * W + x] = authored_y(right, n, x, y);
                }
            }
            pipe.write_all(&frame)?;
        }
        Ok(())
    })();
    let out = proc.wait_with_output()?;
    ensure!(
        out.status.success(),
        "fixture encoder: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    feed
}

fn picture(t: &MediaTools, path: &Path) -> Result<Vec<u8>> {
    run(ff(t).arg("-i").arg(path).args([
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
    ]))
}

fn audio(t: &MediaTools, path: &Path, copy: bool) -> Result<Vec<u8>> {
    let mut c = ff(t);
    c.arg("-i").arg(path).args(["-map", "0:a:0", "-vn"]);
    if copy {
        c.args(["-c:a", "copy", "-f", "adts"]);
    } else {
        c.args(["-c:a", "pcm_f32le", "-f", "f32le"]);
    }
    run(c.arg("pipe:1"))
}

fn fmt_export(fps: usize) -> ExportSettings {
    ExportSettings {
        width: W as u32,
        height: H as u32,
        fps: fps as u32,
        video_rate: VideoRate::Crf(0),
        audio_kbps: 192,
    }
}

fn clips(t: &MediaTools, dir: &Path, fps: usize) -> Result<(Timeline, u64)> {
    let a = dir.join(format!("{fps}A.mp4"));
    let b = dir.join(format!("{fps}B.mp4"));
    author(t, &a, fps, 0)?;
    author(t, &b, fps, 1)?;
    // Assert true decoded source ordinals and ticks independently of the
    // duration metadata. Our barcode reader is separate from n's writer.
    for (side, p) in [a.as_path(), b.as_path()].into_iter().enumerate() {
        let src = picture(t, p)?;
        ensure!(src.len() == BYTES * fps * 2);
        for (n, image) in src.chunks_exact(BYTES).enumerate() {
            ensure!(barcode(image) == (side, n));
        }
        let ff = probe(
            t,
            p,
            &[
                "-select_streams",
                "v:0",
                "-show_frames",
                "-show_streams",
                "-show_entries",
                "frame=pts,duration:stream=time_base",
            ],
        )?;
        ensure!(ff["streams"][0]["time_base"] == "1/120000");
        let frames = ff["frames"].as_array().context("no real source pictures")?;
        ensure!(frames.len() == fps * 2);
        let dt = (120000 / fps) as u64;
        for (n, f) in frames.iter().enumerate() {
            ensure!(num(&f["pts"])? == n as u64 * dt && num(&f["duration"])? == dt);
        }
    }
    let mut cut = Timeline::default();
    cut.base.width = W as u32;
    cut.base.height = H as u32;
    cut.base.fps = fps as u32;
    let left = cut.append_video(t.probe(&a)?)?;
    cut.append_video(t.probe(&b)?)?;
    cut.base.trim(0, 250, 1750)?;
    cut.base.trim(1, 500, 1750)?;
    cut.set_transition(left, Some((TransitionKind::Dissolve, OVERLAP)))?;
    cut.validate()?;
    Ok((cut, left))
}

fn num(v: &Value) -> Result<u64> {
    v.as_u64()
        .or_else(|| v.as_str()?.parse().ok())
        .with_context(|| format!("expected integer {v}"))
}

fn clock(t: &MediaTools, p: &Path, fps: usize) -> Result<(Value, Value)> {
    let v = probe(t,p,&["-select_streams","v:0","-show_frames","-show_streams","-show_entries",
        "frame=pts,best_effort_timestamp,duration:stream=time_base,avg_frame_rate,nb_frames,duration_ts"])?;
    let st = &v["streams"][0];
    let (tn, td) = st["time_base"]
        .as_str()
        .context("output tb")?
        .split_once('/')
        .context("output rational tb")?;
    let tn: u64 = tn.parse()?;
    let td: u64 = td.parse()?;
    let frames = v["frames"].as_array().context("output frames")?;
    ensure!(frames.len() == 9 * fps / 4 && num(&st["nb_frames"])? as usize == frames.len());
    ensure!(
        st["avg_frame_rate"] == format!("{fps}/1") && 4 * num(&st["duration_ts"])? * tn == 9 * td
    );
    for (i, frame) in frames.iter().enumerate() {
        ensure!(
            num(&frame["pts"])? * tn * fps as u64 == i as u64 * td
                && num(&frame["pts"])? == num(&frame["best_effort_timestamp"])?
        );
    }
    let a = probe(
        t,
        p,
        &[
            "-select_streams",
            "a:0",
            "-show_streams",
            "-show_packets",
            "-show_entries",
            "packet=pts,dts,duration,size:stream=time_base,duration_ts,sample_rate,channels",
        ],
    )?;
    let ast = &a["streams"][0];
    ensure!(
        ast["time_base"] == "1/48000"
            && ast["sample_rate"] == "48000"
            && ast["channels"] == 2
            && num(&ast["duration_ts"])? == 9 * R as u64 / 4
    );
    Ok((v, a))
}

fn barcode(gray: &[u8]) -> (usize, usize) {
    let bits: Vec<_> = (0..13)
        .map(|j| gray[H / 32 * W + j * 12 + 6] > 125)
        .collect();
    assert!(
        bits[0] && !bits[12] && bits[1] != bits[11],
        "physical guard {bits:?}"
    );
    let n = bits[2..11]
        .iter()
        .enumerate()
        .fold(0, |sum, (i, &b)| sum + (usize::from(b) << i));
    (usize::from(bits[1]), n)
}

fn cubic(x: f64) -> f64 {
    x * x * (3. - 2. * x)
}

fn alpha(g: Geometry, ease: bool, feather: f32, k: usize, n: usize, x: usize, y: usize) -> f64 {
    let f = f64::from(feather);
    let u = (x as f64 + 0.5) / W as f64;
    let v = (y as f64 + 0.5) / H as f64;
    let d = match g {
        Geometry::Up => 1. - v,
        Geometry::Left => 1. - u,
        Geometry::Diagonal => (u + v) / 2.,
        Geometry::Radial => ((u - 0.5) * (u - 0.5) + (v - 0.5) * (v - 0.5)).sqrt() * 2_f64.sqrt(),
    };
    let p = k as f64 / n as f64;
    let progress = if ease { cubic(p) } else { p };
    if f == 0. {
        return if progress > 0. && progress >= d {
            1.
        } else {
            0.
        };
    }
    let lo = progress - 2. * f * (1. - progress);
    let hi = progress + 2. * f * progress;
    // Distances before/after the moving softness band pick a literal A/B
    // pixel; attenuation inside it is the independent Hermite weight.
    cubic(((hi - d) / (hi - lo)).clamp(0., 1.))
}

fn tonal(pcm: &[u8], ms0: usize, ms1: usize, ch: usize, hz: usize) -> f64 {
    let a = ms0 * 48;
    let b = ms1 * 48;
    let mut c = 0.;
    let mut s = 0.;
    for i in a..b {
        let index = (i * 2 + ch) * 4;
        let x = f32::from_le_bytes(pcm[index..index + 4].try_into().unwrap()) as f64;
        let (v, u) = (i as f64 * hz as f64 * std::f64::consts::TAU / R as f64).sin_cos();
        c += x * u;
        s += x * v;
    }
    2. * c.hypot(s) / (b - a) as f64
}

fn nonquiet(p: &[u8]) -> Result<()> {
    ensure!((108_000..109_024).contains(&(p.len() / 8)));
    for j in 0..2 {
        let [a, b] = [TONES[0][j], TONES[1][j]];
        ensure!(
            tonal(p, 700, 810, j, a) > 0.1 && tonal(p, 700, 810, j, b) < 0.01,
            "no unique A {j}"
        );
        ensure!(
            tonal(p, 1200, 1300, j, a) > 0.04 && tonal(p, 1200, 1300, j, b) > 0.04,
            "not actual overlap tones {j}"
        );
        ensure!(
            tonal(p, 1850, 1960, j, b) > 0.1 && tonal(p, 1850, 1960, j, a) < 0.01,
            "no unique B {j}"
        );
    }
    Ok(())
}

fn verify_pixels(
    before: &[u8],
    after: &[u8],
    fps: usize,
    g: Geometry,
    ease: bool,
    f: f32,
) -> Result<(usize, u8)> {
    ensure!(before.len() == BYTES * 9 * fps / 4 && after.len() == before.len());
    let mut feathered = 0;
    let mut maxdiff = 0;
    let n = fps / 2;
    for (id, (a, b)) in before
        .chunks_exact(BYTES)
        .zip(after.chunks_exact(BYTES))
        .enumerate()
    {
        if !(fps..fps + n).contains(&id) {
            ensure!(
                a == b,
                "outside overlap not exact (all YUV): {fps}p {g:?} f{id}"
            );
            let wanted = if id < fps {
                (0, id + fps / 4)
            } else {
                (1, id - fps + fps / 2)
            };
            ensure!(
                barcode(b) == wanted,
                "outside overlap wrong physical frame f{id}"
            );
        } else {
            let ai = id + fps / 4;
            let bi = (id - fps) + fps / 2;
            for (i, &v) in b[..Y].iter().enumerate() {
                let (x, y) = (i % W, i / W);
                let p = alpha(g, ease, f, id - fps, n, x, y);
                let av = f64::from(authored_y(0, ai, x, y));
                let bv = f64::from(authored_y(1, bi, x, y));
                let z = av + p * (bv - av);
                let err = v.abs_diff(z.round() as u8);
                maxdiff = maxdiff.max(err);
                ensure!(err<=1,"shape {g:?} {fps}p f{id} ({x},{y}), actual {v}, predicted {z:.3}, A#{ai}={av}, B#{bi}={bv} opacity {p:.6}");
                if (0.01..0.99).contains(&p) && (av - bv).abs() > 30. {
                    feathered += 1;
                }
            }
        }
    }
    if f > 0. {
        ensure!(
            feathered > fps * 100,
            "did not witness an actual feather gradient"
        );
    }
    Ok((feathered, maxdiff))
}

fn unrelated(t: &Timeline) -> Value {
    let mut v = serde_json::to_value(t).unwrap();
    let m = v.as_object_mut().unwrap();
    m.remove("transitions");
    m.remove("transition_graphs");
    v
}

#[test]
fn authored_catalog_exact_shapes_positions_and_nonquiet_audio_24_60_120() -> Result<()> {
    let t = MediaTools::discover()?;
    let d = tempfile::tempdir()?;
    for fps in [24, 60, 120] {
        let (base, left) = clips(&t, d.path(), fps)?;
        let old = d.path().join(format!("dissolve-{fps}.mp4"));
        let settings = fmt_export(fps);
        render_with_settings(&t, &base, &old, &settings, |_| {})?;
        let old_clock = clock(&t, &old, fps)?;
        let old_p = picture(&t, &old)?;
        let old_a = audio(&t, &old, false)?;
        let compressed = audio(&t, &old, true)?;
        nonquiet(&old_a)?;
        let original = serde_json::to_vec(&base)?;
        for (i, &(g, id, f, ease)) in SHAPES.iter().enumerate() {
            let candidate = TransitionCatalogDraft::new(&base, left, id, f)?;
            ensure!(candidate.seam() == left && candidate.duration_ms() == OVERLAP);
            ensure!(candidate.preset().version == 2 && candidate.preset().published.len() == 1);
            let changed = candidate.candidate(&base)?;
            ensure!(
                serde_json::to_vec(&base)? == original,
                "candidate mutated authored state"
            );
            ensure!(unrelated(&base) == unrelated(&changed));
            ensure!(changed.duration_ms() == 2250 && changed.video_spans() == base.video_spans());
            let dst = d.path().join(format!("{fps}-{i}.mp4"));
            render_with_settings(&t, &changed, &dst, &settings, |_| {})?;
            let a = picture(&t, &dst)?;
            let witness = verify_pixels(&old_p, &a, fps, g, ease, f)?;
            ensure!(
                clock(&t, &dst, fps)? == old_clock
                    && audio(&t, &dst, false)? == old_a
                    && audio(&t, &dst, true)? == compressed,
                "{id}: clocks or stereo changed"
            );
            eprintln!("{fps} {id} exact pts+AAC packets+{} decoded stereo pairs, {} feather cells, max {} LSB rounded luma",
                old_a.len()/8,witness.0,witness.1);
            let _ = fs::remove_file(dst);
        }
        // Independent user-edited (not the builtin .055) feather. Also
        // prove a supported already-installed static Graph as predecessor.
        if fps == 24 {
            let mut static_graph = base.clone();
            static_graph.set_transition_graph(left, OVERLAP, TransitionPreset::sweep())?;
            let draft = TransitionCatalogDraft::new(&static_graph, left, "facet-cross", 0.185)?;
            let mut applied = static_graph.clone();
            draft.apply(&mut applied)?;
            let dst = d.path().join("authored .185 feather.mp4");
            render_with_settings(&t, &applied, &dst, &settings, |_| {})?;
            verify_pixels(
                &old_p,
                &picture(&t, &dst)?,
                fps,
                Geometry::Diagonal,
                true,
                0.185,
            )?;
            ensure!(audio(&t, &dst, false)? == old_a && clock(&t, &dst, fps)? == old_clock);
        }
    }
    Ok(())
}

#[test]
fn catalog_preserves_refused_states_and_older_presets_and_detects_stale_project() -> Result<()> {
    let t = MediaTools::discover()?;
    let d = tempfile::tempdir()?;
    let (base, left) = clips(&t, d.path(), 24)?;
    let stored = serde_json::to_vec(&base)?;
    let staged = TransitionCatalogDraft::new(&base, left, "edge-return", 0.15)?;
    for (recipe, f) in [
        ("not-a-recipe", 0.),
        ("edge-return", f32::NAN),
        ("edge-return", 0.26),
        ("edge-return", -0.01),
    ] {
        ensure!(TransitionCatalogDraft::new(&base, left, recipe, f).is_err());
    }
    let mut locked = base.clone();
    locked.set_edit_lock(Lane::V1, true)?;
    ensure!(TransitionCatalogDraft::new(&locked, left, "facet-cross", 0.11).is_err());
    let mut wrong = base.clone();
    wrong.base.fps = 30;
    ensure!(TransitionCatalogDraft::new(&wrong, left, "facet-cross", 0.11).is_err());
    for kind in [
        None,
        Some(TransitionKind::PerspectiveFlip),
        Some(TransitionKind::WipeLeft),
    ] {
        let mut wrong = base.clone();
        wrong.set_transition(left, kind.map(|x| (x, OVERLAP)))?;
        ensure!(TransitionCatalogDraft::new(&wrong, left, "edge-return", 0.11).is_err());
    }
    let mut stale = base.clone();
    stale.base.clips[1].volume = 0.83;
    let bytes = serde_json::to_vec(&stale)?;
    ensure!(staged.candidate(&stale).is_err() && staged.apply(&mut stale).is_err());
    ensure!(serde_json::to_vec(&stale)? == bytes);
    let presets = [TransitionPreset::sweep(), staged.preset().clone(), {
        let mut p = staged.preset().clone();
        let alias = &p.published[0];
        p.set_published_animation(
            alias.node,
            PublishedField::RevealFeather,
            Some(vec![
                PublishedCurveKey {
                    at_permille: 0,
                    value: 0.04,
                },
                PublishedCurveKey {
                    at_permille: 1000,
                    value: 0.22,
                },
            ]),
        )?;
        p
    }];
    for (i, p) in presets.iter().enumerate() {
        let wire = d
            .path()
            .join(format!("actual-preset-v{}.ktransition", i + 1));
        p.save_new(&wire)?;
        ensure!(p.version == 1 + i as u32 && &TransitionPreset::load(&wire)? == p);
        let mut live = base.clone();
        live.set_transition_graph(left, OVERLAP, p.clone())?;
        let bundle = d
            .path()
            .join(format!("actual-graph-preset-v{}.kadrs", i + 1));
        live.save(&bundle)?;
        ensure!(Timeline::load(&bundle)?.transition_graph(left) == Some(p));
        if i == 2 {
            ensure!(TransitionCatalogDraft::new(&live, left, "edge-return", 0.15).is_err());
        }
        if i == 1 {
            let node = p
                .graph
                .nodes
                .iter()
                .find(|n| n.id == p.published[0].node)
                .context("alias node")?;
            ensure!(matches!(node.kind,GraphNodeKind::Reveal{feather,..} if feather==0.15));
        }
    }
    ensure!(serde_json::to_vec(&base)? == stored);
    Ok(())
}
