//! Independent true composed stereo-sample, physical video and AAC oracle.
//! The FFmpeg tap adds a separate raw output after the actual production
//! terminal audio pad; the acceptance MP4 is also rendered without any tap.
#![cfg(target_os = "linux")]
use anyhow::{ensure, Context, Result};
use kadrs::{
    a1_gain_envelope::{A1GainEnvelope, A1GainKey},
    a1_gain_render::verify_a1_gain_source,
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    media::MediaTools,
    native_v1::NativeV1,
    timeline::{AudioClip, Timeline},
    track_locks::Lane,
};
use serde_json::Value;
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::AtomicBool,
};

const W: usize = 160;
const H: usize = 96;
const YUV: usize = W * H * 3 / 2;
const RATE: usize = 48_000;
const TOTAL: usize = 120_000;
const A_START: usize = 123 * 48;
const A_IN: usize = 137 * 48;
const A_LEN: usize = (2400 - 137) * 48;
const A_END: usize = A_START + A_LEN;
const C_START: usize = 47 * 48;
const C_IN: usize = 221 * 48;
const C_END: usize = C_START + (2638 - 221) * 48;
const BASE_A: f32 = 0.625;
const BASE_C: f32 = 0.4375;
const K: [(usize, u16); 7] = [
    (0, 800),
    (400, 281),
    (401, 1741),
    (24317, 192),
    (66413, 1862),
    (66414, 544),
    (A_LEN - 1, 971),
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
fn ffprobe(t: &MediaTools, p: &Path, args: &[&str]) -> Result<Value> {
    Ok(serde_json::from_slice(&run(Command::new(
        t.ffmpeg().with_file_name("ffprobe"),
    )
    .args(["-v", "error"])
    .args(args)
    .args(["-of", "json"])
    .arg(p))?)?)
}
fn n(v: &Value) -> Result<u64> {
    v.as_u64()
        .or_else(|| v.as_str()?.parse().ok())
        .with_context(|| format!("invalid pts/num {v}"))
}
fn input_sample(role: usize, i: usize, c: usize) -> i16 {
    let t = i as f64 / RATE as f64;
    let sin = |a: f64| (std::f64::consts::TAU * a).sin();
    let k = role as f64;
    let side = c as f64;
    let a = 0.105 + 0.025 * side + 0.018 * sin(4.23 * t + 0.15 * k + 0.1 * side);
    let x = a * sin((349. + 122. * k + 250. * side) * t + (63. + 21. * k + 18. * side) * t * t)
        + 0.046 * sin((1429. + 301. * k - 180. * side) * t + 0.085 * sin(11.3 * t + side))
        + 0.006
            * ((((i * 619 + 19 * c + 71 * role) ^ (i * 57 + 83 * c + 29 * role)) % 107) as f64
                / 53.
                - 1.);
    (32767. * x).round() as i16
}
fn wave(p: &Path, seed: usize, rate: u32, channels: u16) -> Result<()> {
    let count = 3 * RATE;
    let bytes = (count * 2 * channels as usize) as u32;
    let mut out = b"RIFF".to_vec();
    out.extend((36 + bytes).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16_u32.to_le_bytes());
    for x in [1u16, channels] {
        out.extend(x.to_le_bytes());
    }
    for x in [rate, rate * channels as u32 * 2] {
        out.extend(x.to_le_bytes());
    }
    for x in [channels * 2, 16] {
        out.extend(x.to_le_bytes());
    }
    out.extend(b"data");
    out.extend(bytes.to_le_bytes());
    for i in 0..count {
        for c in 0..channels as usize {
            out.extend(input_sample(seed, i, c).to_le_bytes());
        }
    }
    fs::write(p, out)?;
    Ok(())
}
fn make_video(t: &MediaTools, p: &Path, fps: usize) -> Result<()> {
    let graph=format!(
        "nullsrc=s={W}x{H}:r={fps}:d=2,geq=lum='if(between(Y,5,22),if(lt(X,12),218,if(gte(X,144),33,33+185*mod(floor(N/pow(2,floor(X/12)-1)),2))),47+mod(5*X+9*Y+33*N,140))':cb=93:cr=161"
    );
    run(ff(t)
        .args([
            "-f",
            "lavfi",
            "-i",
            &graph,
            "-map",
            "0:v:0",
            "-an",
            "-vf",
            "setsar=1,format=yuv420p",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "11",
            "-bf",
            "2",
            "-g",
            &fps.to_string(),
            "-threads:v",
            "1",
            "-enc_time_base:v",
            &format!("1:{fps}"),
            "-video_track_timescale",
            "120000",
            "-movflags",
            "+faststart",
        ])
        .arg(p))?;
    let meta = ffprobe(
        t,
        p,
        &[
            "-show_frames",
            "-show_streams",
            "-show_entries",
            "stream=codec_type,time_base,duration_ts,avg_frame_rate:frame=pts,duration,pict_type",
        ],
    )?;
    let f = meta["frames"]
        .as_array()
        .context("decoded source pictures")?;
    ensure!(
        meta["streams"].as_array().is_some_and(|v| v.len() == 1)
            && meta["streams"][0]["time_base"] == "1/120000"
            && f.len() == 2 * fps
            && f.iter().any(|a| a["pict_type"] == "B")
    );
    let ts = (120000 / fps) as u64;
    for (i, z) in f.iter().enumerate() {
        ensure!(n(&z["pts"])? == i as u64 * ts && n(&z["duration"])? == ts);
    }
    Ok(())
}
fn make(t: &MediaTools, d: &Path, fps: usize, native: bool) -> Result<(Timeline, u64)> {
    let v = d.join("physical original.mp4");
    let a = d.join("A1 asymmetric samples.wav");
    let b = d.join("A2 asymmetric exterior.wav");
    make_video(t, &v, fps)?;
    wave(&a, 0, RATE as u32, 2)?;
    wave(&b, 1, RATE as u32, 2)?;
    let mut p = Timeline::default();
    p.base.width = W as u32;
    p.base.height = H as u32;
    p.base.fps = fps as u32;
    let media = t.probe(&v)?;
    p.append_video(media.clone())?;
    p.append_video(media)?;
    p.base.trim(0, 250, 1500)?;
    p.base.trim(1, 500, 1750)?;
    let mut target = 0;
    for (lane, f, in_ms, out_ms, start_ms, gain) in [
        (0, a, 137, 2400, 123, BASE_A),
        (1, b, 221, 2638, 47, BASE_C),
    ] {
        let id = p.fresh_id()?;
        if lane == 0 {
            target = id;
        }
        p.audio.push(AudioClip {
            id,
            path: f,
            source_duration_ms: 3000,
            in_ms,
            out_ms,
            start_ms,
            gain,
            track: lane,
        });
    }
    if native {
        p.native_v1 = Some(NativeV1::from_legacy(&p)?);
    }
    p.validate()?;
    Ok((p, target))
}
fn gain(target: u64, points: &[(usize, u16)]) -> A1GainEnvelope {
    A1GainEnvelope {
        clip_id: target,
        visible_samples: A_LEN as u64,
        keys: points
            .iter()
            .map(|&(sample, gain_permille)| A1GainKey {
                sample: sample as u64,
                gain_permille,
            })
            .collect(),
    }
}
fn paths(t: &MediaTools, d: &Path, tag: &str) -> Result<(MediaTools, PathBuf)> {
    let dir = d.join(tag);
    fs::create_dir(&dir)?;
    let raw = dir.join("observed float audio.raw");
    let log = dir.join("observed graph.txt");
    let graph = dir.join("tee actual terminal audio.ffgraph");
    let ffmpeg = t.ffmpeg().canonicalize()?;
    let text = format!(
        "#!/usr/bin/env python3\nimport os,sys,pathlib\nreal={:?}\nraw={:?}\nlog={:?}\ntap={:?}\n",
        ffmpeg.to_str().context("ffmpeg path")?,
        raw.to_str().context("f32 path")?,
        log.to_str().context("audit log")?,
        graph.to_str().context("tap graph")?
    );
    let code = r#"a=sys.argv[1:]
if '[audio]' in a and '[video]' in a and '-c:a' in a and a[a.index('-c:a')+1]=='aac':
 opts=[p for p in ('-/filter_complex','-filter_complex_script') if p in a]
 assert len(opts)==1,a
 idx=a.index(opts[0])+1
 source=pathlib.Path(a[idx]).read_text()
 assert source.rstrip().endswith('[audio]'),source[-500:]
 pathlib.Path(log).write_text(source)
 # Transparent local instrumentation of the audio SINK only; absolute
 # path of the new graph does not change FFmpeg cwd or source lookups.
 pathlib.Path(tap).write_text(source.rstrip()[:-7]+'[pre_aac];\n[pre_aac]asplit=outputs=2[audio][observer]')
 a[idx]=tap
 a += ['-map','[observer]','-vn','-c:a','pcm_f32le','-f','f32le',raw]
os.execv(real,[real]+a)
"#;
    let wrapper = dir.join("ffmpeg");
    fs::write(&wrapper, text + code)?;
    fs::set_permissions(wrapper, fs::Permissions::from_mode(0o700))?;
    symlink(t.ffmpeg().with_file_name("ffprobe"), dir.join("ffprobe"))?;
    // Entire test binary contains a single test. Select the wrapper only
    // while constructing this local MediaTools instance, then restore.
    let prev = std::env::var_os("FFMPEG_DIR");
    std::env::set_var("FFMPEG_DIR", &dir);
    let constructed = MediaTools::discover();
    if let Some(p) = prev {
        std::env::set_var("FFMPEG_DIR", p);
    } else {
        std::env::remove_var("FFMPEG_DIR");
    }
    Ok((constructed?, raw))
}
fn decode_raw(x: Vec<u8>) -> Vec<[f32; 2]> {
    assert!(x.len().is_multiple_of(8));
    x.chunks_exact(8)
        .map(|s| {
            [
                f32::from_le_bytes(s[..4].try_into().unwrap()),
                f32::from_le_bytes(s[4..].try_into().unwrap()),
            ]
        })
        .collect()
}
fn decode_audio(t: &MediaTools, p: &Path) -> Result<Vec<[f32; 2]>> {
    Ok(decode_raw(run(ff(t).arg("-i").arg(p).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ]))?))
}
fn adts(t: &MediaTools, p: &Path) -> Result<Vec<u8>> {
    run(ff(t).arg("-i").arg(p).args([
        "-map", "0:a:0", "-vn", "-c:a", "copy", "-f", "adts", "pipe:1",
    ]))
}
fn physical(t: &MediaTools, p: &Path, fps: usize) -> Result<Vec<u8>> {
    let r = run(ff(t).arg("-i").arg(p).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "yuv420p",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?;
    ensure!(r.len() == YUV * fps * 5 / 2);
    for (i, pix) in r.chunks_exact(YUV).enumerate() {
        let lit = |c: usize| pix[12 * W + 6 + 12 * c] >= 129;
        let got = (1..12).fold(0, |a, c| a + (usize::from(lit(c)) << (c - 1)));
        let want = if i < 5 * fps / 4 {
            fps / 4 + i
        } else {
            fps / 2 + i - 5 * fps / 4
        };
        ensure!(
            lit(0) && !lit(12) && got == want,
            "{fps} Program {i}: physical actual {got} expected {want}"
        );
    }
    Ok(r)
}
fn clocks(t: &MediaTools, p: &Path, fps: usize) -> Result<(Value, Value)> {
    let v=ffprobe(t,p,&["-select_streams","v:0","-show_streams","-show_frames","-show_entries",
        "stream=time_base,duration_ts,avg_frame_rate,nb_frames:frame=pts,best_effort_timestamp,duration"])?;
    let a = ffprobe(
        t,
        p,
        &[
            "-select_streams",
            "a:0",
            "-show_streams",
            "-show_packets",
            "-show_entries",
            "stream=time_base,duration_ts,sample_rate,channels:packet=pts,dts,duration",
        ],
    )?;
    let st = &v["streams"][0];
    ensure!(
        st["time_base"] == format!("1/{fps}") && n(&st["duration_ts"])? == (5 * fps / 2) as u64
    );
    let fr = v["frames"].as_array().context("Program pts")?;
    ensure!(fr.len() == 5 * fps / 2);
    for (i, z) in fr.iter().enumerate() {
        ensure!(n(&z["pts"])? == i as u64 && z["pts"] == z["best_effort_timestamp"]);
    }
    let snd = &a["streams"][0];
    ensure!(
        snd["time_base"] == "1/48000"
            && snd["channels"] == 2
            && n(&snd["duration_ts"])? == TOTAL as u64
    );
    Ok((v, a))
}
fn plain(c: usize, i: usize, role: usize) -> f32 {
    let (start, end, from, g) = [
        (A_START, A_END, A_IN, BASE_A),
        (C_START, C_END, C_IN, BASE_C),
    ][role];
    if !(start..end).contains(&i) {
        return 0.;
    }
    f32::from(input_sample(role, from + i - start, c)) * (g / 32768.)
}
fn slope(x: usize, points: &[(usize, u16)]) -> f64 {
    if x == A_LEN - 1 {
        return f64::from(points[points.len() - 1].1) / 1000.;
    }
    let v = points
        .windows(2)
        .find(|p| (p[0].0..p[1].0).contains(&x))
        .unwrap();
    let p = (x - v[0].0) as f64 / (v[1].0 - v[0].0) as f64;
    // Barycentric form, independent of renderer's generated sample expression.
    ((1. - p) * f64::from(v[0].1) + p * f64::from(v[1].1)) / 1000.
}
fn predict(i: usize, c: usize, shape: &[(usize, u16)]) -> f32 {
    let x = plain(c, i, 0);
    let other = plain(c, i, 1);
    if (A_START..A_END).contains(&i) {
        (f64::from(x) * slope(i - A_START, shape)) as f32 + other
    } else {
        x + other
    }
}
fn numeric(
    base: &[[f32; 2]],
    active: &[[f32; 2]],
    shape: &[(usize, u16)],
    zero: bool,
) -> Result<f32> {
    ensure!(base.len() == TOTAL && active.len() == TOTAL);
    let mut worst = 0f32;
    let mut fingerprint = 0usize;
    for i in 0..TOTAL {
        if !(A_START..A_END).contains(&i) {
            ensure!(
                base[i].map(f32::to_bits) == active[i].map(f32::to_bits),
                "changed pre-AAC exterior at {i}"
            );
        }
        for c in 0..2 {
            let ref0 = plain(c, i, 0) + plain(c, i, 1);
            let ref1 = predict(i, c, shape);
            worst = worst.max((active[i][c] - ref1).abs());
            if (active[i][c] - base[i][c]).abs() > 0.002 {
                fingerprint += 1;
            }
            ensure!(
                (base[i][c] - ref0).abs() < 3.5e-7 && (active[i][c] - ref1).abs() < 3.5e-7,
                "sample {i} channel {c}: composed A {:.9} want {:.9}; B {:.9} want {:.9}",
                base[i][c],
                ref0,
                active[i][c],
                ref1
            );
            if zero {
                ensure!((active[i][c] - plain(c, i, 1)).abs() < 3.5e-7);
            }
        }
    }
    ensure!(fingerprint > 100_000, "effect accidentally passthrough");
    Ok(worst)
}
fn predictor_codec(t: &MediaTools, d: &Path) -> Result<Vec<[f32; 2]>> {
    let raw = d.join("independent math f32le.raw");
    let out = d.join("independently encoded math.m4a");
    let mut bytes = Vec::with_capacity(TOTAL * 8);
    for i in 0..TOTAL {
        for j in 0..2 {
            bytes.extend(predict(i, j, &K).to_le_bytes());
        }
    }
    fs::write(&raw, bytes)?;
    run(ff(t)
        .args(["-f", "f32le", "-ar", "48000", "-ac", "2", "-i"])
        .arg(&raw)
        .args(["-c:a", "aac", "-b:a", "192k", "-movie_timescale", "48000"])
        .arg(&out))?;
    decode_audio(t, &out)
}
fn compare_decoded(actual: &[[f32; 2]], expect: &[[f32; 2]]) -> Result<(f64, i32)> {
    ensure!(actual.len() == expect.len() && (TOTAL..TOTAL + 1024).contains(&actual.len()));
    let loss = |d: i32| {
        ((200..TOTAL - 200)
            .map(|i| {
                (0..2)
                    .map(|j| {
                        f64::from(
                            (actual[i][j] - expect[i.checked_add_signed(d as isize).unwrap()][j])
                                .powi(2),
                        )
                    })
                    .sum::<f64>()
            })
            .sum::<f64>()
            / (2 * (TOTAL - 400)) as f64)
            .sqrt()
    };
    let min = (-5i32..=5)
        .min_by(|&x, &y| loss(x).total_cmp(&loss(y)))
        .unwrap();
    ensure!(
        min == 0 && loss(0) < 0.009,
        "AAC timeline lag {min} and error {:.6}",
        loss(0)
    );
    Ok((loss(0), min))
}

#[test]
fn original_a1_envelope_all_samples_two_audio_lanes_native_legacy_picture_and_aac() -> Result<()> {
    let t = MediaTools::discover()?;
    let temp = tempfile::tempdir()?;
    for (fps, native) in [(24, false), (60, false), (120, true)] {
        let d = temp.path().join(format!("{fps}"));
        fs::create_dir(&d)?;
        let (base, target) = make(&t, &d, fps, native)?;
        let mut active = base.clone();
        let e = gain(target, &K);
        active.set_a1_gain_envelope(e.clone())?;
        let origin = serde_json::to_vec(&base)?;
        let settings = ExportSettings {
            width: W as u32,
            height: H as u32,
            fps: fps as u32,
            video_rate: VideoRate::Crf(0),
            audio_kbps: 192,
        };
        let out_a = d.join("unmodified Full.mp4");
        let out_b = d.join("actual envelope Full.mp4");
        let out_u = d.join("unity Full.mp4");
        let out_c = d.join("explicitly cleared Full.mp4");
        render_with_settings(&t, &base, &out_a, &settings, |_| {})?;
        render_with_settings(&t, &active, &out_b, &settings, |_| {})?;
        let mut unity = base.clone();
        unity.set_a1_gain_envelope(gain(target, &[(0, 1000), (400, 1000), (A_LEN - 1, 1000)]))?;
        render_with_settings(&t, &unity, &out_u, &settings, |_| {})?;
        let saved = d.join("ordinary saved v38 at an alternate path.kadrs");
        active.save(&saved)?;
        ensure!(serde_json::from_slice::<Value>(&fs::read(&saved)?)?["version"] == 38);
        let mut confirmed = Timeline::load(&saved)?;
        ensure!(confirmed.a1_gain_envelope.as_ref() == Some(&e));
        confirmed.clear_a1_gain_envelope(target)?;
        ensure!(
            serde_json::to_vec(&confirmed)? == origin,
            "clear changes unrelated state"
        );
        render_with_settings(&t, &confirmed, &out_c, &settings, |_| {})?;
        let a = fs::read(&out_a)?;
        ensure!(
            a == fs::read(&out_u)? && a == fs::read(&out_c)?,
            "unity or clear must use byte-identical legacy path"
        );
        ensure!(
            clocks(&t, &out_a, fps)? == clocks(&t, &out_b, fps)?
                && physical(&t, &out_a, fps)? == physical(&t, &out_b, fps)?
        );
        ensure!(adts(&t, &out_a)? != adts(&t, &out_b)?);
        let (tapped0, raw0) = paths(&t, &d, "tapA")?;
        let (tapped1, raw1) = paths(&t, &d, "tapB")?;
        render_with_settings(
            &tapped0,
            &base,
            &d.join("real A observed graph.mp4"),
            &settings,
            |_| {},
        )?;
        render_with_settings(
            &tapped1,
            &active,
            &d.join("real B observed graph.mp4"),
            &settings,
            |_| {},
        )?;
        let v0 = decode_raw(fs::read(raw0)?);
        let v1 = decode_raw(fs::read(raw1)?);
        let max = numeric(&v0, &v1, &K, false)?;
        let actual = decode_audio(&t, &out_b)?;
        let old = decode_audio(&t, &out_a)?;
        let (rmse, lag) = compare_decoded(&actual, &predictor_codec(&t, &d)?)?;
        ensure!(
            old.iter()
                .zip(&actual)
                .filter(|(a, b)| (a[0] - b[0]).abs() > 0.002)
                .count()
                > 50_000
        );
        let exterior_count = (0..A_START)
            .chain(A_END..TOTAL)
            .filter(|&i| old[i] != actual[i])
            .count();
        eprintln!("{fps} fps {}: {TOTAL} ×2 exact pre-AAC sample clocks, max numeric {max:.9}, AAC independently encoded RMSE {rmse:.6} lag {lag}, AAC decoded exterior differing pairs {exterior_count} (not claimed untouched)",
            if native{"Native V1"}else{"ordinary"});
        if fps == 120 {
            let shape = [(0, 0), (A_LEN - 1, 0)];
            let mut a2_only = base.clone();
            a2_only.set_a1_gain_envelope(gain(target, &shape))?;
            let (tap_z, p_z) = paths(&t, &d, "tapZero")?;
            render_with_settings(
                &tap_z,
                &a2_only,
                &d.join("A1 zero still contains A2.mp4"),
                &settings,
                |_| {},
            )?;
            numeric(&v0, &decode_raw(fs::read(p_z)?), &shape, true)?;
            let mut locked = active.clone();
            locked.set_edit_lock(Lane::Audio(0), true)?;
            let prior = serde_json::to_vec(&locked)?;
            ensure!(
                locked.clear_a1_gain_envelope(target).is_err()
                    && locked
                        .set_a1_gain_envelope(gain(target, &[(0, 500), (A_LEN - 1, 1200)]))
                        .is_err()
            );
            ensure!(serde_json::to_vec(&locked)? == prior);
            let locked_out = d.join("authored A1 locked Full.mp4");
            render_with_settings(&t, &locked, &locked_out, &settings, |_| {})?;
            ensure!(fs::read(locked_out)? == fs::read(&out_b)?);
            let bare = serde_json::to_vec(&base)?;
            let mut invalid = base.clone();
            let other = invalid.audio[1].id;
            ensure!(invalid.set_a1_gain_envelope(gain(other, &K)).is_err());
            let mut wrong = e.clone();
            wrong.visible_samples -= 1;
            ensure!(invalid.set_a1_gain_envelope(wrong).is_err());
            ensure!(serde_json::to_vec(&invalid)? == bare);
            let v = serde_json::from_slice::<Value>(&fs::read(&saved)?)?;
            for (version, wrong_shape) in [(37, false), (38, true)] {
                let mut malformed = v.clone();
                malformed["version"] = Value::from(version);
                if wrong_shape {
                    malformed["timeline"]["a1_gain_envelope"] = Value::Null;
                }
                let path = d.join(format!("bad schema {version}.kadrs"));
                fs::write(&path, serde_json::to_vec(&malformed)?)?;
                ensure!(Timeline::load(&path).is_err());
            }
            let fake = d.join("actual unsupported 44100 mono.wav");
            wave(&fake, 0, 44100, 1)?;
            ensure!(verify_a1_gain_source(&t, &fake, &AtomicBool::new(false)).is_err());
            ensure!(
                verify_a1_gain_source(&t, &base.audio[0].path, &AtomicBool::new(true)).is_err()
            );
            invalid = active;
            invalid.audio[0].path = fake;
            let invalid_out = d.join("must not publish wrong actual WAV.mp4");
            ensure!(
                render_with_settings(&t, &invalid, &invalid_out, &settings, |_| {}).is_err()
                    && !invalid_out.exists()
            );
        }
    }
    Ok(())
}
