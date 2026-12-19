//! Independent actual Compose/FFmpeg oracle for the first static Frame Echo.
//! Physical identities, mask/raster math, and expected two-tap sample values
//! are constructed here, rather than asking Brush to compute its own result.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::{render_with_settings, verify_temporal_frame_echo_clip},
    export_settings::{ExportSettings, VideoRate},
    media::{command, MediaTools},
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    timeline::{AudioClip, Timeline},
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const WIDTH: usize = 160;
const HEIGHT: usize = 96;
const Y: usize = WIDTH * HEIGHT;
const FRAME: usize = Y * 3 / 2;
const RADIUS: f64 = 36.0;
const MIX: u64 = 625;
const LAG: usize = 3;

fn ff(t: &MediaTools) -> Command {
    let mut c = command(t.ffmpeg());
    c.args(["-v", "error", "-nostdin", "-filter_threads", "1"]);
    c
}
fn checked(c: &mut Command) -> Result<Vec<u8>> {
    let done = c.output().with_context(|| format!("start {c:?}"))?;
    ensure!(
        done.status.success(),
        "{c:?} {}",
        String::from_utf8_lossy(&done.stderr)
    );
    Ok(done.stdout)
}

fn make_source(t: &MediaTools, p: &Path, fps: usize, tagged: bool) -> Result<()> {
    let mut c = ff(t);
    let pix_metadata = if tagged {
        "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709"
    } else {
        "setsar=1,setparams=range=unspecified:color_primaries=unknown:color_trc=unknown:colorspace=unknown"
    };
    c.args(["-f", "rawvideo", "-pixel_format", "yuv420p", "-video_size"])
        .arg(format!("{WIDTH}x{HEIGHT}"))
        .arg("-framerate")
        .arg(fps.to_string())
        .args([
            "-i",
            "pipe:0",
            "-vf",
            pix_metadata,
            "-an",
            "-c:v",
            "libx264",
            "-threads:v",
            "1",
            "-preset",
            "ultrafast",
            "-qp",
            "0",
            "-bf",
            "0",
            "-video_track_timescale",
            "120000",
        ]);
    if tagged {
        c.args([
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
        ]);
    }
    c.arg(p);
    let mut process = c
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    let mut input = process.stdin.take().context("raw input")?;
    let mut bytes = vec![0; FRAME];
    for n in 0..2 * fps {
        let marker = 35 + (n * 9 % 90);
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                bytes[y * WIDTH + x] = if y < 6 && x < 40 {
                    if n & (1 << (x / 4)) == 0 {
                        23
                    } else {
                        228
                    }
                } else if (x as isize - marker as isize).abs() <= 5 && (25..70).contains(&y) {
                    218
                } else {
                    36 + ((x * 3 + y * 2 + 9 * n + (x * y % 13)) % 117) as u8
                };
            }
        }
        // Textured individual chroma geometry, not a trivial neutral plane.
        for j in 0..Y / 4 {
            let (x, y) = (j % (WIDTH / 2), j / (WIDTH / 2));
            bytes[Y + j] = (78 + ((x * 5 + y * 3 + n * 7) % 105)) as u8;
            bytes[Y + Y / 4 + j] = (67 + ((x * 3 + y * 4 + n * 5) % 121)) as u8;
        }
        input.write_all(&bytes)?;
    }
    drop(input);
    let output = process.wait_with_output()?;
    ensure!(
        output.status.success(),
        "original: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}
fn fresh(t: &MediaTools, d: &Path, fps: usize) -> Result<(Timeline, u64)> {
    let a = d.join("Progressive Loop 709.mov");
    make_source(t, &a, fps, true)?;
    let audio = d.join("Source stereo twin clicks.wav");
    let audio_curve="aevalsrc=0.12*sin(2*PI*479*t)+0.04*sin(2*PI*1723*t)*between(n\\,14000\\,14180)|0.1*cos(2*PI*613*t)+0.04*cos(2*PI*1967*t)*between(n\\,36000\\,36220):s=48000:d=1.5";
    checked(
        ff(t)
            .args(["-f", "lavfi", "-i", audio_curve, "-c:a", "pcm_s24le"])
            .arg(&audio),
    )?;
    let mut u = Timeline::default();
    (u.base.width, u.base.height, u.base.fps) = (WIDTH as u32, HEIGHT as u32, fps as u32);
    let media = t.probe(&a)?;
    u.append_video(media.clone())?;
    u.trim_video(0, 1500, 1750)?;
    let target = u.append_video(media)?;
    u.trim_video(1, 250, 1250)?;
    let id = u.fresh_id()?;
    u.audio.push(AudioClip {
        id,
        path: audio,
        source_duration_ms: 1500,
        in_ms: 50,
        out_ms: 1130,
        start_ms: 141,
        gain: 0.6,
        track: 0,
    });
    u.validate()?;
    Ok((u, target))
}
fn render(t: &MediaTools, c: &Timeline, p: &Path) -> Result<()> {
    let st = ExportSettings {
        video_rate: VideoRate::Crf(0),
        ..ExportSettings::from_timeline(c)
    };
    render_with_settings(t, c, p, &st, |_| {})?;
    Ok(())
}
fn decode(t: &MediaTools, p: &Path, opts: &[&str]) -> Result<Vec<u8>> {
    checked(ff(t).arg("-i").arg(p).args(opts).arg("pipe:1"))
}
fn video(t: &MediaTools, p: &Path, frames: usize) -> Result<Vec<u8>> {
    let b = decode(
        t,
        p,
        &[
            "-map",
            "0:v:0",
            "-an",
            "-pix_fmt",
            "yuv420p",
            "-fps_mode",
            "passthrough",
            "-threads:v",
            "1",
            "-c:v",
            "rawvideo",
            "-f",
            "rawvideo",
        ],
    )?;
    assert_eq!(b.len(), frames * FRAME);
    Ok(b)
}
fn probe(t: &MediaTools, p: &Path, args: &[&str]) -> Result<Value> {
    let mut c = command(&t.ffmpeg().canonicalize()?.with_file_name("ffprobe"));
    Ok(serde_json::from_slice(&checked(
        c.args(["-v", "error", "-of", "json"]).args(args).arg(p),
    )?)?)
}
fn clocks(t: &MediaTools, p: &Path, fps: usize) -> Result<(Value, Value, Vec<u8>)> {
    let v=probe(t,p,&["-select_streams","v:0","-show_frames","-show_streams","-show_entries","frame=pts,best_effort_timestamp:stream=time_base,duration_ts,color_range,color_primaries,color_transfer,color_space,pix_fmt"])?;
    let w = &v["streams"][0];
    assert_eq!(w["time_base"], format!("1/{fps}"));
    assert_eq!(w["duration_ts"], 5 * fps / 4);
    let seq = v["frames"].as_array().context("physical video timing")?;
    assert_eq!(seq.len(), 5 * fps / 4);
    for (i, p) in seq.iter().enumerate() {
        assert_eq!(p["pts"], i);
        assert_eq!(p["best_effort_timestamp"], i);
    }
    let mut a = probe(
        t,
        p,
        &[
            "-select_streams",
            "a:0",
            "-show_packets",
            "-show_streams",
            "-show_data_hash",
            "sha256",
            "-show_entries",
            "packet=pts,dts,duration,data_hash:stream=codec_name,channels,time_base,duration_ts",
        ],
    )?;
    let aw = &a["streams"][0];
    assert_eq!(aw["time_base"], "1/48000");
    assert_eq!(aw["duration_ts"], 60000);
    assert_eq!(aw["channels"], 2);
    assert_eq!(aw["codec_name"], "aac");
    for j in a["packets"].as_array_mut().context("packet hash")? {
        j.as_object_mut().unwrap().remove("pos");
        assert!(j["data_hash"]
            .as_str()
            .is_some_and(|s| s.starts_with("SHA256:")));
    }
    let raw = decode(
        t,
        p,
        &["-map", "0:a:0", "-vn", "-c:a", "pcm_s16le", "-f", "s16le"],
    )?;
    assert!(raw.len() >= 60000 * 4 && raw.len() % 4 == 0);
    Ok((v, a, raw))
}
fn alpha_at(x: usize, y: usize) -> u64 {
    let distance = (x as f64 + 0.5 - 80.0).hypot(y as f64 + 0.5 - 48.0);
    let edge = ((RADIUS - distance) / 18.).clamp(0., 1.);
    (191.25 * edge * edge * (3. - 2. * edge)).round() as u64
}
fn at(x: usize, y: usize) -> f64 {
    (x as f64 + 0.5 - 80.0).hypot(y as f64 + 0.5 - 48.0)
}
fn alpha_color(current: u8, past: u8, a: u64) -> u8 {
    // Independent convex mix represented by f64; tested luma tolerance
    // permits one code when a decimal operation lands on a tie.
    let m = (a as f64 / 255.) * 0.625;
    ((1. - m) * f64::from(current) + m * f64::from(past)).round() as u8
}
fn physical(frame: &[u8]) -> usize {
    (0..10)
        .filter(|x| frame[WIDTH + 4 * x + 2] > 128)
        .map(|x| 1 << x)
        .sum()
}

#[test]
fn actual_frame_echo_paints_both_physical_frames_and_preserves_a_v() -> Result<()> {
    let root = tempfile::tempdir()?;
    let tools = MediaTools::discover()?;
    for fps in [24usize, 60, 120] {
        let d = root.path().join(format!("{fps}p independent"));
        fs::create_dir(&d)?;
        let (old, id) = fresh(&tools, &d, fps)?;
        let start = fps / 4;
        let length = fps / 2;
        let end = start + length;
        let stroke = TemporalStroke {
            id: 707,
            start_ms: 250,
            end_ms: 750,
            mode: TemporalMode::FrameEcho {
                fps: fps as u32,
                start_frame: start as u64,
                end_frame: end as u64,
                delay_frames: LAG as u8,
                mix_permille: MIX as u16,
                mix_end_permille: None,
            },
            points: vec![BrushPoint { x: 0.5, y: 0.5 }],
            radius: 0.375,
            feather: 0.5,
            strength: 0.75,
        };
        let mut candidate = old.clone();
        candidate.set_temporal_strokes(id, vec![stroke.clone()])?;
        verify_temporal_frame_echo_clip(&tools, &candidate, id, &AtomicBool::new(false))?;
        let project = d.join("combined-causal.kadrs");
        candidate.save(&project)?;
        let doc: Value = serde_json::from_slice(&fs::read(&project)?)?;
        assert_eq!(doc["version"], 52);
        let fresh = Timeline::load(&project)?;
        assert_eq!(fresh, candidate);
        let p = d.join("prior render.mp4");
        let u = d.join("two real images.mp4");
        render(&tools, &old, &p)?;
        render(&tools, &fresh, &u)?;
        let vox = clocks(&tools, &p, fps)?;
        assert_eq!(vox, clocks(&tools, &u, fps)?);
        let (before, after) = (
            video(&tools, &p, 5 * fps / 4)?,
            video(&tools, &u, 5 * fps / 4)?,
        );
        let (mut max_y, mut exterior, mut halo, mut exact_y, mut changed, mut mixt, mut nofeedback) =
            (0u8, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
        for i in 0..5 * fps / 4 {
            let (a, b) = (
                &before[i * FRAME..(i + 1) * FRAME],
                &after[i * FRAME..(i + 1) * FRAME],
            );
            let orig_ordinal = if i < start { 3 * fps / 2 + i } else { i };
            assert_eq!(physical(a), orig_ordinal);
            assert_eq!(physical(b), orig_ordinal);
            if !(start + LAG..end).contains(&i) {
                assert_eq!(a, b, "full-frame bypass at {fps}/{i}");
                exterior += FRAME;
                continue;
            }
            let donor = &before[(i - LAG) * FRAME..(i - LAG + 1) * FRAME];
            let after_donor = &after[(i - LAG) * FRAME..(i - LAG + 1) * FRAME];
            for y in 0..HEIGHT {
                for x in 0..WIDTH {
                    let j = y * WIDTH + x;
                    let coverage = alpha_at(x, y);
                    let value = alpha_color(a[j], donor[j], coverage);
                    let output = b[j];
                    if coverage == 0 {
                        assert_eq!(a[j], output, "outside luma {fps}/{i}/{x}/{y}");
                        exterior += 1;
                    } else {
                        let err = output.abs_diff(value);
                        max_y = max_y.max(err);
                        assert!(err<=1,"luma expected {value}, got {output} at {fps}/{i}/{x}/{y}, A {coverage}, current {}, donor {}",a[j],donor[j]);
                        if err == 0 {
                            exact_y += 1;
                        }
                        if output != a[j] {
                            changed += 1;
                        }
                        if output.min(donor[j]).min(a[j]) < output
                            && output.max(donor[j]).max(a[j]) > output
                        {
                            mixt += 1;
                        }
                        if output.abs_diff(alpha_color(a[j], after_donor[j], coverage)) > 2 {
                            nofeedback += 1;
                        }
                    }
                }
            }
            for plane in 0..2 {
                let plane_start = Y + plane * Y / 4;
                for y in 0..HEIGHT / 2 {
                    for x in 0..WIDTH / 2 {
                        let j = plane_start + y * WIDTH / 2 + x;
                        // Report any differences in the specified chroma
                        // support halo; exact elsewhere, even with textured CbCr.
                        if at(x * 2 + 1, y * 2 + 1) > RADIUS + 5.0 {
                            assert_eq!(a[j], b[j], "unaffected chroma {fps}/{i}/{plane}/{x}/{y}");
                            exterior += 1;
                        } else if at(x * 2 + 1, y * 2 + 1) > RADIUS + 1.5 && a[j] != b[j] {
                            halo += 1;
                        }
                    }
                }
            }
        }
        assert!(
            changed > 1000 && mixt > 700 && nofeedback > 100,
            "{changed} {mixt} {nofeedback}"
        );
        let mut muted = fresh.clone();
        muted.set_temporal_strokes(
            id,
            vec![TemporalStroke {
                strength: 0.,
                ..stroke
            }],
        )?;
        let m = d.join("zero strength exact bypass.mp4");
        render(&tools, &muted, &m)?;
        assert_eq!(fs::read(&m)?, fs::read(&p)?);
        let mut cleared = fresh;
        cleared.set_temporal_strokes(id, Vec::new())?;
        let m = d.join("clear exact bypass.mp4");
        render(&tools, &cleared, &m)?;
        assert_eq!(fs::read(&m)?, fs::read(&p)?);
        eprintln!("Frame Echo 0.79 {fps}p: {} native PTS/source IDs, {LAG} leading current-only, {} donor recipients, {exact_y} exact mixture codes maxY={max_y}; {exterior} unaffected plane samples, {halo} changed outside radius+1.5 in conservative chroma reconstruction support; {mixt} retained both images, {nofeedback} prove no recursion, AAC packets+PCM invariant 60000 logical pairs, Strength0/Clear complete old MP4 equality",5*fps/4,length-LAG);
    }
    Ok(())
}

#[test]
fn frame_echo_refuses_mixed_unknown_color_without_mutating_previous_render() -> Result<()> {
    let root = tempfile::tempdir()?;
    let tools = MediaTools::discover()?;
    let fps = 24usize;
    let (fresh, target) = fresh(&tools, root.path(), fps)?;
    let camera_without_tags = root.path().join("Untagged original.mov");
    make_source(&tools, &camera_without_tags, fps, false)?;
    let untagged = tools.probe(&camera_without_tags)?;
    let stream = probe(
        &tools,
        &camera_without_tags,
        &["-select_streams", "v:0", "-show_streams"],
    )?;
    assert!(stream["streams"][0]["color_space"]
        .as_str()
        .is_none_or(|s| s == "unknown"));
    for (name, target_first) in [("untagged before", false), ("untagged after", true)] {
        let mut baseline = fresh.clone();
        baseline.base.clips[0].media = untagged.clone();
        if target_first {
            baseline.base.move_clip(0, 1)?;
        }
        baseline.validate()?;
        let source_in = (fps / 4) as u64;
        let lag = 3usize;
        let out = source_in + (fps / 2) as u64;
        let mut edited = baseline.clone();
        edited.set_temporal_strokes(
            target,
            vec![TemporalStroke {
                id: 89,
                start_ms: 250,
                end_ms: 750,
                mode: TemporalMode::FrameEcho {
                    fps: fps as u32,
                    start_frame: source_in,
                    end_frame: out,
                    delay_frames: lag as u8,
                    mix_permille: 760,
                    mix_end_permille: None,
                },
                points: vec![BrushPoint { x: 0.5, y: 0.5 }],
                radius: 0.375,
                feather: 0.5,
                strength: 0.75,
            }],
        )?;
        let snapshot = edited.clone();
        let review =
            verify_temporal_frame_echo_clip(&tools, &edited, target, &AtomicBool::new(false))
                .err()
                .context("unsupported mixed color must fail before Apply")?;
        let a = root.path().join(format!("{name} prior.mp4"));
        let b = root.path().join(format!("{name} should not publish.mp4"));
        render(&tools, &baseline, &a)?;
        let reason = render(&tools, &edited, &b)
            .expect_err("unsupported mixed color must fail before MP4 publication");
        assert_eq!(edited, snapshot);
        assert!(!b.exists());
        let stroke = snapshot
            .temporal_strokes
            .get(&target)
            .and_then(|row| row.first())
            .context("test expects active brush")?;
        let mut inactive = edited;
        inactive.set_temporal_strokes(
            target,
            vec![TemporalStroke {
                strength: 0.,
                ..stroke.clone()
            }],
        )?;
        render(&tools, &inactive, &b)?;
        assert_eq!(fs::read(&a)?, fs::read(&b)?, "{name}: unsupported active effect must preserve exact original export with strength disabled");
        eprintln!("{name}: safe no-output active refusal, state unchanged, full 0.78 bypass byte-exact. Review {review:#}; export {reason:#}");
    }
    Ok(())
}
