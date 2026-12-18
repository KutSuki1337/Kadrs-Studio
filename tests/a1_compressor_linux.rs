//! Exact Program and pre-AAC oracle for the separately authored Rust A1 compressor.
#![cfg(target_os = "linux")]
use anyhow::{ensure, Context, Result};
use kadrs::{
    a1_compressor::A1Compressor,
    a1_compressor_render::{prepare_a1_compressor_audio, prove_a1_compressor_source},
    catalog_portable::{verify_portable_copy, write_portable_copy},
    compose::{render_cancelable, render_with_settings},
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
    let sin = |hz: f64| (std::f64::consts::TAU * hz * t).sin();
    let sample = if role == 1 {
        // Unaffected A2: independent tone pair, fully fractional Program positioning.
        0.047 * sin([811., 1423.][c]) + 0.012 * sin([1997., 2591.][c])
    } else {
        // Strong BEFORE trim to detect leaked detector history. The visible
        // small/loud/quiet/loud-R/silence/quiet/loud sections expose all
        // parameters, and the louder channel swaps halfway through.
        let amps = match i.checked_sub(A_IN) {
            None => [0.82, 0.87],
            Some(0..=3839) => [0.045, 0.035],
            Some(3840..=26399) => [0.74, 0.23],
            Some(26400..=45119) => [0.029, 0.021],
            Some(45120..=69599) => [0.25, 0.79],
            Some(69600..=77999) => [0., 0.],
            Some(78000..=91199) => [0.039, 0.05],
            _ => [0.63, 0.37],
        };
        amps[c] * sin([411., 637.][c])
    };
    (sample * 32768.0).round() as i16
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

// Independent coefficient expression and weighted two-term recurrence
// (not the production expm1/one multiply-add update); includes the second
// whole unaffected track and authored volume AFTER the compressor.
fn oracle(spec: A1Compressor) -> Vec<[f32; 2]> {
    let tau = [
        0.001 * f64::from(spec.attack_ms) * RATE as f64,
        0.001 * f64::from(spec.release_ms) * RATE as f64,
    ];
    let decay = tau.map(|n| (-1.0 / n).exp());
    let slope = 1000.0 / f64::from(spec.ratio_milli);
    // Resolve threshold in amplitude once, independent from the production
    // dB offset expression. Silence is mapped directly to target zero.
    let threshold = 10.0f64.powf(f64::from(spec.threshold_cdb) / 2000.0);
    let mut previous = 0.0;
    (0..TOTAL)
        .map(|i| {
            let bed = [plain(0, i, 1), plain(1, i, 1)];
            if !(A_START..A_END).contains(&i) {
                return bed;
            }
            let x: [f64; 2] = std::array::from_fn(|j| {
                f64::from(input_sample(0, A_IN + i - A_START, j)) / 32768.0
            });
            let peak = x[0].abs().max(x[1].abs());
            let wanted = if peak > threshold {
                20.0 * (peak / threshold).log10() * (1.0 - slope)
            } else {
                0.0
            };
            let coeff = decay[usize::from(wanted <= previous)];
            previous = previous * coeff + wanted * (1.0 - coeff);
            let gain = 10.0f64.powf(-previous / 20.0);
            std::array::from_fn(|j| (x[j] * gain) as f32 * BASE_A + bed[j])
        })
        .collect()
}
fn encode_oracle(t: &MediaTools, d: &Path, samples: &[[f32; 2]]) -> Result<Vec<[f32; 2]>> {
    let raw = d.join("analytical compressor stereo f32.raw");
    let out = d.join("analytical compressor separately encoded.m4a");
    let mut bytes = Vec::with_capacity(TOTAL * 8);
    for p in samples {
        bytes.extend(p[0].to_le_bytes());
        bytes.extend(p[1].to_le_bytes());
    }
    fs::write(&raw, bytes)?;
    run(ff(t)
        .args(["-f", "f32le", "-ar", "48000", "-ac", "2", "-i"])
        .arg(&raw)
        .args(["-c:a", "aac", "-b:a", "192k", "-movie_timescale", "48000"])
        .arg(&out))?;
    decode_audio(t, &out)
}

#[test]
fn rust_compressor_program_pcm_aac_bypass_pts_portability_and_guard() -> Result<()> {
    let t = MediaTools::discover()?;
    let temp = tempfile::tempdir()?;
    for (fps, native) in [(24, false), (60, false), (120, false)] {
        let d = temp.path().join(format!("{fps}"));
        fs::create_dir(&d)?;
        let (base, target) = make(&t, &d, fps, native)?;
        let spec = A1Compressor {
            clip_id: target,
            visible_samples: A_LEN as u64,
            threshold_cdb: if fps == 60 { -2030 } else { -1800 },
            ratio_milli: if fps == 60 { 5500 } else { 4000 },
            attack_ms: if fps == 24 { 5 } else { 10 },
            release_ms: if fps == 120 { 175 } else { 100 },
            enabled: true,
        };
        let origin = base.clone();
        let prior = d.join("0.70 canonical dry A1.kadrs");
        base.save(&prior)?;
        let settings = ExportSettings {
            width: W as u32,
            height: H as u32,
            fps: fps as u32,
            video_rate: VideoRate::Crf(0),
            audio_kbps: 192,
        };
        let mut active = base.clone();
        active.set_a1_compressor(spec)?;
        let src = active.audio[0].path.clone();
        let original_source = fs::read(&src)?;
        let saved = d.join("v46 authored compressor.kadrs");
        active.save(&saved)?;
        ensure!(serde_json::from_slice::<Value>(&fs::read(&saved)?)?["version"] == 46);
        let mut reopened = Timeline::load(&saved)?;
        ensure!(reopened.a1_compressor.as_ref() == Some(&spec));
        let old = Timeline::load(&prior)?;
        let a = d.join("dry real Full.mp4");
        let b = d.join("active compressor real Full.mp4");
        render_with_settings(&t, &old, &a, &settings, |_| {})?;
        render_with_settings(&t, &reopened, &b, &settings, |_| {})?;
        let old_file = fs::read(&a)?;
        let new_file = fs::read(&b)?;
        ensure!(old_file != new_file && adts(&t, &a)? != adts(&t, &b)?);
        ensure!(
            clocks(&t, &a, fps)? == clocks(&t, &b, fps)?
                && physical(&t, &a, fps)? == physical(&t, &b, fps)?
        );
        let (ta, ra) = paths(&t, &d, "actual dry float tap")?;
        let (tb, rb) = paths(&t, &d, "actual compressed float tap")?;
        render_with_settings(&ta, &base, &d.join("a tapped.mp4"), &settings, |_| {})?;
        render_with_settings(&tb, &active, &d.join("b tapped.mp4"), &settings, |_| {})?;
        let pre_a = decode_raw(fs::read(ra)?);
        let pre_b = decode_raw(fs::read(rb)?);
        let pred = oracle(spec);
        ensure!(pre_a.len() == TOTAL && pre_b.len() == TOTAL);
        let mut worst = 0_f32;
        let mut differs = 0;
        for i in 0..TOTAL {
            if !(A_START..A_END).contains(&i) {
                ensure!(
                    pre_a[i].map(f32::to_bits) == pre_b[i].map(f32::to_bits),
                    "non-A1 exterior {i}"
                );
            }
            for j in 0..2 {
                let base_model = plain(j, i, 0) + plain(j, i, 1);
                let error = (pre_b[i][j] - pred[i][j]).abs();
                worst = worst.max(error);
                ensure!(
                    (pre_a[i][j] - base_model).abs() < 3.5e-7 && error < 4.5e-7,
                    "phase/amplitude mismatch {fps} {i} {j}: {} vs {}",
                    pre_b[i][j],
                    pred[i][j]
                );
                differs += usize::from((pre_a[i][j] - pre_b[i][j]).abs() > 0.00001);
            }
        }
        ensure!(differs > 95_000, "Compressor accidentally bypassed");
        // Actual tremolo/level response: initial quiet below threshold is
        // unity and steady loud L pushes BOTH channels down (linked).
        let interval_rms = |p: &[[f32; 2]], channel: usize, stretch: std::ops::Range<usize>| {
            let e: f64 = stretch
                .clone()
                .map(|offset| {
                    f64::from(p[A_START + offset][channel] - plain(channel, A_START + offset, 1))
                        .powi(2)
                })
                .sum();
            (e / stretch.len() as f64).sqrt()
        };
        for ch in 0..2 {
            let reduction = |win: std::ops::Range<usize>| {
                interval_rms(&pre_b, ch, win.clone()) / interval_rms(&pre_a, ch, win)
            };
            ensure!((reduction(100..3500) - 1.0).abs() < 2.0e-5);
            let late = reduction(19_000..24_000);
            let early = reduction(3_900..4_300);
            let release_early = reduction(27_000..28_000);
            let release_late = reduction(43_000..44_000);
            ensure!(late < 0.46 && early > late + 0.2 && release_late > release_early + 0.18,
                "behavior controls {fps}/{ch}: early {early} plateau {late}, release {release_early}->{release_late}");
            eprintln!("{fps} channel {ch} relative native gain: attack {early:.4}->{late:.4}, release {release_early:.4}->{release_late:.4}");
        }
        let (rmse, lag) = compare_decoded(&decode_audio(&t, &b)?, &encode_oracle(&t, &d, &pred)?)?;
        let draft = d.join("actual normal Draft.mp4");
        let used = kadrs::compose::render_draft_proxies(
            &t,
            &active,
            &draft,
            &std::collections::BTreeMap::new(),
            &AtomicBool::new(false),
            |_| {},
        )?;
        ensure!(
            used.is_empty() && adts(&t, &draft)? == adts(&t, &b)?,
            "Draft AAC and Full AAC diverged"
        );
        for (tag, variant) in [
            (
                "checkbox disabled",
                A1Compressor {
                    enabled: false,
                    ..spec
                },
            ),
            (
                "enabled ratio 1:1",
                A1Compressor {
                    ratio_milli: 1000,
                    ..spec
                },
            ),
        ] {
            let mut neutral = base.clone();
            neutral.set_a1_compressor(variant)?;
            let dst = d.join(format!("{tag}.mp4"));
            render_with_settings(&t, &neutral, &dst, &settings, |_| {})?;
            ensure!(fs::read(dst)? == old_file, "{tag} not exact bypass");
        }
        reopened.clear_a1_compressor(target)?;
        ensure!(reopened == origin);
        let after_clear = d.join("clear restores wire.kadrs");
        reopened.save(&after_clear)?;
        ensure!(fs::read(after_clear)? == fs::read(prior)?);
        ensure!(fs::read(&src)? == original_source);
        eprintln!("{fps} threshold {}/ratio {}/attack {}ms/release {}ms: {TOTAL} stereo pairs, exact exterior, preAAC max {worst:.9}; independently encoded AAC RMSE {rmse:.7}/lag {lag}; 2 bypasses exact, clocks/pictures exact", spec.threshold_cdb,spec.ratio_milli,spec.attack_ms,spec.release_ms);
        if fps == 120 {
            let forbidden = d.join("active fps override.mp4");
            ensure!(
                render_with_settings(
                    &t,
                    &active,
                    &forbidden,
                    &ExportSettings {
                        fps: 60,
                        ..settings
                    },
                    |_| {}
                )
                .is_err()
                    && !forbidden.exists()
            );
            let check = d.join("prepared exactly 400 selected stereo pairs.wav");
            let one = A1Compressor {
                visible_samples: 400,
                ..spec
            };
            let pcm = prepare_a1_compressor_audio(
                &t,
                &src,
                129,
                529,
                &one,
                &check,
                &AtomicBool::new(false),
            )?;
            ensure!(
                pcm.samples() == 400 && pcm.path() == check && fs::metadata(&check)?.len() >= 3200
            );
            pcm.revalidate()?;
            let actual = decode_audio(&t, &check)?;
            ensure!(actual.len() == 400);
            // Physical 400-pair first window at 120p starts from zero
            // gain reduction EVEN with the preceding source samples hot.
            let first = actual[0][0];
            let untrimmed = f32::from(input_sample(0, 129, 0)) / 32768.0;
            ensure!(first.abs() <= untrimmed.abs() && first.abs() > 0.99 * untrimmed.abs());
            drop(pcm);
            ensure!(!check.exists());
            let mut locked = active.clone();
            locked.set_edit_lock(Lane::Audio(0), true)?;
            let before = locked.clone();
            ensure!(locked.clear_a1_compressor(target).is_err() && locked == before);
            let bad = d.join("wrong physical layout.wav");
            wave(&bad, 0, 44100, 1)?;
            ensure!(prove_a1_compressor_source(&t, &bad, &AtomicBool::new(false)).is_err());
            let mut bad_project = active.clone();
            bad_project.audio[0].path = bad;
            let refused = d.join("bad audio must not publish.mp4");
            ensure!(
                render_cancelable(&t, &bad_project, &refused, &AtomicBool::new(false), |_| {})
                    .is_err()
                    && !refused.exists()
                    && !d.read_dir()?.any(|x| x
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".kadrs-compose-"))
            );
            // Reopen from an actual portable copy after removing every
            // authored locator. The filter state and the A2 remain exact.
            let bundle = d.join("compressor portable with all physical inputs");
            let go = AtomicBool::new(false);
            let saved_bundle = write_portable_copy(&active, &bundle, &go)?;
            ensure!(saved_bundle.assets == 3);
            verify_portable_copy(&bundle, &go)?;
            for old in [
                &active.base.clips[0].media.path,
                &active.audio[0].path,
                &active.audio[1].path,
            ] {
                fs::rename(old, old.with_extension("held-original"))?;
                ensure!(!old.exists());
            }
            let relocated = Timeline::load(&bundle.join("Project.kadrs"))?;
            ensure!(relocated.a1_compressor.as_ref() == Some(&spec));
            let portable_movie = d.join("reopened portable rendered.mp4");
            render_with_settings(&t, &relocated, &portable_movie, &settings, |_| {})?;
            ensure!(fs::read(portable_movie)? == new_file);
        }
    }
    Ok(())
}
