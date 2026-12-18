//! Independent real FFmpeg oracle for a published Reveal Feather curve.
//! The physical A/B fixture is inherited from the independent 0.42 test.
//! The exact curve, picture and clock witnesses are computed below from
//! authored constants, not graph helpers or the standalone sampler.
use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    foundation::graph::{
        GraphNodeKind, NodeId, PublishedCurveKey, PublishedField, PublishedParameter,
        TransitionPreset, ANIMATED_PRESET_VERSION, PARAMETRIC_PRESET_VERSION, PRESET_VERSION,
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

const W: usize = 192;
const H: usize = 112;
const Y: usize = W * H;
const FRAME: usize = Y * 3 / 2;
const NATIVE: usize = 120;
const RATE: usize = 48_000;
const OVERLAP_MS: u64 = 625;
const ONE_FRAME_OVERLAP_MS: u64 = 42;
const BASE_FEATHER: f32 = 0.0625;
const KEYS: [(u16, f32); 4] = [(0, 0.0), (200, 0.0), (600, 0.2375), (1000, 0.0)];
const BEFORE_SOURCE_FIRST: usize = 30; // 250ms * 120 fps
const AFTER_SOURCE_FIRST: usize = 60; // 500ms * 120 fps
const CODE_LEFT: usize = 0;
const CODE_RIGHT: usize = 144;
const CODE_CELL: usize = 4;
const NAME: &str = "Ширина края «кривая»";

fn ff(tools: &MediaTools) -> Command {
    let mut c = command(tools.ffmpeg());
    c.args([
        "-nostdin",
        "-hide_banner",
        "-v",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    c
}

fn checked(c: &mut Command) -> Result<Vec<u8>> {
    let o = c.output().with_context(|| format!("starting {c:?}"))?;
    ensure!(
        o.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    Ok(o.stdout)
}

fn source_luma(is_b: bool, frame: usize, x: usize, y: usize) -> u8 {
    if y < 10 {
        for origin in [CODE_LEFT, CODE_RIGHT] {
            if (origin..origin + 12 * CODE_CELL).contains(&x) {
                let bit = match (x - origin) / CODE_CELL {
                    0 => true,
                    1 => is_b,
                    b @ 2..=9 => frame & (1 << (b - 2)) != 0,
                    10 => !is_b,
                    _ => false,
                };
                return if bit { 220 } else { 28 };
            }
        }
    }
    let texture = (3 * (x / 7) + 2 * (y / 9) + frame / 4) % 13;
    if is_b {
        let mark = 54 + (frame / 4 % 68);
        if (mark..mark + 13).contains(&x) && (46..73).contains(&y) {
            (201 - frame % 19) as u8
        } else {
            (152 + (2 * y / 9) + (frame / 11 % 9) + texture) as u8
        }
    } else {
        let mark = 21 + (frame / 3 % 121);
        if (mark..mark + 10).contains(&x) && (27..63).contains(&y) {
            (91 + frame % 20) as u8
        } else {
            (47 + y / 6 + (frame / 13 % 11) + texture) as u8
        }
    }
}

fn make_source(tools: &MediaTools, path: &Path, is_b: bool) -> Result<()> {
    let (l, r) = if is_b { (880, 1130) } else { (400, 560) };
    let wave = format!("aevalsrc=0.18*sin(2*PI*{l}*t)|0.12*sin(2*PI*{r}*t):s=48000:d=2.2");
    let mut p = ff(tools)
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            "192x112",
            "-framerate",
            "120",
            "-i",
            "pipe:0",
            "-f",
            "lavfi",
            "-i",
            &wave,
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "0",
            "-bf",
            "0",
            "-threads:v",
            "1",
            "-video_track_timescale",
            "120000",
            "-c:a",
            "alac",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let written = (|| -> Result<()> {
        let mut input = p.stdin.take().context("missing native source pipe")?;
        let mut frame = vec![0_u8; FRAME];
        let (u, v) = if is_b { (154, 108) } else { (106, 151) };
        frame[Y..Y + Y / 4].fill(u);
        frame[Y + Y / 4..].fill(v);
        for n in 0..264 {
            for y in 0..H {
                for x in 0..W {
                    frame[y * W + x] = source_luma(is_b, n, x, y);
                }
            }
            input.write_all(&frame)?;
        }
        Ok(())
    })();
    let o = p.wait_with_output()?;
    ensure!(
        o.status.success(),
        "could not encode native picture/tone fixture: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    written
}

fn timeline(
    tools: &MediaTools,
    a: &Path,
    b: &Path,
    preset: TransitionPreset,
    fps: u32,
    overlap: u64,
) -> Result<(Timeline, u64)> {
    let mut t = Timeline::default();
    (t.base.width, t.base.height, t.base.fps) = (W as u32, H as u32, fps);
    let id = t.append_video(tools.probe(a)?)?;
    t.append_video(tools.probe(b)?)?;
    t.trim_video(0, 250, 1750)?;
    t.trim_video(1, 500, 2000)?;
    t.set_transition_graph(id, overlap, preset)?;
    assert_eq!(t.duration_ms(), 3000 - overlap);
    Ok((t, id))
}

fn render(tools: &MediaTools, timeline: &Timeline, fps: u32, path: &Path) -> Result<()> {
    let settings = ExportSettings {
        fps,
        video_rate: VideoRate::Crf(0),
        audio_kbps: 320,
        ..ExportSettings::from_timeline(timeline)
    };
    render_with_settings(tools, timeline, path, &settings, |_| {})
}

fn probe(tools: &MediaTools, path: &Path, args: &[&str]) -> Result<Value> {
    let bin = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let mut ffprobe = command(if bin.is_file() {
        &bin
    } else {
        Path::new("ffprobe")
    });
    let out = checked(
        ffprobe
            .args(["-v", "error"])
            .args(args)
            .args(["-of", "json"])
            .arg(path),
    )?;
    Ok(serde_json::from_slice(&out)?)
}

fn integer(v: &Value) -> Result<i128> {
    if let Some(i) = v.as_i64() {
        Ok(i128::from(i))
    } else {
        Ok(v.as_str().context("FFprobe omitted integer")?.parse()?)
    }
}

fn video(tools: &MediaTools, path: &Path, fps: u32, count: usize) -> Result<Vec<u8>> {
    let streams = probe(
        tools,
        path,
        &[
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=time_base,duration_ts,nb_frames,width,height",
        ],
    )?;
    let st = &streams["streams"][0];
    let (num, den) = st["time_base"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("missing frame time base")?;
    let (num, den): (i128, i128) = (num.parse()?, den.parse()?);
    ensure!(
        integer(&st["duration_ts"])? * num * i128::from(fps) == den * count as i128
            && integer(&st["nb_frames"])? == count as i128
            && integer(&st["width"])? == W as i128
            && integer(&st["height"])? == H as i128
    );
    let presented = probe(
        tools,
        path,
        &[
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_entries",
            "frame=pts,best_effort_timestamp",
        ],
    )?;
    let frames = presented["frames"]
        .as_array()
        .context("missing physical frames")?;
    let packet_list = probe(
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
    let mut packets = packet_list["packets"]
        .as_array()
        .context("missing video packets")?
        .iter()
        .map(|p| integer(&p["pts"]))
        .collect::<Result<Vec<_>>>()?;
    packets.sort_unstable();
    assert_eq!((frames.len(), packets.len()), (count, count));
    for (i, (shown, packet)) in frames.iter().zip(packets).enumerate() {
        for pts in [
            integer(&shown["pts"])?,
            integer(&shown["best_effort_timestamp"])?,
            packet,
        ] {
            ensure!(
                pts * num * i128::from(fps) == i as i128 * den,
                "{fps}p frame {i} PTS {pts} × {num}/{den} changed"
            );
        }
    }
    let raw = checked(ff(tools).arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-pix_fmt",
        "yuv420p",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?;
    assert_eq!(raw.len(), count * FRAME);
    Ok(raw)
}

fn audio(tools: &MediaTools, path: &Path, samples: usize) -> Result<(Value, Vec<u8>)> {
    let records = probe(tools,path,&[
        "-select_streams","a:0","-show_streams","-show_packets","-show_data_hash","sha256",
        "-show_entries","stream=codec_name,channels,sample_rate,time_base,duration_ts:packet=pts,dts,duration,data_hash,side_data_list",
    ])?;
    let stream = &records["streams"][0];
    assert_eq!(stream["codec_name"], "aac");
    assert_eq!(stream["time_base"], "1/48000");
    assert_eq!(integer(&stream["sample_rate"])?, RATE as i128);
    assert_eq!(integer(&stream["channels"])?, 2);
    assert_eq!(integer(&stream["duration_ts"])?, samples as i128);
    let packets = records["packets"]
        .as_array()
        .context("AAC missing packet table")?;
    assert!(integer(&packets[0]["pts"])? < 0);
    ensure!(
        packets.iter().all(|p| p["data_hash"]
            .as_str()
            .is_some_and(|s| s.starts_with("SHA256:"))),
        "no actual AAC packet payload digests"
    );
    for pair in packets.windows(2) {
        assert_eq!(
            integer(&pair[0]["pts"])? + integer(&pair[0]["duration"])?,
            integer(&pair[1]["pts"])?
        );
    }
    let last = packets.last().context("no AAC packets decoded")?;
    assert_eq!(
        integer(&last["pts"])? + integer(&last["duration"])?,
        samples as i128
    );
    let pcm = checked(ff(tools).arg("-i").arg(path).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_s16le",
        "-ar",
        "48000",
        "-ac",
        "2",
        "-f",
        "s16le",
        "pipe:1",
    ]))?;
    assert!((samples * 4..=(samples + 1023) * 4).contains(&pcm.len()));
    Ok((records, pcm))
}

fn tone(pcm: &[u8], start: usize, hz: f64) -> f64 {
    let (mut sin, mut cos) = (0.0, 0.0);
    let n = 2400;
    for i in start..start + n {
        let v = f64::from(i16::from_le_bytes([pcm[4 * i], pcm[4 * i + 1]])) / 32768.0;
        let phase = std::f64::consts::TAU * hz * i as f64 / RATE as f64;
        sin += v * phase.sin();
        cos += v * phase.cos();
    }
    sin.hypot(cos) * 2.0 / n as f64
}

fn physical_code(plane: &[u8], slot_right: bool) -> (bool, usize) {
    let x = if slot_right { CODE_RIGHT } else { CODE_LEFT };
    let bit = |i: usize| plane[6 * W + x + i * CODE_CELL + 2] >= 125;
    assert!(
        bit(0) && !bit(11) && bit(1) != bit(10),
        "invalid physical source code guards"
    );
    let id = (0..8).map(|i| usize::from(bit(i + 2)) << i).sum();
    (bit(1), id)
}

fn base_preset() -> (TransitionPreset, NodeId) {
    let mut preset = TransitionPreset::sweep();
    let reveal = preset
        .graph
        .nodes
        .iter_mut()
        .find(|n| matches!(n.kind, GraphNodeKind::Reveal { .. }))
        .expect("Sweep includes a reachable Reveal");
    let id = reveal.id;
    if let GraphNodeKind::Reveal { feather, .. } = &mut reveal.kind {
        *feather = BASE_FEATHER;
    }
    (preset, id)
}

fn keys(points: &[(u16, f32)]) -> Vec<PublishedCurveKey> {
    points
        .iter()
        .map(|&(at_permille, value)| PublishedCurveKey { at_permille, value })
        .collect()
}

fn authored_curve(p: &mut TransitionPreset, id: NodeId, data: &[(u16, f32)]) -> Result<()> {
    p.set_published_animation(id, PublishedField::RevealFeather, Some(keys(data)))
}

fn preset_versions(
    dir: &Path,
) -> Result<(TransitionPreset, TransitionPreset, TransitionPreset, NodeId)> {
    let (old, id) = base_preset();
    let v1 = dir.join("historical sweep.ktransition");
    old.save_new(&v1)?;
    let old = TransitionPreset::load(&v1)?;
    assert_eq!(old.version, PRESET_VERSION);
    let mut published = old.clone();
    published.publish_parameter(PublishedParameter {
        node: id,
        field: PublishedField::RevealFeather,
        label: NAME.into(),
    })?;
    let v2 = dir.join("published sweep.ktransition");
    published.save_new(&v2)?;
    let published = TransitionPreset::load(&v2)?;
    assert_eq!(published.version, PARAMETRIC_PRESET_VERSION);
    let mut animated = published.clone();
    authored_curve(&mut animated, id, &KEYS)?;
    let v3 = dir.join("authored ordinal curve #α.ktransition");
    animated.save_new(&v3)?;
    let animated = TransitionPreset::load(&v3)?;
    assert_eq!(animated.version, ANIMATED_PRESET_VERSION);
    assert_eq!(
        animated.graph, published.graph,
        "curve changed the authored static graph"
    );
    assert_eq!(
        animated.published_value(id, PublishedField::RevealFeather),
        Some(BASE_FEATHER)
    );
    assert_eq!(animated.animation.as_ref().unwrap().keys, keys(&KEYS));
    Ok((old, published, animated, id))
}

fn exact_expected_feather(i: usize, n: usize) -> f64 {
    // Hidden hand oracle: compare integer products across knot crossings;
    // never call PublishedAnimation::sample_frame to derive pixel weights.
    let tick = (i as u128) * 1_000;
    for pair in KEYS.windows(2) {
        let lo = u128::from(pair[0].0) * n as u128;
        let hi = u128::from(pair[1].0) * n as u128;
        if tick <= hi {
            let left = f64::from(pair[0].1);
            let right = f64::from(pair[1].1);
            return left + (right - left) * (tick - lo) as f64 / (hi - lo) as f64;
        }
    }
    unreachable!("oracle clock outside virtual endpoint")
}

fn weight(p: f64, feather: f64, x: usize) -> f64 {
    if p <= 0.0 {
        return 0.0;
    }
    if p >= 1.0 {
        return 1.0;
    }
    let u = (x as f64 + 0.5) / W as f64;
    if feather == 0.0 {
        return f64::from(u8::from(p >= u));
    }
    let q = ((p * (1.0 + 2.0 * feather) - u) / (2.0 * feather)).clamp(0.0, 1.0);
    q * q * (3.0 - 2.0 * q)
}

#[derive(Debug)]
struct Geometry {
    frames: usize,
    seam_start: usize,
    n: usize,
    advance: usize,
}

impl Geometry {
    fn v43(fps: usize) -> Self {
        // Absolute programme endpoints calculated manually, not base_spans.
        // N therefore reflects the compositor's existing nearest-CFR phase
        // of A.end=1500 and B.start=875, not round(625 * fps).
        let quantize = |ms: usize| (ms * fps + 500) / 1000;
        let seam_start = quantize(875);
        Self {
            frames: quantize(2375),
            seam_start,
            n: quantize(1500) - seam_start,
            advance: NATIVE / fps,
        }
    }
}

fn compare_geometry(
    static_picture: &[u8],
    animated_picture: &[u8],
    g: &Geometry,
    fps: usize,
) -> Result<(usize, usize, usize, u8, u8)> {
    assert_eq!(static_picture.len(), animated_picture.len());
    let mut changed = 0;
    let mut zero_frames = 0;
    let mut allowed_ties = 0;
    let mut witness = None;
    let mut last_virtual_disagreements = 0;
    for (i, (ordinary, curved)) in static_picture
        .chunks_exact(FRAME)
        .zip(animated_picture.chunks_exact(FRAME))
        .enumerate()
    {
        let pure = if i < g.seam_start {
            Some((false, BEFORE_SOURCE_FIRST + i * g.advance))
        } else if i >= g.seam_start + g.n {
            Some((true, AFTER_SOURCE_FIRST + (i - g.seam_start) * g.advance))
        } else {
            None
        };
        if let Some(id) = pure {
            assert_eq!(
                ordinary, curved,
                "{fps}p curve changed picture outside overlap at {i}"
            );
            for picture in [ordinary, curved] {
                assert_eq!(physical_code(picture, false), id);
                assert_eq!(physical_code(picture, true), id);
            }
            continue;
        }
        let k = i - g.seam_start;
        let left_index = BEFORE_SOURCE_FIRST + i * g.advance;
        let right_index = AFTER_SOURCE_FIRST + k * g.advance;
        let p = k as f64 / g.n as f64;
        let feather = exact_expected_feather(k, g.n);
        let zero = feather == 0.0;
        if k == 0 {
            assert_eq!(ordinary, curved, "first logical sample must be clean A");
            assert_eq!(physical_code(curved, false), (false, left_index));
            assert_eq!(physical_code(curved, true), (false, left_index));
        } else if zero {
            zero_frames += 1; // interior zero feather—not just endpoint.
            assert!(
                curved[..Y].iter().enumerate().all(|(at, &c)| {
                    let (x, y) = (at % W, at / W);
                    c == if p >= (x as f64 + 0.5) / W as f64 {
                        source_luma(true, right_index, x, y)
                    } else {
                        source_luma(false, left_index, x, y)
                    }
                }),
                "zero dynamic feather did not emit the original hard threshold"
            );
        }
        for x in 0..W {
            let ws = weight(p, f64::from(BASE_FEATHER), x);
            let wd = weight(p, feather, x);
            for y in 0..H {
                let at = y * W + x;
                let a = f64::from(source_luma(false, left_index, x, y));
                let b = f64::from(source_luma(true, right_index, x, y));
                for (obs, w) in [(ordinary[at], ws), (curved[at], wd)] {
                    let expected = a + (b - a) * w;
                    let diff = i32::from(obs) - expected.round() as i32;
                    let tie = (expected.fract() - 0.5).abs() < 1e-10;
                    ensure!(diff==0 || tie && diff.abs()==1,
                        "{fps}p seam {k}/{} feather {feather:.10}, pixel ({x},{y}) physical {left_index}/{right_index}: expected {expected:.8}, observed {obs}",
                        g.n);
                    allowed_ties += usize::from(diff != 0);
                }
                changed += usize::from(ordinary[at] != curved[at]);
                if k == g.n - 1 {
                    let virtual_zero = if p >= (x as f64 + 0.5) / W as f64 {
                        b
                    } else {
                        a
                    };
                    last_virtual_disagreements += usize::from(curved[at] != virtual_zero as u8);
                }
            }
        }
        // Near the upper knot on all grids, including the non-grid-crossing
        // case at 60. Compare well inside the two masks to avoid a false
        // positive caused only by chroma or antialiasing.
        if k == (g.n * 3 + 2) / 5 {
            let at = 60 * W + W * 68 / 100;
            assert!(ordinary[at].abs_diff(curved[at]) >= 12);
            witness = Some((ordinary[at], curved[at]));
        }
        if k == g.n - 1 {
            // The authored 1000‰ value is virtual. The final *visible*
            // sample has positive feather and is tested by the same oracle.
            assert!(feather > 0.0);
            assert!(k < g.n);
        }
    }
    let (y0, y1) = witness.context("missing interior curve witness")?;
    assert!(changed > g.n * Y / 12 && zero_frames > 0);
    assert!(
        last_virtual_disagreements > 0,
        "last physical frame incorrectly sampled the virtual 1000‰ value"
    );
    Ok((changed, zero_frames, allowed_ties, y0, y1))
}

#[test]
fn exact_odd_ordinal_curve_changes_only_overlap_picture_and_keeps_pcm() -> Result<()> {
    let tools = MediaTools::discover()?;
    let temp = tempfile::tempdir()?;
    let a = temp.path().join("outgoing #α.mp4");
    let b = temp.path().join("incoming #β.mp4");
    make_source(&tools, &a, false)?;
    make_source(&tools, &b, true)?;
    let originals = [fs::read(&a)?, fs::read(&b)?];
    let (old, published, animated, node) = preset_versions(temp.path())?;
    let (old, seam) = timeline(&tools, &a, &b, old, 30, OVERLAP_MS)?;
    let mut static_alias = old.clone();
    static_alias.set_transition_graph(seam, OVERLAP_MS, published)?;
    let mut curved = static_alias.clone();
    curved.set_transition_graph(seam, OVERLAP_MS, animated)?;
    assert_eq!(curved.transitions, static_alias.transitions);
    assert_eq!(curved.video_spans(), static_alias.video_spans());
    let project = temp.path().join("user animated timeline.kadrs");
    curved.save(&project)?;
    let project_before = fs::read(&project)?;
    assert_eq!(Timeline::load(&project)?, curved);

    for (fps, expected_n) in [(24u32, 15), (60, 37), (120, 75)] {
        let g = Geometry::v43(fps as usize);
        assert_eq!(g.n, expected_n);
        let historical = temp.path().join(format!("old-{fps}.mp4"));
        let no_curve = temp.path().join(format!("published-static-{fps}.mp4"));
        let active = temp.path().join(format!("animated-{fps}.mp4"));
        render(&tools, &old, fps, &historical)?;
        render(&tools, &static_alias, fps, &no_curve)?;
        render(&tools, &curved, fps, &active)?;
        assert_eq!(
            fs::read(&historical)?,
            fs::read(&no_curve)?,
            "{fps}p publishing without animation changed MP4 bytes"
        );
        let still = video(&tools, &no_curve, fps, g.frames)?;
        let moving = video(&tools, &active, fps, g.frames)?;
        let (changed, zero, ties, old_y, new_y) =
            compare_geometry(&still, &moving, &g, fps as usize)?;
        let samples = g.frames * RATE / fps as usize;
        let (old_packets, pcm) = audio(&tools, &no_curve, samples)?;
        let (new_packets, moving_pcm) = audio(&tools, &active, samples)?;
        assert_eq!(
            old_packets, new_packets,
            "AAC packet clock/payload changed at {fps}p"
        );
        assert_eq!(pcm, moving_pcm, "decoded PCM changed at {fps}p");
        let center = (2 * g.seam_start + g.n) * RATE / (2 * fps as usize);
        let la = tone(&pcm, 22_800, 400.0);
        let rb = tone(&pcm, 92_400, 880.0);
        let ma = tone(&pcm, center - 1200, 400.0);
        let mb = tone(&pcm, center - 1200, 880.0);
        ensure!(
            la > 0.15
                && rb > 0.15
                && (0.45..0.55).contains(&(ma / la))
                && (0.45..0.55).contains(&(mb / rb)),
            "same audio was not audibly crossfaded"
        );
        if g.n % 5 == 0 {
            let exact_zero = g.n / 5;
            let exact_max = g.n * 3 / 5;
            assert_eq!(exact_expected_feather(exact_zero, g.n), 0.0);
            assert_eq!(exact_expected_feather(exact_max, g.n), f64::from(KEYS[2].1));
        }
        println!("{fps}p N={} zero interior frames={zero}, {changed} changed luma, {ties} half-byte ties, Y knot vicinity {old_y}→{new_y}, exact AAC/PCM",g.n);
        let existing = fs::read(&active)?;
        assert!(render(&tools, &curved, fps, &active).is_err());
        assert_eq!(fs::read(active)?, existing);
    }
    // A/B 1000‰ must use the last actual overlap ordinal, never splice to
    // the first pure B picture or try to preview a nonexistent seam sample.
    static_alias.base.fps = 24;
    curved.base.fps = 24;
    let cancel = AtomicBool::new(false);
    let still = render_transition_curve_ab(
        &tools,
        &static_alias,
        &curved,
        seam,
        node,
        PublishedField::RevealFeather,
        1000,
        &cancel,
    )?;
    assert_eq!(
        (still.width, still.height, still.fps, still.frame),
        (W as u32, H as u32, 24, 35)
    );
    let middle = render_transition_curve_ab(
        &tools,
        &static_alias,
        &curved,
        seam,
        node,
        PublishedField::RevealFeather,
        600,
        &cancel,
    )?;
    assert_eq!(middle.frame, 30);
    assert_eq!(middle.before.len(), 4 * Y);
    assert_eq!(middle.after.len(), 4 * Y);
    let changed = middle
        .before
        .chunks_exact(4)
        .zip(middle.after.chunks_exact(4))
        .filter(|(x, y)| x[0].abs_diff(y[0]) >= 12)
        .count();
    assert!(changed > 500, "real review failed to show interior feather");
    assert!(render_transition_curve_ab(
        &tools,
        &static_alias,
        &curved,
        seam,
        node,
        PublishedField::RevealFeather,
        600,
        &AtomicBool::new(true)
    )
    .is_err());
    assert_eq!(fs::read(project)?, project_before);
    assert_eq!(fs::read(a)?, originals[0]);
    assert_eq!(fs::read(b)?, originals[1]);
    Ok(())
}

#[test]
fn actual_one_frame_overlap_has_clean_a_even_with_nonzero_first_and_virtual_end_keys() -> Result<()>
{
    let tools = MediaTools::discover()?;
    let temp = tempfile::tempdir()?;
    let a = temp.path().join("A.mp4");
    let b = temp.path().join("B.mp4");
    make_source(&tools, &a, false)?;
    make_source(&tools, &b, true)?;
    let (_, published, mut animated, node) = preset_versions(temp.path())?;
    authored_curve(&mut animated, node, &[(0, 0.25), (1000, 0.125)])?;
    let (base, seam) = timeline(&tools, &a, &b, published, 24, ONE_FRAME_OVERLAP_MS)?;
    let mut moving = base.clone();
    moving.set_transition_graph(seam, ONE_FRAME_OVERLAP_MS, animated)?;
    let static_path = temp.path().join("one-static.mp4");
    let moving_path = temp.path().join("one-animated.mp4");
    render(&tools, &base, 24, &static_path)?;
    render(&tools, &moving, 24, &moving_path)?;
    // q(1458ms)=35, q(1500ms)=36; q(2958ms)=71.
    let still = video(&tools, &static_path, 24, 71)?;
    let animated = video(&tools, &moving_path, 24, 71)?;
    assert_eq!(animated, still);
    let at = |n| &animated[n * FRAME..(n + 1) * FRAME];
    assert_eq!(physical_code(at(35), false), (false, 205));
    assert_eq!(physical_code(at(35), true), (false, 205));
    assert_eq!(physical_code(at(36), false), (true, 65));
    assert_eq!(physical_code(at(36), true), (true, 65));
    // 71 exact video frames × 2000 samples, including AAC priming/last duration.
    assert_eq!(
        audio(&tools, &static_path, 142_000)?,
        audio(&tools, &moving_path, 142_000)?
    );
    println!("24p N=1: only visible seam A#205; following frame B#65; pixels and AAC/PCM exact");
    Ok(())
}

#[test]
fn actual_v3_file_strict_roundtrip_value_retention_atomic_refusal_and_no_clobber() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (_, static_preset, animated, node) = preset_versions(temp.path())?;
    let old = temp.path().join("historical sweep.ktransition");
    let v2 = temp.path().join("published sweep.ktransition");
    let v3 = temp.path().join("authored ordinal curve #α.ktransition");
    let bytes1 = fs::read(&old)?;
    let bytes2 = fs::read(&v2)?;
    let bytes3 = fs::read(&v3)?;
    for (bytes, version) in [
        (&bytes1, PRESET_VERSION),
        (&bytes2, PARAMETRIC_PRESET_VERSION),
        (&bytes3, ANIMATED_PRESET_VERSION),
    ] {
        let value: Value = serde_json::from_slice(bytes)?;
        assert_eq!(value["version"], version);
        if version < ANIMATED_PRESET_VERSION {
            assert!(value.get("animation").is_none());
        }
    }
    assert!(static_preset.save_new(&v3).is_err());
    assert_eq!(fs::read(&v3)?, bytes3);
    let mut editable = animated.clone();
    let good = editable.clone();
    for invalid in [
        vec![],
        keys(&[(0, 0.0), (1000, 0.26)]),
        keys(&[(1, 0.0), (1000, 0.1)]),
        keys(&[(0, 0.0), (500, 0.1), (500, 0.2), (1000, 0.0)]),
        keys(&[(0, 0.0), (200, 0.1), (400, 0.2), (600, 0.1), (1000, 0.0)]),
        keys(&[(0, 0.0), (1000, f32::NAN)]),
    ] {
        assert!(editable
            .set_published_animation(node, PublishedField::RevealFeather, Some(invalid))
            .is_err());
        assert_eq!(editable, good);
    }
    assert!(editable
        .set_published_animation(node, PublishedField::ConstantValue, None)
        .is_err());
    assert_eq!(editable, good);
    editable.set_published_value(node, PublishedField::RevealFeather, 0.125)?;
    assert_eq!(editable.animation, good.animation);
    editable.set_published_animation(node, PublishedField::RevealFeather, None)?;
    assert_eq!(editable.version, PARAMETRIC_PRESET_VERSION);
    assert_eq!(
        editable.published_value(node, PublishedField::RevealFeather),
        Some(0.125)
    );

    let mut clear = animated;
    clear.set_published_animation(node, PublishedField::RevealFeather, None)?;
    assert_eq!(clear, static_preset);
    let cleared = temp.path().join("same static v2 after clear.ktransition");
    clear.save_new(&cleared)?;
    assert_eq!(fs::read(cleared)?, bytes2);
    let wire: Value = serde_json::from_slice(&bytes3)?;
    let bad_path = temp.path().join("invalid.ktransition");
    let reject = |candidate: &Value| -> Result<()> {
        let bytes = serde_json::to_vec(candidate)?;
        fs::write(&bad_path, &bytes)?;
        assert!(
            TransitionPreset::load(&bad_path).is_err(),
            "accepted {candidate}"
        );
        assert_eq!(fs::read(&bad_path)?, bytes);
        Ok(())
    };
    for (path, val) in [
        ("/version", json!(2)),
        ("/version", json!(1)),
        ("/animation", Value::Null),
        ("/animation/node", json!(0)),
        ("/animation/field", json!("constant_value")),
        ("/animation/keys", json!([])),
        ("/animation/keys/0/at_permille", json!(1)),
        ("/animation/keys/3/at_permille", json!(999)),
        ("/animation/keys/1/value", json!(-0.01)),
        ("/animation/keys/2/value", json!(0.26)),
    ] {
        let mut wrong = wire.clone();
        *wrong.pointer_mut(path).unwrap() = val;
        reject(&wrong)?;
    }
    let mut via_missing = wire.clone();
    via_missing.as_object_mut().unwrap().remove("animation");
    reject(&via_missing)?;
    let mut unknown = wire.clone();
    unknown["animation"]["keys"][0]["enabled"] = true.into();
    reject(&unknown)?;
    let mut old_null: Value = serde_json::from_slice(&bytes2)?;
    old_null["animation"] = Value::Null;
    reject(&old_null)?;
    assert_eq!(fs::read(old)?, bytes1);
    assert_eq!(fs::read(v2)?, bytes2);
    assert_eq!(fs::read(v3)?, bytes3);
    Ok(())
}
