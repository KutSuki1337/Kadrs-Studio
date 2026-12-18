//! Independent end-to-end programme evidence. The production FFmpeg graph's
//! actual PCM before AAC is observed with a test-only terminal sink split.
//! The expected gain curve here is not supplied by the Impact renderer.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    impact::ImpactPulse,
    impact_duck_offset::ImpactDuckOffset,
    impact_v2::{ImpactChroma, ImpactChromaDirection},
    media::{command, MediaTools},
    timeline::{AudioClip, Timeline},
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const W: usize = 128;
const H: usize = 72;
const N: usize = 96_000;
const LEFT_F: f64 = 761.0;
const RIGHT_F: f64 = 433.0;

fn ff(tools: &MediaTools) -> Command {
    let mut cmd = command(tools.ffmpeg());
    cmd.args(["-v", "error", "-nostdin", "-filter_threads", "1"]);
    cmd
}
fn checked(cmd: &mut Command) -> Result<Vec<u8>> {
    let out = cmd.output().with_context(|| format!("run {cmd:?}"))?;
    ensure!(
        out.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}
fn feed(cmd: &mut Command, data: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<()> {
    let mut p = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("start fixture {cmd:?}"))?;
    let mut input = p.stdin.take().context("fixture input")?;
    let write = data(&mut input);
    drop(input);
    let o = p.wait_with_output()?;
    ensure!(
        o.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    write
}

fn fixture(tools: &MediaTools, d: &Path, fps: usize) -> Result<Timeline> {
    let video = d.join("Color rail stable source.mp4");
    let mut c = ff(tools);
    c.args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-s"])
        .arg(format!("{W}x{H}"))
        .arg("-framerate")
        .arg(fps.to_string())
        .args([
            "-i",
            "pipe:0",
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
        ])
        .arg(&video);
    feed(&mut c, |input| {
        let n = W * H;
        let mut frame = vec![0; n * 3 / 2];
        for k in 0..2 * fps {
            for y in 0..H {
                for x in 0..W {
                    frame[y * W + x] = if y < 4 && x < 40 {
                        if k & (1 << (x / 4)) != 0 {
                            220
                        } else {
                            18
                        }
                    } else {
                        45 + (x * 2 + y * 3 + k / 2).rem_euclid(113) as u8
                    };
                }
            }
            for j in 0..n / 4 {
                frame[n + j] = (74 + (j % 71)) as u8;
                frame[n + n / 4 + j] = (160 - (j % 37)) as u8;
            }
            input.write_all(&frame)?;
        }
        Ok(())
    })?;
    let wav = d.join("Unshifted stereo timing master.wav");
    feed(
        ff(tools)
            .args([
                "-f",
                "f32le",
                "-ar",
                "48000",
                "-ac",
                "2",
                "-i",
                "pipe:0",
                "-c:a",
                "pcm_f32le",
            ])
            .arg(&wav),
        |input| {
            let mut b = Vec::with_capacity(N * 8);
            for i in 0..N {
                let t = i as f64 / 48_000.;
                let a = 0.036
                    + 0.132 * (std::f64::consts::TAU * LEFT_F * t + 0.2).sin()
                    + 0.020 * (std::f64::consts::TAU * (LEFT_F + 109.) * t).cos();
                let c = -0.014
                    + 0.083 * (std::f64::consts::TAU * RIGHT_F * t + 0.8).cos()
                    + 0.027 * (std::f64::consts::TAU * (RIGHT_F + 67.) * t).sin();
                for x in [a, c] {
                    b.extend((x as f32).to_le_bytes());
                }
            }
            input.write_all(&b)?;
            Ok(())
        },
    )?;
    let mut p = Timeline::default();
    (p.base.width, p.base.height, p.base.fps) = (W as u32, H as u32, fps as u32);
    p.append_video(tools.probe(&video)?)?;
    let id = p.fresh_id()?;
    p.audio.push(AudioClip {
        id,
        path: wav,
        source_duration_ms: 2_000,
        in_ms: 0,
        out_ms: 2_000,
        start_ms: 0,
        gain: 0.85,
        track: 0,
    });
    p.validate()?;
    Ok(p)
}

fn pos(t: &MediaTools, d: &Path, n: &str) -> Result<(MediaTools, PathBuf, PathBuf)> {
    let dir = d.join(format!("tap {n}"));
    fs::create_dir(&dir)?;
    let raw = dir.join("observed raw f32le");
    let orig = dir.join("unmodified graph.txt");
    let tap = dir.join("audio split graph.txt");
    let real = t.ffmpeg().canonicalize()?;
    let form = format!(
        "#!/usr/bin/env python3\nimport os, sys, pathlib\nreal={:?}\nraw={:?}\noriginal={:?}\nobserve={:?}\n",
        real.to_str().context("real ffmpeg")?,
        raw.to_str().context("internal observer path")?,
        orig.to_str().context("original graph path")?,
        tap.to_str().context("observer graph path")?,
    );
    let observer = r#"a=sys.argv[1:]
if '[audio]' in a and '[video]' in a and '-c:a' in a and a[a.index('-c:a')+1]=='aac':
 opts=[p for p in ('-/filter_complex','-filter_complex_script') if p in a]
 assert len(opts)==1,opts
 ix=a.index(opts[0])+1
 g=pathlib.Path(a[ix]).read_text()
 assert g.rstrip().endswith('[audio]'),g[-400:]
 pathlib.Path(original).write_text(g)
 pathlib.Path(observe).write_text(g.rstrip()[:-7]+'[pre_aac];\n[pre_aac]asplit=outputs=2[audio][observer]')
 a[ix]=observe
 a+=['-map','[observer]','-vn','-c:a','pcm_f32le','-f','f32le',raw]
os.execv(real,[real]+a)
"#;
    let wrapper = dir.join("ffmpeg");
    fs::write(&wrapper, form + observer)?;
    fs::set_permissions(wrapper, fs::Permissions::from_mode(0o700))?;
    symlink(real.with_file_name("ffprobe"), dir.join("ffprobe"))?;
    let previous = std::env::var_os("FFMPEG_DIR");
    // Rust's test binary has a single test. Restore before creating anything
    // else; the observer is held only by this local MediaTools instance.
    std::env::set_var("FFMPEG_DIR", &dir);
    let tools = MediaTools::discover();
    if let Some(previous) = previous {
        std::env::set_var("FFMPEG_DIR", previous);
    } else {
        std::env::remove_var("FFMPEG_DIR");
    }
    Ok((tools?, raw, orig))
}
fn f32_stereo(bytes: &[u8]) -> Vec<[f32; 2]> {
    assert_eq!(bytes.len() % 8, 0);
    bytes
        .chunks_exact(8)
        .map(|a| {
            [
                f32::from_le_bytes(a[..4].try_into().unwrap()),
                f32::from_le_bytes(a[4..].try_into().unwrap()),
            ]
        })
        .collect()
}
fn decode_audio(tools: &MediaTools, p: &Path) -> Result<Vec<[f32; 2]>> {
    let raw = checked(ff(tools).arg("-i").arg(p).args([
        "-map",
        "0:a",
        "-vn",
        "-c:a",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ]))?;
    Ok(f32_stereo(&raw))
}
fn ffprobe(tools: &MediaTools, p: &Path, args: &[&str]) -> Result<Value> {
    let mut cmd = command(&tools.ffmpeg().canonicalize()?.with_file_name("ffprobe"));
    let j = checked(cmd.args(["-v", "error", "-of", "json"]).args(args).arg(p))?;
    Ok(serde_json::from_slice(&j)?)
}
fn clock(tools: &MediaTools, p: &Path, fps: usize) -> Result<(Value, Value)> {
    let mut v = ffprobe(
        tools,
        p,
        &[
            "-select_streams",
            "v:0",
            "-show_packets",
            "-show_data_hash",
            "sha256",
            "-show_streams",
            "-show_entries",
            "packet=pts,dts,duration,data_hash:stream=time_base,duration_ts",
        ],
    )?;
    assert_eq!(v["streams"][0]["time_base"], format!("1/{fps}"));
    assert_eq!(v["streams"][0]["duration_ts"], 2 * fps);
    let rows = v["packets"].as_array_mut().context("video packet PTS")?;
    let mut counts = vec![0; 2 * fps];
    for row in rows {
        row.as_object_mut().unwrap().remove("pos");
        let i = row["pts"].as_u64().context("packet PTS")? as usize;
        counts[i] += 1;
        assert!(row["data_hash"]
            .as_str()
            .is_some_and(|x| x.starts_with("SHA256:")));
    }
    assert!(counts.into_iter().all(|n| n == 1));
    let mut a = ffprobe(
        tools,
        p,
        &[
            "-select_streams",
            "a:0",
            "-show_packets",
            "-show_streams",
            "-show_entries",
            "packet=pts,dts,duration:stream=time_base,duration_ts,channels,codec_name",
        ],
    )?;
    assert_eq!(a["streams"][0]["time_base"], "1/48000");
    assert_eq!(a["streams"][0]["duration_ts"], N);
    assert_eq!(a["streams"][0]["channels"], 2);
    assert_eq!(a["streams"][0]["codec_name"], "aac");
    for row in a["packets"].as_array_mut().context("AAC packet clock")? {
        row.as_object_mut().unwrap().remove("pos");
    }
    Ok((v, a))
}
fn video_raw(tools: &MediaTools, p: &Path, fps: usize) -> Result<Vec<u8>> {
    let b = checked(ff(tools).arg("-i").arg(p).args([
        "-map",
        "0:v",
        "-an",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "yuv420p",
        "-threads:v",
        "1",
        "-c:v",
        "rawvideo",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?;
    assert_eq!(b.len(), 2 * fps * W * H * 3 / 2);
    Ok(b)
}
fn actual_pulses() -> Vec<ImpactPulse> {
    // Front and tail support intentionally cross Program edges in both
    // directions; overlapping middle two must compose by max, not sum.
    [
        (41, 1200, 1310, 63, 2537, 0.71, 0.42, 0.62),
        (42, 33000, 143, 37, 2047, 0.79, 0.66, 0.73),
        (43, 33313, 1803, 167, 1777, 0.85, 0.35, 0.83),
        (44, 95027, 2907, 79, 1577, 0.76, 0.50, 0.71),
    ]
    .into_iter()
    .map(
        |(id, peak_sample, attack_samples, hold_samples, decay_samples, intensity, flash, duck)| {
            ImpactPulse {
                id,
                peak_sample,
                attack_samples,
                hold_samples,
                decay_samples,
                intensity,
                flash,
                duck,
            }
        },
    )
    .collect()
}

fn unshifted_gain(i: usize, p: &ImpactPulse, delta: i32) -> f64 {
    let x = i as i64 - p.peak_sample as i64 - i64::from(delta);
    let a = i64::from(p.attack_samples);
    let h = i64::from(p.hold_samples);
    let d = i64::from(p.decay_samples);
    let shape = if x < 0 {
        if x <= -a {
            0.
        } else {
            (a + x) as f64 / a as f64
        }
    } else if x <= h {
        1.
    } else if x < h + d {
        (h + d - x) as f64 / d as f64
    } else {
        0.
    };
    shape * f64::from(p.intensity) * f64::from(p.duck)
}
fn independent_aac(t: &MediaTools, path: &Path, f32s: &[[f32; 2]]) -> Result<()> {
    feed(
        ff(t)
            .args([
                "-f", "f32le", "-ar", "48000", "-ac", "2", "-i", "pipe:0", "-c:a", "aac", "-b:a",
                "192k",
            ])
            .arg(path),
        |input| {
            let mut b = Vec::with_capacity(f32s.len() * 8);
            for v in f32s {
                for s in v {
                    b.extend(s.to_le_bytes());
                }
            }
            input.write_all(&b)?;
            Ok(())
        },
    )
}

#[test]
fn program_duck_is_at_exact_sample_pairs_and_never_shifts_frames_or_clocks() -> Result<()> {
    let root = tempfile::tempdir()?;
    let t = MediaTools::discover()?;
    let pulses = actual_pulses();
    let chroma = BTreeMap::from([(
        42,
        ImpactChroma {
            amount: 4,
            direction: ImpactChromaDirection::Right,
            offset_samples: -247,
        },
    )]);
    let arrangements = [
        ("legacy", Vec::new()),
        ("plus", vec![(41, -9600), (42, 1), (44, 2000)]),
        (
            "minus",
            vec![(41, -2000), (42, -1), (43, 2400), (44, -9600)],
        ),
    ];
    for fps in [24usize, 60, 120] {
        let d = root.path().join(format!("{fps}p"));
        fs::create_dir(&d)?;
        let project = fixture(&t, &d, fps)?;
        let make = |pulses, offsets| {
            let mut cut = project.clone();
            cut.set_impact_state_with_duck_offsets(pulses, chroma.clone(), offsets)?;
            Ok::<_, anyhow::Error>(cut)
        };
        let exp = |p: &Timeline, tool: &MediaTools, m: &Path| {
            let settings = ExportSettings {
                video_rate: VideoRate::Crf(0),
                audio_kbps: 192,
                ..ExportSettings::from_timeline(p)
            };
            render_with_settings(tool, p, m, &settings, |_| {})
        };
        let dry = make(
            pulses
                .iter()
                .map(|p| ImpactPulse { duck: 0., ..*p })
                .collect(),
            BTreeMap::new(),
        )?;
        let (observe, dry_raw, _) = pos(&t, &d, "dry")?;
        let dry_mp4 = d.join("fixed picture without duck.mp4");
        exp(&dry, &observe, &dry_mp4)?;
        let observed_dry = f32_stereo(&fs::read(dry_raw)?);
        assert_eq!(observed_dry.len(), N);
        let (v_pts, a_pts) = clock(&t, &dry_mp4, fps)?;
        let raw_video = video_raw(&t, &dry_mp4, fps)?;
        for (k, b) in raw_video.chunks_exact(W * H * 3 / 2).enumerate() {
            let id = (0..10)
                .filter(|x| b[W + 4 * x + 2] > 128)
                .map(|x| 1 << x)
                .sum::<usize>();
            assert_eq!(id, k, "physical picture ID not equal to authored ordinal");
        }
        let mut old_file = None;
        let mut old_wire = None;
        for (name, list) in &arrangements {
            let map = list
                .iter()
                .map(|&(id, n)| Ok((id, ImpactDuckOffset::new(n)?)))
                .collect::<Result<BTreeMap<_, _>>>()?;
            let cut = make(pulses.clone(), map)?;
            let p = d.join(format!("{name}.kadrs"));
            cut.save(&p)?;
            let wire = fs::read(&p)?;
            let v: Value = serde_json::from_slice(&wire)?;
            let after = Timeline::load(&p)?;
            assert_eq!(after, cut);
            assert_eq!(after.impact_pulses, pulses);
            assert_eq!(after.impact_chroma, chroma);
            if list.is_empty() {
                assert_eq!(v["version"], 25);
                old_wire = Some(wire);
            } else {
                assert_eq!(v["version"], 51);
            }
            let m = d.join(format!("{name}-actual.mp4"));
            exp(&after, &t, &m)?;
            assert_eq!(video_raw(&t, &m, fps)?, raw_video);
            assert_eq!(clock(&t, &m, fps)?, (v_pts.clone(), a_pts.clone()));
            let (observe, raw, _) = pos(&t, &d, name)?;
            let tapped = d.join(format!("{name}-observed.mp4"));
            exp(&after, &observe, &tapped)?;
            assert_eq!(fs::read(&tapped)?, fs::read(&m)?);
            let computed = f32_stereo(&fs::read(raw)?);
            assert_eq!(computed.len(), N);
            let mut expected = Vec::with_capacity(N);
            let mut max = 0.0f32;
            let mut touched = 0usize;
            let mut both = 0usize;
            for i in 0..N {
                let each = pulses.iter().map(|p| {
                    unshifted_gain(
                        i,
                        p,
                        list.iter()
                            .find(|(id, _)| *id == p.id)
                            .map_or(0, |(_, n)| *n),
                    )
                });
                let weights = each.collect::<Vec<_>>();
                let largest = weights.iter().copied().fold(0.0, f64::max);
                if largest > 0. {
                    touched += 1;
                }
                if weights.iter().filter(|x| **x > 0.).count() > 1 {
                    both += 1;
                }
                let expected_value =
                    observed_dry[i].map(|v| (f64::from(v) * (1. - largest)) as f32);
                if largest == 0. {
                    assert_eq!(computed[i], observed_dry[i]);
                }
                for c in 0..2 {
                    max = max.max((computed[i][c] - expected_value[c]).abs());
                }
                expected.push(expected_value);
            }
            assert!(
                max <= 2.0e-7 && touched > 2000 && both > 50,
                "{fps}/{name} {max} {touched} {both}"
            );
            let ind = d.join(format!("{name}-independent.m4a"));
            independent_aac(&t, &ind, &expected)?;
            let real = decode_audio(&t, &m)?;
            let reference = decode_audio(&t, &ind)?;
            assert_eq!(real.len(), reference.len());
            assert!(real.len() >= N);
            let score = |lag: i64| {
                let start = 64usize;
                (start..N - start)
                    .map(|i| {
                        (0..2)
                            .map(|c| {
                                (f64::from(real[i][c])
                                    - f64::from(reference[(i as i64 + lag) as usize][c]))
                                .powi(2)
                            })
                            .sum::<f64>()
                    })
                    .sum::<f64>()
                    / (2 * (N - 2 * start)) as f64
            };
            let lag = (-3..=3)
                .min_by(|a, b| score(*a).total_cmp(&score(*b)))
                .unwrap();
            let rmse = score(0).sqrt();
            assert!(
                rmse < 0.0015 && lag == 0,
                "{fps}/{name} decoded AAC rms={rmse} lag={lag}"
            );
            if list.is_empty() {
                old_file = Some(fs::read(&m)?);
            } else {
                assert_ne!(Some(fs::read(&m)?), old_file);
                let mut clear = after;
                clear.set_impact_state_with_duck_offsets(
                    pulses.clone(),
                    chroma.clone(),
                    BTreeMap::new(),
                )?;
                let c = d.join(format!("{name}-reset.kadrs"));
                clear.save(&c)?;
                assert_eq!(Some(fs::read(&c)?), old_wire);
                let cm = d.join(format!("{name}-reset.mp4"));
                exp(&clear, &t, &cm)?;
                assert_eq!(Some(fs::read(&cm)?), old_file);
            }
            eprintln!("Impact exact {fps}p {name}: {touched}/{N} paired samples affected, {both} max-overlap, exact exterior, pre-AAC max {max:e}, decoded independent AAC RMSE {rmse:.9} lag {lag}; {} frames physical + exact encoded video payload clock",2*fps);
        }
    }
    Ok(())
}
