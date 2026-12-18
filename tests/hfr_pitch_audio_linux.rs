//! Independent FFmpeg witness for real physical HFR source files, pre-AAC
//! timestamps and audibly distinct 144→60 / 240→60 pitch (no atempo oracle).
#![cfg(target_os = "linux")]
use anyhow::{ensure, Context, Result};
use kadrs::{
    a1_gain_envelope::{A1GainEnvelope, A1GainKey},
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    hfr_pitch_audio::HfrPitchAudio,
    media::MediaTools,
    retime::Retime,
    timeline::{AudioClip, Timeline},
};
use serde_json::Value;
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
};

const PROGRAM_FPS: usize = 60;
const S: usize = 48_000;
const W: usize = 160;
const H: usize = 96;
const BYTES: usize = W * H * 3 / 2;
const BED_START: usize = 7 * 48;
const BED_IN: usize = 13 * 48;
const MARK: [(usize, usize, usize); 12] = [
    (93, 19, 17),
    (1231, 41, 22),
    (13649, 21, 29),
    (23797, 29, 25),
    (41113, 13, 21),
    (47689, 37, 19),
    (48331, 11, 27),
    (66409, 31, 23),
    (79757, 35, 29),
    (91103, 15, 23),
    (95311, 17, 23),
    (95789, 29, 19),
];
const STATIONS: [(usize, usize, f64, f64); 5] = [
    (5152, 10323, 984., 1632.),
    (16240, 20301, 1260., 2124.),
    (27411, 36921, 768., 1488.),
    (54121, 63239, 1644., 2352.),
    (69539, 77421, 1116., 1680.),
];

fn run(cmd: &mut Command) -> Result<Vec<u8>> {
    let o = cmd.output().with_context(|| format!("start {cmd:?}"))?;
    ensure!(
        o.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    Ok(o.stdout)
}
fn ff(t: &MediaTools) -> Command {
    let mut c = Command::new(t.ffmpeg());
    c.args([
        "-y",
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
fn ffprobe(t: &MediaTools, p: &Path, a: &[&str]) -> Result<Value> {
    Ok(serde_json::from_slice(&run(Command::new(
        t.ffmpeg().with_file_name("ffprobe"),
    )
    .args(["-v", "error"])
    .args(a)
    .args(["-of", "json"])
    .arg(p))?)?)
}
fn n(a: &Value) -> Result<i64> {
    a.as_i64()
        .or_else(|| a.as_str()?.parse().ok())
        .with_context(|| format!("bad numeric metadata: {a}"))
}
fn stereo(fps: usize, i: usize, ch: usize) -> i16 {
    let mut s = 0.0;
    for (j, &(a, b, l, r)) in STATIONS.iter().enumerate() {
        if !(a..b).contains(&i) {
            continue;
        }
        let f = if ch == 0 { l } else { r }
            + if fps == 240 {
                96. + 96. * ch as f64
            } else {
                0.
            };
        let e = ((i - a).min(b - i) as f64 / 312.).min(1.0);
        s += (0.24 + 0.05 * ch as f64)
            * (e * std::f64::consts::FRAC_PI_2).sin().powi(2)
            * (std::f64::consts::TAU * f * ((i - a) as f64 / S as f64)
                + 0.27 * j as f64
                + 0.34 * ch as f64)
                .sin();
    }
    for (j, &(i0, off, sg)) in MARK.iter().enumerate() {
        let x = (i as f64 - (i0 + off * ch) as f64) / (sg as f64);
        if x.abs() > 4.75 {
            continue;
        }
        s += (0.51 + 0.116 * ch as f64 - 0.015 * (j % 7) as f64)
            * (-x * x * 0.5).exp()
            * (x * (1.2 + 0.17 * ch as f64)).cos();
    }
    (s * 32768.).round() as i16
}
fn bed(i: usize, ch: usize) -> i16 {
    let l = i as f64 / S as f64;
    let x = std::f64::consts::TAU * l;
    ((0.039 * (x * (137. + 84. * ch as f64) + 0.26 * (1.7 * x).cos()).sin()
        + 0.017 * (x * (391. + 108. * ch as f64)).cos())
        * 32768.)
        .round() as i16
}
fn wav(
    p: &Path,
    rate: u32,
    channels: u16,
    pairs: usize,
    mut f: impl FnMut(usize, usize) -> i16,
) -> Result<()> {
    let bytes = (pairs * 2 * channels as usize) as u32;
    let mut r = Vec::with_capacity(44 + bytes as usize);
    r.extend(b"RIFF");
    r.extend((36 + bytes).to_le_bytes());
    r.extend(b"WAVEfmt ");
    r.extend(16_u32.to_le_bytes());
    for x in [1u16, channels] {
        r.extend(x.to_le_bytes());
    }
    for x in [rate, rate * channels as u32 * 2] {
        r.extend(x.to_le_bytes());
    }
    for x in [channels * 2, 16] {
        r.extend(x.to_le_bytes());
    }
    r.extend(b"data");
    r.extend(bytes.to_le_bytes());
    for i in 0..pairs {
        for k in 0..channels as usize {
            r.extend(f(i, k).to_le_bytes());
        }
    }
    fs::write(p, r)?;
    Ok(())
}
fn make(t: &MediaTools, d: &Path, fps: usize) -> Result<(PathBuf, PathBuf)> {
    let source = d.join(format!("Physical stereo {fps}.mov"));
    let silent = d.join(format!("Independent trailing video {fps}.mp4"));
    let orig = d.join(format!("Original independent PCM {fps}.wav"));
    wav(&orig, S as u32, 2, 2 * S, |i, c| stereo(fps, i, c))?;
    // Two redundant physical luma rails. Separately decoded image IDs, never
    // computed from the timeline's promised fps during assertions.
    let graph=format!(
        "nullsrc=s={W}x{H}:r={fps}:d=2,geq=lum='if(or(between(Y,6,20),between(Y,76,90)),if(lt(X,12),225,if(gte(X,132),25,25+200*mod(floor(N/pow(2,floor(X/12)-1)),2))),42+mod(5*X+9*Y+33*N,152))':cb=94:cr=161"
    );
    // geq uses addition of two boolean comparisons, not human color/label.
    let graph = graph.replace(
        "or(between(Y,6,20),between(Y,76,90))",
        "(between(Y,6,20)+between(Y,76,90))",
    );
    run(ff(t)
        .args(["-f", "lavfi", "-i", &graph])
        .arg("-i")
        .arg(&orig)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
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
            "720000",
            "-movie_timescale",
            "48000",
            "-c:a",
            "pcm_s16le",
            "-movflags",
            "+faststart",
        ])
        .arg(&source))?;
    let end = "color=c=0x80904f:s=160x96:r=60:d=0.25";
    run(ff(t)
        .args([
            "-f",
            "lavfi",
            "-i",
            end,
            "-an",
            "-vf",
            "setsar=1,format=yuv420p",
            "-c:v",
            "libx264",
            "-threads:v",
            "1",
            "-crf",
            "11",
        ])
        .arg(&silent))?;
    Ok((source, silent))
}
fn pixels(t: &MediaTools, p: &Path) -> Result<Vec<u8>> {
    run(ff(t).arg("-i").arg(p).args([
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
    ]))
}
fn id(frame: &[u8], y: usize) -> Result<usize> {
    let bit = |i: usize| frame[y * W + 6 + 12 * i] > 127;
    ensure!(bit(0) && !bit(11), "physical rail not present at y={y}");
    Ok((1..11).map(|i| usize::from(bit(i)) << (i - 1)).sum())
}
fn source_check(t: &MediaTools, p: &Path, fps: usize) -> Result<()> {
    let v = ffprobe(
        t,
        p,
        &[
            "-select_streams",
            "v:0",
            "-show_streams",
            "-show_frames",
            "-show_entries",
            "stream=time_base,avg_frame_rate,start_pts,duration_ts:frame=pts,duration,pict_type",
        ],
    )?;
    let f = v["frames"].as_array().context("real source frames")?;
    let st = &v["streams"][0];
    let ticks = 720000 / fps;
    ensure!(
        f.len() == fps * 2
            && st["time_base"] == "1/720000"
            && st["avg_frame_rate"] == format!("{fps}/1")
            && n(&st["start_pts"])? == 0
            && n(&st["duration_ts"])? == 1440000
            && f.iter().any(|w| w["pict_type"] == "B")
    );
    for (i, w) in f.iter().enumerate() {
        ensure!(n(&w["pts"])? == (i * ticks) as i64 && n(&w["duration"])? == ticks as i64);
    }
    let raw = pixels(t, p)?;
    ensure!(raw.len() == 2 * fps * BYTES);
    for (i, z) in raw.chunks_exact(BYTES).enumerate() {
        ensure!(id(z, 12)? == i && id(z, 84)? == i);
    }
    let a=ffprobe(t,p,&["-select_streams","a:0","-show_streams","-show_frames","-show_entries",
        "stream=codec_name,sample_rate,time_base,channels,start_pts,duration_ts:frame=pts,nb_samples"])?;
    let st = &a["streams"][0];
    ensure!(
        st["codec_name"] == "pcm_s16le"
            && st["sample_rate"] == "48000"
            && st["time_base"] == "1/48000"
            && st["channels"] == 2
            && n(&st["start_pts"])? == 0
            && n(&st["duration_ts"])? == 96000
    );
    let mut pairs = 0;
    for x in a["frames"]
        .as_array()
        .context("physical PCM source ledger")?
    {
        ensure!(n(&x["pts"])? == pairs);
        pairs += n(&x["nb_samples"])?;
    }
    ensure!(pairs == 96000);
    let x = run(ff(t).arg("-i").arg(p).args([
        "-vn",
        "-map",
        "0:a:0",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]))?;
    let y = (0..2 * S)
        .flat_map(|i| (0..2).flat_map(move |c| stereo(fps, i, c).to_le_bytes()))
        .collect::<Vec<_>>();
    ensure!(x == y, "actual MOV PCM differs from authored samples");
    Ok(())
}
fn program_truth(
    t: &MediaTools,
    p: &Path,
    leading: usize,
    fps: usize,
    total: usize,
) -> Result<(Value, Value, Vec<u8>)> {
    let v=ffprobe(t,p,&["-select_streams","v:0","-show_streams","-show_frames","-show_entries",
        "stream=time_base,duration_ts,avg_frame_rate,nb_frames:frame=pts,duration,best_effort_timestamp"])?;
    let a = ffprobe(
        t,
        p,
        &[
            "-select_streams",
            "a:0",
            "-show_streams",
            "-show_packets",
            "-show_entries",
            "stream=time_base,duration_ts,sample_rate,codec_name,channels:packet=pts,dts,duration",
        ],
    )?;
    let st = &v["streams"][0];
    let fs = v["frames"].as_array().context("actual Program frames")?;
    ensure!(
        st["time_base"] == "1/60" && n(&st["duration_ts"])? == total as i64 && fs.len() == total
    );
    for (i, z) in fs.iter().enumerate() {
        ensure!(
            n(&z["pts"])? == i as i64
                && n(&z["duration"])? == 1
                && z["pts"] == z["best_effort_timestamp"]
        );
    }
    let st = &a["streams"][0];
    ensure!(
        st["codec_name"] == "aac"
            && st["time_base"] == "1/48000"
            && st["sample_rate"] == "48000"
            && st["channels"] == 2
            && n(&st["duration_ts"])? == (total * 800) as i64
    );
    let pks = a["packets"].as_array().context("real AAC packets")?;
    ensure!(
        n(&pks[0]["pts"])? == -1024 && n(&pks.last().context("AAC final")?["duration"])? <= 1024
    );
    for (i, pkt) in pks.iter().enumerate() {
        ensure!(n(&pkt["pts"])? == (i as i64 - 1) * 1024 && pkt["pts"] == pkt["dts"]);
    }
    let raw = pixels(t, p)?;
    ensure!(raw.len() == total * BYTES);
    for i in 0..2 * fps {
        let z = &raw[(leading + i) * BYTES..(leading + i + 1) * BYTES];
        ensure!(
            id(z, 12)? == i && id(z, 84)? == i,
            "Program #{} needs physical source #{i}",
            i + leading
        );
    }
    for (i, z) in raw.chunks_exact(BYTES).enumerate() {
        if i < leading {
            ensure!(z[14 * W + 6] < 50, "leading gap lost");
        }
        if i >= leading + 2 * fps {
            ensure!(z[14 * W + 6] > 81, "independent suffix lost");
        }
    }
    Ok((v, a, raw))
}
fn paths(t: &MediaTools, d: &Path, tag: &str) -> Result<(MediaTools, PathBuf)> {
    let dir = d.join(tag);
    fs::create_dir(&dir)?;
    let raw = dir.join("pre-aac f32.raw");
    let log = dir.join("terminal original graph");
    let scratch = dir.join("audio observer.ffgraph");
    let real = t.ffmpeg().canonicalize()?;
    let head=format!("#!/usr/bin/env python3\nimport os,sys,pathlib\nreal={:?}\nraw={:?}\nlog={:?}\nscratch={:?}\n",
        real.to_str().context("real ffmpeg")?,raw.to_str().context("tap path")?,log.to_str().context("log")?,scratch.to_str().context("scratch")?);
    let script = r#"a=sys.argv[1:]
if '[audio]' in a and '[video]' in a and '-c:a' in a and a[a.index('-c:a')+1]=='aac':
    flags=[x for x in ('-/filter_complex','-filter_complex_script') if x in a]
    assert len(flags)==1,a
    i=a.index(flags[0])+1
    g=pathlib.Path(a[i]).read_text().rstrip()
    assert g.endswith('[audio]'),g[-1000:]
    pathlib.Path(log).write_text(g)
    pathlib.Path(scratch).write_text(g[:-7]+'[terminal];\n[terminal]asplit=outputs=2[audio][independent_pcm_tap]')
    a[i]=scratch
    a+=['-map','[independent_pcm_tap]','-vn','-c:a','pcm_f32le','-f','f32le',raw]
os.execv(real,[real]+a)
"#;
    let f = dir.join("ffmpeg");
    fs::write(&f, head + script)?;
    fs::set_permissions(f, fs::Permissions::from_mode(0o700))?;
    symlink(t.ffmpeg().with_file_name("ffprobe"), dir.join("ffprobe"))?;
    // This file intentionally defines just one test, so discovery's scoped
    // environmental override cannot race any other test in this process.
    let prev = std::env::var_os("FFMPEG_DIR");
    std::env::set_var("FFMPEG_DIR", dir);
    let tools = MediaTools::discover();
    if let Some(p) = prev {
        std::env::set_var("FFMPEG_DIR", p);
    } else {
        std::env::remove_var("FFMPEG_DIR");
    }
    Ok((tools?, raw))
}
fn from_f32(raw: Vec<u8>) -> Result<Vec<[f32; 2]>> {
    ensure!(raw.len().is_multiple_of(8));
    Ok(raw
        .chunks_exact(8)
        .map(|x| {
            [
                f32::from_le_bytes(x[0..4].try_into().unwrap()),
                f32::from_le_bytes(x[4..8].try_into().unwrap()),
            ]
        })
        .collect())
}
fn decode(t: &MediaTools, p: &Path) -> Result<Vec<[f32; 2]>> {
    from_f32(run(ff(t).arg("-i").arg(p).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ]))?)
}
fn turn(stem: &[[f32; 2]], lo: usize, hi: usize, ch: usize) -> Result<f64> {
    let mut crossings = vec![];
    for i in lo..hi - 1 {
        let a = f64::from(stem[i][ch]);
        let b = f64::from(stem[i + 1][ch]);
        if a <= 0. && b > 0. {
            crossings.push(i as f64 - a / (b - a));
        }
    }
    ensure!(
        crossings.len() >= 10,
        "pitched station missing real zero crossings"
    );
    Ok((crossings.len() - 1) as f64 * S as f64 / (crossings.last().unwrap() - crossings[0]))
}
fn lag_at(v: &[[f32; 2]], centre: f64, ch: usize, width: i64) -> Result<(usize, f32)> {
    let j = centre.round() as i64;
    let edge = width.min(j).min(v.len() as i64 - 1 - j);
    ensure!(edge >= 0);
    let at = (j - edge..=j + edge)
        .map(|i| i as usize)
        .max_by(|a, b| v[*a][ch].total_cmp(&v[*b][ch]))
        .context("physical transient neighborhood")?;
    Ok((at, v[at][ch]))
}
fn expected_bed(i: usize, ch: usize, frames: usize) -> f32 {
    let len = (frames * 800 / 48 - 14) * 48;
    if i < BED_START || i >= BED_START + len {
        return 0.;
    }
    let rel = i - BED_START;
    let x = (rel as f64) / ((len - 1) as f64);
    f64::from(f32::from(bed(BED_IN + rel, ch)) * (0.4375 / 32768.)) as f32
        * ((610. + (1510. - 610.) * x) as f32 / 1000.)
}
fn sinc(x: f64) -> f64 {
    if x.abs() < 1e-8 {
        1.
    } else {
        let z = std::f64::consts::PI * x;
        z.sin() / z
    }
}
fn independent_resample(source: &[[f32; 2]], x: f64) -> [f32; 2] {
    // 24-tap Lanczos reconstruction of the physically decoded PCM. This is
    // independent of FFmpeg's kernel and only sets an acoustical residual
    // check; exact time and support checks are verified separately.
    let k = x.floor() as i64;
    let mut w = 0.;
    let mut out = [0.; 2];
    for j in k - 11..=k + 12 {
        let q = x - j as f64;
        let h = sinc(q) * sinc(q / 12.);
        if (0..source.len() as i64).contains(&j) {
            w += h;
            for c in 0..2 {
                out[c] += f64::from(source[j as usize][c]) * h;
            }
        }
    }
    [(out[0] / w) as f32, (out[1] / w) as f32]
}

#[test]
fn pitch_hfr_real_source_picture_pcm_and_legacy_branches() -> Result<()> {
    let t = MediaTools::discover()?;
    let td = tempfile::tempdir()?;
    for fps in [144_usize, 240] {
        let d = td.path().join(format!("dual native physical {fps}"));
        fs::create_dir(&d)?;
        let (source, after) = make(&t, &d, fps)?;
        source_check(&t, &source, fps)?;
        let source_pcm = decode(&t, &source)?;
        let leading = if fps == 144 { 30 } else { 0 };
        let total = leading + 2 * fps + 15;
        let bed_file = d.join("Independent ordinary A1 curve original.wav");
        wav(&bed_file, S as u32, 2, 10 * S, bed)?;
        let mut base = Timeline::default();
        base.base.width = W as u32;
        base.base.height = H as u32;
        base.base.fps = PROGRAM_FPS as u32;
        let id = base.append_video(t.probe(&source)?)?;
        base.set_primary_retime(
            id,
            Retime::Forward {
                speed: 60.0_f32 / fps as f32,
            },
        )?;
        if leading != 0 {
            base.move_primary(id, 500)?;
        }
        base.append_video(t.probe(&after)?)?;
        if fps == 144 {
            let aid = base.fresh_id()?;
            let len = (total * 800 / 48 - 14) * 48;
            base.audio.push(AudioClip {
                id: aid,
                path: bed_file,
                source_duration_ms: 10000,
                in_ms: 13,
                out_ms: 13 + len as u64 / 48,
                start_ms: 7,
                gain: 0.4375,
                track: 0,
            });
            base.set_a1_gain_envelope(A1GainEnvelope {
                clip_id: aid,
                visible_samples: len as u64,
                keys: vec![
                    A1GainKey {
                        sample: 0,
                        gain_permille: 610,
                    },
                    A1GainKey {
                        sample: len as u64 - 1,
                        gain_permille: 1510,
                    },
                ],
            })?;
        }
        base.validate()?;
        let legacy_json = serde_json::to_vec(&base)?;
        let settings = ExportSettings {
            video_rate: VideoRate::Crf(0),
            ..ExportSettings::from_timeline(&base)
        };
        let mut active = base.clone();
        let mut muted = base.clone();
        muted.base.clips[0].volume = 0.;
        muted.validate()?;
        let e = HfrPitchAudio {
            clip_id: id,
            source_rate: fps as u32,
            input: kadrs::hfr_pitch_audio::HfrPitchAudioInput::Pcm16,
        };
        active.set_hfr_pitch_audio(Some(e.clone()))?;
        let saved = d.join("actual explicit v39.kadrs");
        active.save(&saved)?;
        let wire: Value = serde_json::from_slice(&fs::read(&saved)?)?;
        ensure!(wire["version"] == 39);
        let re = Timeline::load(&saved)?;
        ensure!(re.hfr_pitch_audio.as_ref() == Some(&e));
        let fa = d.join("actual audible pitch Full.mp4");
        let fm = d.join("old explicit muted Full.mp4");
        let fo = d.join("old ordinary retime Full.mp4");
        render_with_settings(&t, &re, &fa, &settings, |_| {})?;
        render_with_settings(&t, &muted, &fm, &settings, |_| {})?;
        render_with_settings(&t, &base, &fo, &settings, |_| {})?;
        let va = program_truth(&t, &fa, leading, fps, total)?;
        let vm = program_truth(&t, &fm, leading, fps, total)?;
        ensure!(
            va == vm,
            "pitch-only edit changed actual video/PTS or AAC packet clocks"
        );
        let (ta, ra) = paths(&t, &d, "real Tap of pitch")?;
        let (tm, rm) = paths(&t, &d, "real Tap of old muted")?;
        render_with_settings(
            &ta,
            &re,
            &d.join("separate instrumented active.mp4"),
            &settings,
            |_| {},
        )?;
        render_with_settings(
            &tm,
            &muted,
            &d.join("separate instrumented old mute.mp4"),
            &settings,
            |_| {},
        )?;
        // Observational output was not used in place of either acceptance MP4.
        let pcm = from_f32(fs::read(ra)?)?;
        let mute = from_f32(fs::read(rm)?)?;
        let actual = decode(&t, &fa)?;
        ensure!(
            pcm.len() == total * 800
                && mute.len() == pcm.len()
                && actual.len() >= pcm.len()
                && actual.len() < pcm.len() + 1024
        );
        let mut solo = vec![[0.; 2]; pcm.len()];
        let mut aac_solo = solo.clone();
        let begin = leading * 800;
        let end = (leading + 2 * fps) * 800;
        let mut sum = 0.;
        let mut norm = 0.;
        for i in 0..pcm.len() {
            if !(begin..end).contains(&i) {
                ensure!(
                    pcm[i].map(f32::to_bits) == mute[i].map(f32::to_bits),
                    "pre-AAC exterior changed at sample {i}"
                );
            }
            let expect = if (begin..end).contains(&i) {
                independent_resample(&source_pcm, (i - begin) as f64 * 60. / fps as f64)
            } else {
                [0.; 2]
            };
            for c in 0..2 {
                if fps == 144 {
                    ensure!(
                        (mute[i][c] - expected_bed(i, c, total)).abs() < 3e-7,
                        "independent A1 curve residual at {i}/{c}"
                    );
                } else {
                    ensure!(
                        mute[i][c] == 0.,
                        "old picture-only mute produced nonzero PCM at {i}/{c}"
                    );
                }
                solo[i][c] = pcm[i][c] - mute[i][c];
                aac_solo[i][c] = actual[i][c] - mute[i][c];
                if i >= begin + 130 && i + 130 < end {
                    sum += (f64::from(solo[i][c] - expect[c])).powi(2);
                    norm += f64::from(expect[c]).powi(2);
                }
            }
        }
        let relative = (sum / norm).sqrt();
        ensure!(
            norm > 900. && relative < 0.0032,
            "{fps} independent PCM signal energy={norm:.3}, relative RMS={relative:.8}"
        );
        let mut peak_raw = 0.;
        let mut peak_aac = 0.;
        let mut peak_tone = 0.0f64;
        for &(m, off, _) in &MARK {
            for ch in 0..2 {
                let want = begin as f64 + (m + off * ch) as f64 * fps as f64 / 60.;
                let (ip, g) = lag_at(&solo, want, ch, 65)?;
                let (ia, h) = lag_at(&aac_solo, want, ch, 65)?;
                let err = (ip as f64 - want).abs();
                let ea = (ia as f64 - want).abs();
                if err > peak_raw {
                    peak_raw = err;
                }
                if ea > peak_aac {
                    peak_aac = ea;
                }
                ensure!(err<=1.01 && g>0.40 && ea<=24.01 && h>0.35,
                "{fps} physical attack ch{ch}: rational {want:.3}, raw {ip}/{g:.5}, real AAC {ia}/{h:.5}");
            }
        }
        for &(a, b, l, r) in &STATIONS {
            for c in 0..2 {
                let lo = begin + (a + 720) * fps / 60;
                let hi = begin + (b - 720) * fps / 60;
                let x = turn(&solo, lo, hi, c)?;
                let y = turn(&aac_solo, lo, hi, c)?;
                let want = (if c == 0 { l } else { r }
                    + if fps == 240 { 96. + 96. * c as f64 } else { 0. })
                    * 60.
                    / fps as f64;
                ensure!(
                    (x - want).abs() < 0.03 && (y - want).abs() < 1.25,
                    "{fps} measured pitched tones native {x:.4} AAC {y:.4} target {want:.4}"
                );
                peak_tone = peak_tone.max((y - want).abs());
            }
        }
        let old = decode(&t, &fo)?;
        ensure!(
            (begin + 5200 * fps / 60..begin + 7100 * fps / 60)
                .filter(
                    |&i| (actual[i][0] - old.get(i).copied().unwrap_or_default()[0]).abs() > 0.07
                )
                .count()
                > 800,
            "ordinary audible retime must not be mislabelled as the new pitch transform"
        );
        let mut cleared = re;
        cleared.set_hfr_pitch_audio(None)?;
        ensure!(serde_json::to_vec(&cleared)? == legacy_json);
        let fo2 = d.join("ordinary legacy after explicit clear.mp4");
        render_with_settings(&t, &cleared, &fo2, &settings, |_| {})?;
        ensure!(
            fs::read(&fo)? == fs::read(fo2)?,
            "clear must restore exact ordinary exported output"
        );
        let x = serde_json::to_vec(&muted)?;
        ensure!(muted.set_hfr_pitch_audio(Some(e)).is_err() && serde_json::to_vec(&muted)? == x);
        let log = fs::read_to_string(d.join("real Tap of pitch/terminal original graph"))?;
        ensure!(
            log.contains(if fps == 144 {
                "asetrate=20000"
            } else {
                "asetrate=12000"
            }) && !log.contains("atempo=")
        );
        eprintln!("{fps}→60: {} physical IDs, frames {leading}..{}, {} real stereo pairs, {} AAC packets, independent RMS {relative:.8}, attack max raw {peak_raw:.3} AAC {peak_aac:.3} samples, worst audible station {peak_tone:.5} Hz, exterior and old clear exact",
            fps*2,leading+2*fps,pcm.len(),va.1["packets"].as_array().unwrap().len());
    }
    Ok(())
}
