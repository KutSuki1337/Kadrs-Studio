//! Independent actual Program oracle for ordered same-A1 Bell EQ then compressor.
#![cfg(target_os = "linux")]
use anyhow::{ensure, Context, Result};
use kadrs::{
    a1_bell_eq::A1BellEq,
    a1_compressor::A1Compressor,
    a1_effect_chain_render::prepare_a1_effect_chain_audio,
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

// Independent direct-form I, explicit physical history. The terminal stage
// consumes the F32 rounded EQ output. Unlike the production cascade this
// computes each update and mix directly from the generated PCM integers.
struct EqOracle {
    b: [f64; 3],
    a: [f64; 2],
    input: [[f64; 2]; 2],
    output: [[f64; 2]; 2],
}
impl EqOracle {
    fn new(s: A1BellEq) -> Self {
        let w = std::f64::consts::TAU * f64::from(s.center_hz) / 48_000.0;
        let p = w.sin() * 500.0 / f64::from(s.q_milli);
        let amplitude = (f64::from(s.gain_cdb) * std::f64::consts::LN_10 / 4000.0).exp();
        let n = 1.0 + p / amplitude;
        let c = -2.0 * w.cos() / n;
        Self {
            b: [(1.0 + p * amplitude) / n, c, (1.0 - p * amplitude) / n],
            a: [c, (1.0 - p / amplitude) / n],
            input: [[0.0; 2]; 2],
            output: [[0.0; 2]; 2],
        }
    }
    fn stereo(&mut self, input: [f32; 2]) -> [f32; 2] {
        let x = input.map(f64::from);
        let y = std::array::from_fn(|j| {
            self.b[0] * x[j] + self.b[1] * self.input[0][j] + self.b[2] * self.input[1][j]
                - self.a[0] * self.output[0][j]
                - self.a[1] * self.output[1][j]
        });
        self.input = [x, self.input[0]];
        self.output = [y, self.output[0]];
        y.map(|x| x as f32)
    }
}

struct DynamicsOracle {
    rec: [f64; 2],
    threshold: f64,
    slope: f64,
    previous: f64,
}
impl DynamicsOracle {
    fn new(s: A1Compressor) -> Self {
        let tau = [s.attack_ms, s.release_ms].map(|ms| f64::from(ms) * 48.);
        Self {
            rec: tau.map(|n| (-1.0 / n).exp()),
            threshold: (f64::from(s.threshold_cdb) * std::f64::consts::LN_10 / 2000.0).exp(),
            slope: 1.0 - 1000.0 / f64::from(s.ratio_milli),
            previous: 0.0,
        }
    }
    fn stereo(&mut self, input: [f32; 2]) -> [f32; 2] {
        let p = f64::from(input[0]).abs().max(f64::from(input[1]).abs());
        let desired = if p > self.threshold {
            (p / self.threshold).ln() * 20.0 * self.slope / std::f64::consts::LN_10
        } else {
            0.0
        };
        let retain = self.rec[usize::from(desired <= self.previous)];
        self.previous = retain * self.previous + (1.0 - retain) * desired;
        let gain = (-self.previous * std::f64::consts::LN_10 / 20.0).exp();
        input.map(|x| (f64::from(x) * gain) as f32)
    }
}
fn chain_oracle(bell: A1BellEq, compressor: A1Compressor, reversed: bool) -> Vec<[f32; 2]> {
    let mut eq = EqOracle::new(bell);
    let mut dyns = DynamicsOracle::new(compressor);
    (0..TOTAL)
        .map(|i| {
            let bed = [plain(0, i, 1), plain(1, i, 1)];
            if !(A_START..A_END).contains(&i) {
                return bed;
            }
            let input = std::array::from_fn(|j| {
                f32::from(input_sample(0, A_IN + i - A_START, j)) / 32768.0
            });
            let selected = if reversed {
                eq.stereo(dyns.stereo(input))
            } else {
                dyns.stereo(eq.stereo(input))
            };
            std::array::from_fn(|j| selected[j] * BASE_A + bed[j])
        })
        .collect()
}
fn encode_oracle(t: &MediaTools, d: &Path, samples: &[[f32; 2]]) -> Result<Vec<[f32; 2]>> {
    let raw = d.join("independent same-A1 chain stereo f32.raw");
    let out = d.join("independent same-A1 chain separately encoded.m4a");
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
fn native_program_chain_order_independent_pre_aac_and_four_routes() -> Result<()> {
    let t = MediaTools::discover()?;
    let parent = tempfile::tempdir()?;
    let run = AtomicBool::new(false);
    for fps in [24, 60, 120] {
        let d = parent.path().join(format!("real chain {fps}"));
        fs::create_dir(&d)?;
        let (base, id) = make(&t, &d, fps, false)?;
        let bell = A1BellEq {
            clip_id: id,
            visible_samples: A_LEN as u64,
            center_hz: 411,
            q_milli: 1375,
            gain_cdb: if fps == 60 { -1100 } else { -875 },
            enabled: true,
        };
        let comp = A1Compressor {
            clip_id: id,
            visible_samples: A_LEN as u64,
            threshold_cdb: if fps == 60 { -2135 } else { -1837 },
            ratio_milli: if fps == 120 { 20000 } else { 5250 },
            attack_ms: if fps == 60 { 25 } else { 10 },
            release_ms: if fps == 60 { 180 } else { 100 },
            enabled: true,
        };
        let setting = ExportSettings {
            width: W as u32,
            height: H as u32,
            fps: fps as u32,
            video_rate: VideoRate::Crf(0),
            audio_kbps: 192,
        };
        let mut bell_single = base.clone();
        bell_single.set_a1_bell_eq(bell)?;
        let mut comp_single = base.clone();
        comp_single.set_a1_compressor(comp)?;
        let mut paired = bell_single.clone();
        paired.set_a1_compressor(comp)?;
        ensure!(paired.a1_bell_compressor_chain() == Some((&bell, &comp)));
        let save_path = d.join("actual v47 pair.kadrs");
        paired.save(&save_path)?;
        let wire: Value = serde_json::from_slice(&fs::read(&save_path)?)?;
        ensure!(wire["version"] == 47);
        let read = Timeline::load(&save_path)?;
        ensure!(read == paired);
        let mut invalid = wire.clone();
        invalid["version"] = 46.into();
        let bad = d.join("v46 cannot silently read a pair.kadrs");
        fs::write(&bad, serde_json::to_vec(&invalid)?)?;
        ensure!(Timeline::load(&bad).is_err());
        let mut minus_eq = read.clone();
        minus_eq.clear_a1_bell_eq(id)?;
        ensure!(minus_eq == comp_single);
        let mut minus_compressor = read.clone();
        minus_compressor.clear_a1_compressor(id)?;
        ensure!(minus_compressor == bell_single);
        let dry = d.join("dry full.mp4");
        let only_bell = d.join("bell single full.mp4");
        let only_comp = d.join("comp single full.mp4");
        let applied = d.join("paired real full.mp4");
        for (p, out) in [
            (&base, &dry),
            (&bell_single, &only_bell),
            (&comp_single, &only_comp),
            (&read, &applied),
        ] {
            render_with_settings(&t, p, out, &setting, |_| {})?;
        }
        let gold = fs::read(&applied)?;
        for (tag, expected, cb, cc) in [
            (
                "bell-only frozen path",
                &only_bell,
                bell,
                A1Compressor {
                    ratio_milli: 1000,
                    ..comp
                },
            ),
            (
                "compressor-only frozen path",
                &only_comp,
                A1BellEq {
                    gain_cdb: 0,
                    ..bell
                },
                comp,
            ),
            (
                "both bypass",
                &dry,
                A1BellEq {
                    enabled: false,
                    ..bell
                },
                A1Compressor {
                    enabled: false,
                    ..comp
                },
            ),
        ] {
            let mut alternate = base.clone();
            alternate.set_a1_bell_eq(cb)?;
            alternate.set_a1_compressor(cc)?;
            let variant = d.join(format!("{tag}.mp4"));
            render_with_settings(&t, &alternate, &variant, &setting, |_| {})?;
            ensure!(
                fs::read(&variant)? == fs::read(expected)?,
                "{fps} did not preserve {tag} bytes"
            );
            ensure!(fs::read(&variant)? != gold);
        }
        ensure!(
            clocks(&t, &applied, fps)? == clocks(&t, &dry, fps)?
                && physical(&t, &applied, fps)? == physical(&t, &dry, fps)?
        );
        let (actual, raw) = paths(&t, &d, "probe actual terminal shared mix")?;
        let tapped = d.join("actual observed original H264 AAC.mp4");
        render_with_settings(&actual, &paired, &tapped, &setting, |_| {})?;
        ensure!(fs::read(&tapped)? == gold);
        let observed = decode_raw(fs::read(raw)?);
        ensure!(observed.len() == TOTAL);
        let model = chain_oracle(bell, comp, false);
        let wrong = chain_oracle(bell, comp, true);
        let mut worst = 0.0_f32;
        let mut reverse = 0usize;
        let mut wrong_peak = 0.0_f32;
        for (i, sample) in observed.iter().enumerate() {
            if !(A_START..A_END).contains(&i) {
                ensure!(
                    sample.map(f32::to_bits)
                        == [plain(0, i, 1).to_bits(), plain(1, i, 1).to_bits()]
                );
            }
            for j in 0..2 {
                let error = (sample[j] - model[i][j]).abs();
                let wrong_order = (sample[j] - wrong[i][j]).abs();
                worst = worst.max(error);
                wrong_peak = wrong_peak.max(wrong_order);
                reverse += usize::from(wrong_order > 0.001);
            }
        }
        ensure!(
            worst <= 4.5e-7 && reverse >= 15_000 && wrong_peak > 0.035,
            "{fps} exact max {worst} reverse differs {reverse} peak {wrong_peak}"
        );
        let (rmse, lag) = compare_decoded(
            &decode_audio(&t, &applied)?,
            &encode_oracle(&t, &d, &model)?,
        )?;
        let draft = d.join("actual normal Draft.mp4");
        let used = kadrs::compose::render_draft_proxies(
            &t,
            &read,
            &draft,
            &std::collections::BTreeMap::new(),
            &run,
            |_| {},
        )?;
        ensure!(used.is_empty() && adts(&t, &draft)? == adts(&t, &applied)?);
        if fps == 120 {
            let before = read.audio[0].path.clone();
            let original = fs::read(&before)?;
            let stage_path = d.join("private exact chain stage.wav");
            let b = A1BellEq {
                visible_samples: 400,
                ..bell
            };
            let c = A1Compressor {
                visible_samples: 400,
                ..comp
            };
            let proof =
                prepare_a1_effect_chain_audio(&t, &before, 129, 529, &b, &c, &stage_path, &run)?;
            ensure!(proof.samples() == 400 && proof.path() == stage_path);
            proof.revalidate()?;
            drop(proof);
            ensure!(!stage_path.exists() && fs::read(&before)? == original);
            let mut locked = read.clone();
            locked.set_edit_lock(Lane::Audio(0), true)?;
            let unchanged = locked.clone();
            ensure!(
                locked.clear_a1_bell_eq(id).is_err()
                    && locked.clear_a1_compressor(id).is_err()
                    && locked == unchanged
            );
            let wrong_fps = d.join("must not publish at different active rate.mp4");
            ensure!(
                render_with_settings(
                    &t,
                    &read,
                    &wrong_fps,
                    &ExportSettings { fps: 60, ..setting },
                    |_| {}
                )
                .is_err()
                    && !wrong_fps.exists()
            );
            // Real wrong-format source at the expected local extension:
            // both intended stages must fail closed, not publish dry audio.
            let wrong_source = d.join("physical mono 44k chain.wav");
            wave(&wrong_source, 0, 44100, 1)?;
            let mut refused = read.clone();
            refused.audio[0].path = wrong_source;
            let no_publish = d.join("invalid stage may not publish.mp4");
            ensure!(
                render_cancelable(&t, &refused, &no_publish, &run, |_| {}).is_err()
                    && !no_publish.exists()
                    && !d.read_dir()?.any(|x| x
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".kadrs-compose-"))
            );
            let portable = d.join("ordered chain actual portable");
            ensure!(write_portable_copy(&read, &portable, &run)?.assets == 3);
            verify_portable_copy(&portable, &run)?;
            for file in [
                &read.base.clips[0].media.path,
                &read.audio[0].path,
                &read.audio[1].path,
            ] {
                fs::rename(file, file.with_extension("original-absent"))?;
                ensure!(!file.exists());
            }
            let back = Timeline::load(&portable.join("Project.kadrs"))?;
            ensure!(back.a1_bell_compressor_chain() == Some((&bell, &comp)));
            let portable_mp4 = d.join("active relocated full.mp4");
            render_with_settings(&t, &back, &portable_mp4, &setting, |_| {})?;
            ensure!(fs::read(portable_mp4)? == gold);
        }
        eprintln!("REAL {fps}p: {TOTAL} Program stereo pairs, ordered pre-AAC max {worst:.9}; reverse order differs {reverse} values / peak {wrong_peak:.6}; independent decoded AAC RMSE {rmse:.8} lag {lag}; three bypass paths byte exact and video/PTS unchanged");
    }
    Ok(())
}
