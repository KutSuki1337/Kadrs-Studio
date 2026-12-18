//! Independent real FFmpeg oracle for a published Transition Lab scalar.
//! Physical A/B frame codes, dissolve geometry and audio are authored here;
//! no production graph evaluator, clock helper or FFmpeg filter is the oracle.
use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    foundation::graph::{
        GraphNodeKind, NodeId, PublishedField, PublishedParameter, TransitionPreset,
        PARAMETRIC_PRESET_VERSION, PRESET_VERSION,
    },
    impact_preview::render_transition_parameter_ab,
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
const TOTAL_SAMPLES: usize = 120_000;
const OVERLAP_MS: u64 = 500;
const FEATHER: f32 = 0.25;
const BEFORE_SOURCE_FIRST: usize = 30; // 250ms * 120 fps
const AFTER_SOURCE_FIRST: usize = 60; // 500ms * 120 fps
const CODE_LEFT: usize = 0;
const CODE_RIGHT: usize = 144;
const CODE_CELL: usize = 4;
const NAME: &str = "Край «мягкий»; [fade]";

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

fn hard() -> (TransitionPreset, NodeId) {
    let mut preset = TransitionPreset::sweep();
    let reveal = preset
        .graph
        .nodes
        .iter_mut()
        .find(|n| matches!(n.kind, GraphNodeKind::Reveal { .. }))
        .expect("Sweep includes a reachable Reveal");
    if let GraphNodeKind::Reveal { feather, .. } = &mut reveal.kind {
        *feather = 0.0;
    }
    let id = reveal.id;
    (preset, id)
}

fn publish(p: &mut TransitionPreset, id: NodeId) -> Result<()> {
    p.publish_parameter(PublishedParameter {
        node: id,
        field: PublishedField::RevealFeather,
        label: NAME.into(),
    })
}

fn store_presets(
    root: &Path,
) -> Result<(TransitionPreset, TransitionPreset, TransitionPreset, NodeId)> {
    let (a, reveal) = hard();
    let old = root.join("legacy hard sweep.ktransition");
    a.save_new(&old)?;
    let original = fs::read(&old)?;
    let v1 = TransitionPreset::load(&old)?;
    let mut v2 = v1.clone();
    publish(&mut v2, reveal)?;
    assert_eq!(v1.graph, v2.graph);
    assert_eq!(v1.version, PRESET_VERSION);
    assert_eq!(v2.version, PARAMETRIC_PRESET_VERSION);
    assert_eq!(
        v2.published_value(reveal, PublishedField::RevealFeather),
        Some(0.0)
    );
    let v2_disk = root.join("published metadata only.ktransition");
    v2.save_new(&v2_disk)?;
    let metadata = TransitionPreset::load(&v2_disk)?;
    assert_eq!(metadata, v2);
    assert!(v2.save_new(&old).is_err());
    assert_eq!(fs::read(&old)?, original);

    let mut edited = metadata.clone();
    edited.set_published_value(reveal, PublishedField::RevealFeather, FEATHER)?;
    let path = root.join("soft authored published preset.ktransition");
    edited.save_new(&path)?;
    let loaded = TransitionPreset::load(&path)?;
    assert_eq!(loaded, edited);
    Ok((v1, metadata, loaded, reveal))
}

fn timeline(
    tools: &MediaTools,
    a: &Path,
    b: &Path,
    preset: TransitionPreset,
) -> Result<(Timeline, u64)> {
    let mut t = Timeline::default();
    (t.base.width, t.base.height, t.base.fps) = (W as u32, H as u32, 30);
    let id = t.append_video(tools.probe(a)?)?;
    t.append_video(tools.probe(b)?)?;
    t.trim_video(0, 250, 1750)?;
    t.trim_video(1, 500, 2000)?;
    t.set_transition_graph(id, OVERLAP_MS, preset)?;
    assert_eq!(t.duration_ms(), 2500);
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

fn video(tools: &MediaTools, path: &Path, fps: u32) -> Result<Vec<u8>> {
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
    let count = (fps * 5 / 2) as usize;
    ensure!(
        integer(&st["duration_ts"])? * num * 2 == den * 5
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

fn audio(tools: &MediaTools, path: &Path) -> Result<(Value, Vec<u8>)> {
    let records = probe(tools,path,&[
        "-select_streams","a:0","-show_streams","-show_packets","-show_data_hash","sha256",
        "-show_entries","stream=codec_name,channels,sample_rate,time_base,duration_ts:packet=pts,dts,duration,data_hash,side_data_list",
    ])?;
    let stream = &records["streams"][0];
    assert_eq!(stream["codec_name"], "aac");
    assert_eq!(stream["time_base"], "1/48000");
    assert_eq!(integer(&stream["sample_rate"])?, RATE as i128);
    assert_eq!(integer(&stream["channels"])?, 2);
    assert_eq!(integer(&stream["duration_ts"])?, TOTAL_SAMPLES as i128);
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
        TOTAL_SAMPLES as i128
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
    assert!((TOTAL_SAMPLES * 4..=(TOTAL_SAMPLES + 1023) * 4).contains(&pcm.len()));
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

// A 0.25-width feather centers its 0.5-wide smoothstep band on a
// progressing edge: q = clamp((1.5*p-u)/0.5). This is effect geometry, not a
// call to compiled graph or FFmpeg expressions. Both inputs use the native
// labelled pictures selected by these exact frame indices.
fn pixel_weight(p: f64, x: usize, soft: bool) -> f64 {
    let u = (x as f64 + 0.5) / W as f64;
    if !soft {
        return f64::from(u8::from(p >= u));
    }
    let z = ((1.5 * p - u) * 2.0).clamp(0.0, 1.0);
    z * z * (3.0 - 2.0 * z)
}

fn picture_oracle(hard: &[u8], soft: &[u8], fps: usize) -> Result<(usize, u8, u8)> {
    assert_eq!(hard.len(), soft.len());
    let begin = fps;
    let span = fps / 2;
    let step = NATIVE / fps;
    let mut changed = 0;
    let mut mid = None;
    for (i, (a, b)) in hard
        .chunks_exact(FRAME)
        .zip(soft.chunks_exact(FRAME))
        .enumerate()
    {
        if !(begin..begin + span).contains(&i) {
            assert_eq!(
                a, b,
                "{fps}p affected a frame outside the original seam: {i}"
            );
            let expected = if i < begin {
                (false, BEFORE_SOURCE_FIRST + i * step)
            } else {
                (true, AFTER_SOURCE_FIRST + (i - begin) * step)
            };
            for output in [a, b] {
                assert_eq!(physical_code(output, false), expected);
                assert_eq!(physical_code(output, true), expected);
            }
            continue;
        }
        let n0 = BEFORE_SOURCE_FIRST + i * step;
        let n1 = AFTER_SOURCE_FIRST + (i - begin) * step;
        let p = (i - begin) as f64 / span as f64;
        if i == begin {
            assert_eq!(a, b, "p=0 must retain the exact outgoing frame");
        }
        for x in 0..W {
            let w0 = pixel_weight(p, x, false);
            let w1 = pixel_weight(p, x, true);
            for y in 0..H {
                let t = y * W + x;
                let l = f64::from(source_luma(false, n0, x, y));
                let r = f64::from(source_luma(true, n1, x, y));
                for (observed, weight) in [(a[t], w0), (b[t], w1)] {
                    let expected = l + (r - l) * weight;
                    let discrepancy = i32::from(observed) - expected.round() as i32;
                    // C versus Rust rounding expression may differ by a last
                    // bit only on a true mathematical half-byte tie.
                    let tie = (expected.fract() - 0.5).abs() < 1e-10;
                    ensure!(discrepancy==0 || tie && discrepancy.abs()==1,
                        "{fps}p programme {i} ({x},{y}) physical {n0}/{n1}, w={weight:.6}: expected {expected:.5}, observed {observed}");
                }
                changed += usize::from(a[t] != b[t]);
            }
        }
        if i == begin + span / 2 {
            for picture in [a, b] {
                assert_eq!(physical_code(picture, false), (true, n1));
                assert_eq!(physical_code(picture, true), (false, n0));
            }
            let at = 60 * W + W / 2;
            ensure!(
                a[at].abs_diff(b[at]) >= 30,
                "published feather had no measurable interior effect"
            );
            mid = Some((a[at], b[at]));
        }
    }
    let (a, b) = mid.context("missing exact interior seam frame")?;
    assert!(changed > span * Y / 6);
    Ok((changed, a, b))
}

#[test]
fn v1_and_metadata_only_v2_are_byte_exact_and_published_feather_changes_real_roi_only() -> Result<()>
{
    let tools = MediaTools::discover()?;
    let dir = tempfile::tempdir()?;
    let a = dir.path().join("old side #A.mp4");
    let b = dir.path().join("new side #B.mp4");
    make_source(&tools, &a, false)?;
    make_source(&tools, &b, true)?;
    let originals = [fs::read(&a)?, fs::read(&b)?];
    let (legacy, metadata, edited, id) = store_presets(dir.path())?;
    let (old, seam) = timeline(&tools, &a, &b, legacy)?;
    let mut same = old.clone();
    same.set_transition_graph(seam, OVERLAP_MS, metadata)?;
    let mut softer = same.clone();
    softer.set_transition_graph(seam, OVERLAP_MS, edited)?;
    assert_eq!(
        softer
            .transition_graph(seam)
            .unwrap()
            .published_value(id, PublishedField::RevealFeather),
        Some(FEATHER)
    );
    assert_eq!(old.transitions, softer.transitions);
    assert_eq!(old.video_spans(), softer.video_spans());
    let project = dir.path().join("user project.kadrs");
    softer.save(&project)?;
    let project_before = fs::read(&project)?;
    assert_eq!(Timeline::load(&project)?, softer);
    for fps in [24, 60, 120] {
        let v1 = dir.path().join(format!("legacy-{fps}.mp4"));
        let v2 = dir.path().join(format!("metadata-{fps}.mp4"));
        let v2_delta = dir.path().join(format!("value-{fps}.mp4"));
        render(&tools, &old, fps, &v1)?;
        render(&tools, &same, fps, &v2)?;
        render(&tools, &softer, fps, &v2_delta)?;
        let old_bytes = fs::read(&v1)?;
        assert_eq!(
            fs::read(&v2)?,
            old_bytes,
            "Metadata alone changed an encoded {fps}p programme with identical graph"
        );
        let original = video(&tools, &v1, fps)?;
        let changed = video(&tools, &v2_delta, fps)?;
        let (pixels, mid_old, mid_new) = picture_oracle(&original, &changed, fps as usize)?;
        let old_audio = audio(&tools, &v1)?;
        let edited_audio = audio(&tools, &v2_delta)?;
        assert_eq!(
            old_audio.0, edited_audio.0,
            "{fps}p AAC payload or packet clock changed"
        );
        assert_eq!(
            old_audio.1, edited_audio.1,
            "{fps}p decoded stereo PCM changed"
        );
        // Before, equally overlapping and after the 1.0–1.5s sound seam.
        let (la, lb) = (
            tone(&old_audio.1, 22_800, 400.),
            tone(&old_audio.1, 22_800, 880.),
        );
        let (ma, mb) = (
            tone(&old_audio.1, 58_800, 400.),
            tone(&old_audio.1, 58_800, 880.),
        );
        let (ra, rb) = (
            tone(&old_audio.1, 94_800, 400.),
            tone(&old_audio.1, 94_800, 880.),
        );
        ensure!(
            la > 0.15 && lb < 0.005 && ra < 0.005 && rb > 0.15,
            "{fps}p missing separate audible before/after tones: {la},{lb},{ra},{rb}"
        );
        ensure!(
            (0.45..0.55).contains(&(ma / la)) && (0.45..0.55).contains(&(mb / rb)),
            "{fps}p audio seam was not a real crossfade: {ma}/{la}, {mb}/{rb}"
        );
        println!("{fps}p metadata MP4 byte-exact, {pixels} changed seam luma pixels, midpoint Y {mid_old}→{mid_new}, AAC exact, tone blend {:.3}/{:.3}",ma/la,mb/rb);
        assert!(render(&tools, &softer, fps, &v1).is_err());
        assert_eq!(fs::read(&v1)?, old_bytes);
    }
    let active = AtomicBool::new(false);
    let preview = render_transition_parameter_ab(
        &tools,
        &same,
        &softer,
        seam,
        id,
        PublishedField::RevealFeather,
        &active,
    )?;
    assert_eq!(
        (preview.width, preview.height, preview.fps),
        (W as u32, H as u32, 30)
    );
    assert!(
        (31..44).contains(&preview.frame),
        "not a true interior A/B frame"
    );
    assert_eq!(preview.before.len(), 4 * Y);
    assert_eq!(preview.after.len(), 4 * Y);
    let separation = preview
        .before
        .chunks_exact(4)
        .zip(preview.after.chunks_exact(4))
        .filter(|(x, y)| x[0].abs_diff(y[0]) >= 15)
        .count();
    assert!(
        separation > 500,
        "A/B did not render a measurable soft edge"
    );
    assert!(render_transition_parameter_ab(
        &tools,
        &same,
        &softer,
        seam,
        id,
        PublishedField::RevealFeather,
        &AtomicBool::new(true)
    )
    .is_err());
    assert_eq!(fs::read(project)?, project_before);
    assert_eq!(fs::read(&a)?, originals[0]);
    assert_eq!(fs::read(&b)?, originals[1]);
    Ok(())
}

#[test]
fn actual_ktransition_io_preserves_old_wire_and_canonical_aliases_and_refuses_bad_imports(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (v1, v2, varied, id) = store_presets(dir.path())?;
    let old_path = dir.path().join("legacy hard sweep.ktransition");
    let legacy = fs::read(&old_path)?;
    let old_wire: Value = serde_json::from_slice(&legacy)?;
    assert_eq!(old_wire["version"], 1);
    assert!(old_wire.get("published").is_none());
    let old_copy = dir.path().join("v1 copied on reopen.ktransition");
    v1.save_new(&old_copy)?;
    assert_eq!(legacy, fs::read(old_copy)?);
    let v2_file = dir
        .path()
        .join("soft authored published preset.ktransition");
    let v2_bytes = fs::read(&v2_file)?;
    let wire: Value = serde_json::from_slice(&v2_bytes)?;
    assert_eq!(wire["version"], 2);
    assert_eq!(wire["published"].as_array().unwrap().len(), 1);
    assert_eq!(wire["published"][0].as_object().unwrap().len(), 3);
    assert_eq!(wire["published"][0]["label"], NAME);
    assert_eq!(wire["published"][0]["node"], id.0);

    let malformed = dir.path().join("rejected .ktransition");
    let try_bad = |value: &Value| -> Result<()> {
        let exact = serde_json::to_vec(value)?;
        fs::write(&malformed, &exact)?;
        assert!(
            TransitionPreset::load(&malformed).is_err(),
            "Accepted malformed control {value}"
        );
        assert_eq!(fs::read(&malformed)?, exact);
        Ok(())
    };
    let edits = [
        ("/version", json!(1)),
        ("/version", json!(3)),
        ("/published", json!([])),
        ("/published", Value::Null),
        ("/published/0/node", json!(0)),
        ("/published/0/node", json!(65000)),
        ("/published/0/field", json!("constant_value")),
        ("/published/0/label", json!("bad\nlabel")),
        ("/published/0/label", json!("слой".repeat(11))),
    ];
    for (key, value) in edits {
        let mut bad = wire.clone();
        *bad.pointer_mut(key).unwrap() = value;
        try_bad(&bad)?;
    }
    let mut missing = wire.clone();
    missing.as_object_mut().unwrap().remove("published");
    try_bad(&missing)?;
    let mut smuggle = old_wire.clone();
    smuggle["published"] = json!([]);
    try_bad(&smuggle)?;
    let mut duplicate = wire.clone();
    duplicate["published"]
        .as_array_mut()
        .unwrap()
        .push(wire["published"][0].clone());
    try_bad(&duplicate)?;
    let mut injected = wire.clone();
    injected["published"][0]["value"] = json!(0.2);
    try_bad(&injected)?;
    let mut unreachable = wire.clone();
    unreachable["graph"]["nodes"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "id": 64, "kind": { "type":"constant", "value":0.125 }
        }));
    unreachable["published"][0]["node"] = json!(64);
    unreachable["published"][0]["field"] = json!("constant_value");
    try_bad(&unreachable)?;
    let mut invalid = wire.clone();
    let authored = invalid["graph"]["nodes"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|n| n["id"] == id.0)
        .unwrap();
    authored["kind"]["feather"] = json!(0.251);
    try_bad(&invalid)?;
    let oversize = vec![b' '; 64 * 1024 + 1];
    fs::write(&malformed, &oversize)?;
    assert!(TransitionPreset::load(&malformed).is_err());
    assert_eq!(fs::read(&malformed)?, oversize);

    let mut reorder = varied.clone();
    reorder.graph.nodes.reverse();
    reorder.set_published_label(id, PublishedField::RevealFeather, "Новый край".into())?;
    assert_eq!(
        reorder.published_value(id, PublishedField::RevealFeather),
        Some(FEATHER)
    );
    reorder.unpublish_parameter(id, PublishedField::RevealFeather)?;
    assert_eq!(reorder.version, PRESET_VERSION);
    let without = dir
        .path()
        .join("unpublished but keeps authored soft edge.ktransition");
    reorder.save_new(&without)?;
    let read = TransitionPreset::load(&without)?;
    assert!(read.published.is_empty());
    assert!(
        matches!(read.graph.nodes.iter().find(|n|n.id==id).unwrap().kind,
        GraphNodeKind::Reveal { feather,.. } if feather==FEATHER)
    );

    let mut constant = TransitionPreset::twin_drift();
    let control = constant
        .graph
        .nodes
        .iter_mut()
        .find(|n| matches!(n.kind, GraphNodeKind::Progress { .. }))
        .unwrap();
    control.kind = GraphNodeKind::Constant { value: 0.125 };
    let constant_id = control.id;
    constant.publish_parameter(PublishedParameter {
        node: constant_id,
        field: PublishedField::ConstantValue,
        label: "Доля входящего".into(),
    })?;
    constant.set_published_value(constant_id, PublishedField::ConstantValue, 0.625)?;
    let constant_disk = dir.path().join("published constant.ktransition");
    constant.save_new(&constant_disk)?;
    let constant_read = TransitionPreset::load(&constant_disk)?;
    assert_eq!(
        constant_read.published_value(constant_id, PublishedField::ConstantValue),
        Some(0.625)
    );
    assert!(
        matches!(constant_read.graph.nodes.iter().find(|n|n.id==constant_id).unwrap().kind,
        GraphNodeKind::Constant{value} if value==0.625)
    );
    assert!(v2.save_new(&v2_file).is_err());
    assert_eq!(fs::read(v2_file)?, v2_bytes);
    assert_eq!(fs::read(old_path)?, legacy);
    Ok(())
}
