//! Lead independent, physical FFmpeg fixture. Shape and key math are calculated
//! in this oracle without calling any corresponding production helper.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::{render_with_settings, verify_pip_chroma_source},
    effects::{Mask, MaskShape, VisualFx},
    export_settings::{ExportSettings, VideoRate},
    media::{command, MediaTools},
    pip_chroma::PipChromaKey,
    timeline::{Overlay, Timeline},
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const W: usize = 192;
const H: usize = 112;
const FW: usize = 96;
const FH: usize = 48;
const SX: usize = 48;
const SY: usize = 28;
const LEN: usize = W * H * 3 / 2;
const ID: u64 = 199;
const RGB: [u8; 3] = [42, 186, 72];
const SOFT: [u8; 3] = [42, 132, 72];
const INTACT: [u8; 3] = [219, 49, 69];
const SET: PipChromaKey = PipChromaKey {
    clip_id: ID,
    rgb: RGB,
    threshold_milli: 38,
    softness_milli: 176,
};
const RECT: Mask = Mask {
    shape: MaskShape::Rectangle,
    center_x: 0.5,
    center_y: 0.5,
    width: 0.75,
    height: 0.75,
    feather: 0.5,
    invert: false,
};

fn ff(t: &MediaTools) -> Command {
    let mut c = command(t.ffmpeg());
    c.args(["-v", "error", "-nostdin", "-filter_threads", "1"]);
    c
}
fn good(c: &mut Command) -> Result<Vec<u8>> {
    let x = c.output().with_context(|| format!("Launch {c:?}"))?;
    ensure!(
        x.status.success(),
        "{c:?} {}",
        String::from_utf8_lossy(&x.stderr)
    );
    Ok(x.stdout)
}

// BT.709 limited legal 8-bit samples generated independently of RGB decode.
fn coded(rgb: [u8; 3]) -> [u8; 3] {
    let [r, g, b] = rgb.map(|x| f64::from(x) / 255.);
    let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    [
        (16. + 219. * y).round() as u8,
        (128. + 224. * (b - y) / 1.8556).round() as u8,
        (128. + 224. * (r - y) / 1.5748).round() as u8,
    ]
}
fn source_alpha_byte(rgb: [u8; 3]) -> u32 {
    let [y, u, v] = coded(rgb);
    let (y, u, v) = (
        (f64::from(y) - 16.) / 219.,
        (f64::from(u) - 128.) / 224.,
        (f64::from(v) - 128.) / 224.,
    );
    let (r, b) = (y + 1.5748 * v, y + 1.8556 * u);
    let channels = [r, (y - 0.2126 * r - 0.0722 * b) / 0.7152, b];
    let dist = channels
        .into_iter()
        .zip(RGB)
        .map(|(a, b)| (255. * a.clamp(0., 1.) - f64::from(b)).powi(2))
        .sum::<f64>()
        .sqrt()
        / (255. * 3.0f64.sqrt());
    (255. * ((dist - 0.038) / 0.176).clamp(0., 1.)).floor() as u32
}
fn new_media(t: &MediaTools, p: &Path, fps: usize, layer: bool) -> Result<()> {
    let (w, h) = if layer { (120, 60) } else { (W, H) };
    let mut c = ff(t);
    c.args(["-f", "rawvideo", "-pixel_format", "yuv420p", "-video_size"])
        .arg(format!("{w}x{h}"))
        .arg("-framerate")
        .arg(fps.to_string())
        .args(["-i", "pipe:0"]);
    if !layer {
        c.args([
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=0.16*sin(2*PI*731*t)|0.20*cos(2*PI*263*t):s=48000:d=2",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-c:a",
            "alac",
        ]);
    }
    c.args([
        "-vf",
        "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
        "-c:v",
        "libx264",
        "-qp",
        "0",
        "-preset",
        "ultrafast",
        "-threads:v",
        "1",
        "-bf",
        "0",
        "-pix_fmt",
        "yuv420p",
        "-video_track_timescale",
        "120000",
        "-movflags",
        "+write_colr",
        "-color_range",
        "tv",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-colorspace",
        "bt709",
    ])
    .arg(p);
    let mut proc = c
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    let mut pipe = proc.stdin.take().context("fixture input pipe")?;
    let n = w * h;
    let mut frame = vec![0; n * 3 / 2];
    let [tag, soft, fg] = [RGB, SOFT, INTACT].map(coded);
    for i in 0..2 * fps {
        for yy in (0..h).step_by(2) {
            for xx in (0..w).step_by(2) {
                let color = if layer && (26..30).contains(&yy) && (40..80).contains(&xx) {
                    [
                        if i & (1 << ((xx - 40) / 4)) != 0 {
                            232
                        } else {
                            18
                        },
                        128,
                        128,
                    ]
                } else if layer {
                    let offset = 2 * ((i * 7 / fps) % 3);
                    if xx < 30 + offset {
                        tag
                    } else if xx < 66 + offset {
                        soft
                    } else {
                        fg
                    }
                } else if yy < 4 && xx < 40 {
                    [if i & (1 << (xx / 4)) != 0 { 224 } else { 24 }, 128, 128]
                } else {
                    coded([30, 60, 143])
                };
                for dy in 0..2 {
                    for dx in 0..2 {
                        frame[(yy + dy) * w + xx + dx] = color[0];
                    }
                }
                let at = (yy / 2) * (w / 2) + xx / 2;
                frame[n + at] = color[1];
                frame[n + n / 4 + at] = color[2];
            }
        }
        pipe.write_all(&frame)?;
    }
    drop(pipe);
    let p = proc.wait_with_output()?;
    ensure!(
        p.status.success(),
        "Fixture output: {}",
        String::from_utf8_lossy(&p.stderr)
    );
    Ok(())
}
fn raw(t: &MediaTools, p: &Path) -> Result<Vec<u8>> {
    good(ff(t).arg("-i").arg(p).args([
        "-map",
        "0:v",
        "-an",
        "-vsync",
        "0",
        "-pix_fmt",
        "yuv420p",
        "-threads:v",
        "1",
        "-c:v",
        "rawvideo",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
}
fn probe(t: &MediaTools, p: &Path, opts: &[&str]) -> Result<Value> {
    let a = t.ffmpeg().with_file_name("ffprobe");
    let mut c = command(if a.exists() { &a } else { Path::new("ffprobe") });
    Ok(serde_json::from_slice(&good(
        c.args(["-v", "error"])
            .args(opts)
            .args(["-of", "json"])
            .arg(p),
    )?)?)
}
fn clock(t: &MediaTools, p: &Path, fps: usize) -> Result<(Value, Vec<u8>)> {
    let v = probe(
        t,
        p,
        &[
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_streams",
            "-show_entries",
            "stream=time_base,duration_ts:frame=pts,best_effort_timestamp",
        ],
    )?;
    assert_eq!(v["streams"][0]["time_base"], format!("1/{fps}"));
    assert_eq!(v["streams"][0]["duration_ts"], 2 * fps);
    let f = v["frames"].as_array().context("real decoded frames")?;
    assert_eq!(f.len(), 2 * fps);
    for (i, f) in f.iter().enumerate() {
        assert_eq!(f["pts"], i);
        assert_eq!(f["best_effort_timestamp"], i);
    }
    let mut a = probe(
        t,
        p,
        &[
            "-select_streams",
            "a:0",
            "-show_streams",
            "-show_packets",
            "-show_data_hash",
            "sha256",
            "-show_entries",
            "stream=codec_name,time_base,duration_ts,channels:packet=pts,dts,duration,data_hash",
        ],
    )?;
    assert_eq!(a["streams"][0]["codec_name"], "aac");
    assert_eq!(a["streams"][0]["time_base"], "1/48000");
    assert_eq!(a["streams"][0]["duration_ts"], 96000);
    assert_eq!(a["streams"][0]["channels"], 2);
    for pkt in a["packets"].as_array_mut().context("hashed AAC packets")? {
        pkt.as_object_mut().context("packet")?.remove("pos");
        assert!(pkt["data_hash"]
            .as_str()
            .is_some_and(|x| x.starts_with("SHA256:")));
    }
    let pcm = good(ff(t).arg("-i").arg(p).args([
        "-map",
        "0:a",
        "-vn",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))?;
    assert!(pcm.len() >= 96000 * 4 && pcm.len() % 4 == 0);
    Ok((a, pcm))
}
fn verify_and_save(t: &MediaTools, cut: &Timeline, p: &Path, version: i64) -> Result<Timeline> {
    cut.validate()?;
    if cut.pip_chroma.is_some() {
        verify_pip_chroma_source(t, cut, ID, &AtomicBool::new(false))?;
    }
    cut.save(p)?;
    let json: Value = serde_json::from_slice(&fs::read(p)?)?;
    if version != 0 {
        assert_eq!(json["version"], version);
    } else {
        assert!(json["version"].as_u64().unwrap() < 49);
    }
    Timeline::load(p)
}
fn put_mask(c: &mut Timeline) {
    c.visual_fx.insert(
        ID,
        VisualFx {
            mask: Some(RECT),
            ..VisualFx::default()
        },
    );
}
fn exp(t: &MediaTools, c: &Timeline, path: &Path) -> Result<()> {
    let s = ExportSettings {
        video_rate: VideoRate::Crf(0),
        ..ExportSettings::from_timeline(c)
    };
    Ok(render_with_settings(t, c, path, &s, |_| {})?)
}
fn mask_value(x: usize, y: usize) -> f64 {
    let d = [
        ((x as f64 + 0.5) / 96. - 0.5).abs(),
        ((y as f64 + 0.5) / 48. - 0.5).abs(),
    ]
    .into_iter()
    .fold(0.0, f64::max)
        / 0.375;
    ((1. - d) / 0.5).clamp(0., 1.)
}
fn sample(d: &[u8], x: usize, y: usize) -> u8 {
    d[(SY + y) * W + SX + x]
}
fn expect_fragment(fg: u8, bg: u8, a: u32) -> u8 {
    ((fg as u32 * a + bg as u32 * (255 - a) + 127) / 255) as u8
}
fn visible_ordinal(frame: &[u8], pip: bool) -> usize {
    (0..10)
        .filter(|i| {
            if pip {
                sample(frame, ((42 + 4 * i) * 4) / 5, 22) > 120
            } else {
                frame[W + 4 * i + 2] > 120
            }
        })
        .map(|i| 1 << i)
        .sum()
}

#[test]
fn physical_rectangle_and_key_have_independent_paths_and_exact_clock() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let t = MediaTools::discover()?;
    let [k0, kpart, k1] = [RGB, SOFT, INTACT].map(source_alpha_byte);
    assert_eq!([k0, k1], [0, 255]);
    assert!((105..143).contains(&kpart), "{kpart}");
    for fps in [24usize, 60, 120] {
        let d = dir.path().join(format!("{fps}"));
        fs::create_dir(&d)?;
        let bgsrc = d.join("Blue oracle.mov");
        let psrc = d.join("Key wider than native fit.mov");
        new_media(&t, &bgsrc, fps, false)?;
        new_media(&t, &psrc, fps, true)?;
        let mut bg = Timeline::default();
        (bg.base.width, bg.base.height, bg.base.fps) = (W as u32, H as u32, fps as u32);
        bg.append_video(t.probe(&bgsrc)?)?;
        let mut plain = bg.clone();
        plain.overlays.push(Overlay {
            id: ID,
            media: t.probe(&psrc)?,
            in_ms: 250,
            out_ms: 1250,
            start_ms: 500,
            x: 0.25,
            y: 0.25,
            width: 0.5,
            opacity: 0.8,
        });
        let mut opaque = plain.clone();
        opaque.overlays[0].opacity = 1.;
        let mut mask = plain.clone();
        put_mask(&mut mask);
        let mut key = plain.clone();
        key.set_pip_chroma(Some(SET))?;
        let mut both = mask.clone();
        both.set_pip_chroma(Some(SET))?;
        let both = verify_and_save(&t, &both, &d.join("both.kadrs"), 50)?;
        let mut reversed = key.clone();
        put_mask(&mut reversed);
        assert_eq!(both, reversed);
        let mut clear_mask = both.clone();
        clear_mask.visual_fx.remove(&ID);
        let clear_mask = verify_and_save(&t, &clear_mask, &d.join("unmask.kadrs"), 49)?;
        assert_eq!(clear_mask, key);
        let mut clear_key = both.clone();
        clear_key.set_pip_chroma(None)?;
        let clear_key = verify_and_save(&t, &clear_key, &d.join("unkey.kadrs"), 0)?;
        assert_eq!(clear_key, mask);
        let paths = [
            "bare", "plain", "opaque", "shape", "key", "both", "unmask", "unkey",
        ]
        .map(|x| d.join(format!("{x}.mp4")));
        for (x, c) in paths.iter().zip([
            &bg,
            &plain,
            &opaque,
            &mask,
            &key,
            &both,
            &clear_mask,
            &clear_key,
        ]) {
            exp(&t, c, x)?;
        }
        assert_eq!(fs::read(&paths[6])?, fs::read(&paths[4])?);
        assert_eq!(fs::read(&paths[7])?, fs::read(&paths[3])?);
        let audible = clock(&t, &paths[0], fps)?;
        for p in &paths[1..6] {
            assert_eq!(clock(&t, p, fps)?, audible);
        }
        let data: Vec<_> = paths[..6]
            .iter()
            .map(|p| raw(&t, p))
            .collect::<Result<_>>()?;
        for x in &data {
            assert_eq!(x.len(), 2 * fps * LEN);
        }
        let mut exterior = 0usize;
        let mut worst = 0u8;
        let mut partial = 0usize;
        for i in 0..2 * fps {
            let at = i * LEN;
            let frames: Vec<_> = data.iter().map(|b| &b[at..at + LEN]).collect();
            let bg = frames[0];
            let opaque = frames[2];
            let both = frames[5];
            assert_eq!(visible_ordinal(both, false), i);
            if !(fps / 2..3 * fps / 2).contains(&i) {
                for f in &frames[1..] {
                    assert_eq!(*f, bg);
                }
                exterior += 5 * LEN;
                continue;
            }
            assert_eq!(
                visible_ordinal(both, true),
                i - fps / 2 + fps / 4,
                "physical selected PiP ordinal {fps}/{i}"
            );
            for plane in 0..3 {
                let (offset, scale) = if plane == 0 {
                    (0, 1)
                } else {
                    (W * H + (plane - 1) * W * H / 4, 2)
                };
                let stride = W / scale;
                for yy in 0..H / scale {
                    for xx in 0..stride {
                        if !(SX..SX + FW).contains(&(xx * scale))
                            || !(SY..SY + FH).contains(&(yy * scale))
                        {
                            let j = offset + yy * stride + xx;
                            for f in &frames[1..] {
                                assert_eq!(f[j], bg[j], "exterior {fps}/{i} {plane}/{xx},{yy}");
                            }
                            exterior += 5;
                        }
                    }
                }
            }
            for (x, y, k) in [
                (20, 25, k0),
                (91, 25, k1),
                (40, 37, kpart),
                (65, 37, k1),
                (65, 25, k1),
            ] {
                let (u, v) = (sample(opaque, x, y), sample(bg, x, y));
                let m = mask_value(x, y);
                let q = (204 * k + 127) / 255;
                let p = (f64::from(q) * m + 0.5).floor() as u32;
                if (x, y) == (40, 37) {
                    assert!((30..75).contains(&p));
                    partial += 1;
                }
                let z = sample(both, x, y);
                let error = z.abs_diff(expect_fragment(u, v, p));
                assert!(error<=2,"key={k}, rectangle={m:.5}, product={p}: {fps}/{i} ({x},{y}) fg:{u} bg:{v} actual:{z} err:{error}");
                worst = worst.max(error);
                if p == 0 {
                    assert_eq!(z, v, "fully transparent {fps}/{i} ({x},{y})");
                }
                if m == 1. {
                    assert_eq!(z, sample(frames[4], x, y), "M=1 leaves prior key unchanged");
                }
            }
        }
        eprintln!("FX-04KM {fps}p {} frames PTS; exact base + {} original PiP IDs; {exterior} exterior plane sample pairs; {partial} independent two-feather probes; max luma error {worst}; AAC packet hashes, logical 96000 and decoded {} stereo samples invariant; independent key/rect bypass equal",fps*2,fps,audible.1.len()/4);
    }
    Ok(())
}
