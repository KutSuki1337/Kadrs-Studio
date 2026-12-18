//! E2E: independently decode *all* signed stereo AAC samples before slicing.
//! No production clock, filter, rolling gate or FIR accumulator is the oracle.
use anyhow::{ensure, Context, Result};
use kadrs::{
    audio_loudness::IntegratedLoudness::{self, BelowGate, InsufficientDuration, Lufs},
    audio_range::AudioFrameRange,
    compose::render,
    media::{command, MediaTools},
    model::Clip,
    program_audio_levels::{
        measure_program_audio, measure_program_audio_extended, ExtendedProgramAudioLevels,
    },
    program_clock::ProgramClock,
    timeline::{AudioClip, Timeline, TrackKind},
};
use serde_json::Value;
use std::{
    f64::consts::{PI, TAU},
    fs,
    path::Path,
    process::{Command, Output},
    sync::atomic::AtomicBool,
    time::Instant,
};
const RATE: usize = 48_000;
static OFF: AtomicBool = AtomicBool::new(false);

// Annex 1 Tables 1/2, in direct-form I over whole arrays, not a streaming
// meter. Annex 2 uses this exact symmetric half of the 192k FIR kernel,
// given as signed integers in Q13, chronologically by *quarter tick*.
// Numeric specifications: ITU-R BS.1770-5 (2023), Annexes 1 and 2.
const KERN: [i16; 24] = [
    14, -239, -155, -68, 90, 240, 271, 122, -161, -424, -477, -218, 272, 730, 832, 390, -487,
    -1364, -1641, -838, 1125, 3810, 6388, 7964,
];
const SHELF: ([f64; 3], [f64; 2]) = (
    [1.53512485958697, -2.69169618940638, 1.19839281085285],
    [-1.69065929318241, 0.73248077421585],
);
const RLB: ([f64; 3], [f64; 2]) = ([1.0, -2.0, 1.0], [-1.99004745483398, 0.99007225036621]);

fn ff(tools: &MediaTools) -> Command {
    let mut c = command(tools.ffmpeg());
    c.args([
        "-nostdin",
        "-hide_banner",
        "-v",
        "error",
        "-filter_threads",
        "1",
    ]);
    c
}
fn checked(c: &mut Command) -> Result<Output> {
    let out = c.output().with_context(|| format!("starting {c:?}"))?;
    ensure!(
        out.status.success(),
        "{c:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out)
}
fn probe(tools: &MediaTools, p: &Path, args: &[&str]) -> Result<Value> {
    let beside = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let binary = if beside.is_file() {
        beside.as_path()
    } else {
        Path::new("ffprobe")
    };
    Ok(serde_json::from_slice(
        &checked(
            command(binary)
                .args(["-v", "error"])
                .args(args)
                .args(["-of", "json"])
                .arg(p),
        )?
        .stdout,
    )?)
}
fn num(v: &Value) -> Result<u64> {
    v.as_u64()
        .map(Ok)
        .unwrap_or_else(|| Ok(v.as_str().context("missing probe integer")?.parse()?))
}
fn wave(i: usize, hz: f64) -> f64 {
    (TAU * hz * i as f64 / RATE as f64).sin()
}
fn write_wave(path: &Path, n: usize, sampler: impl Fn(usize) -> [f64; 2]) -> Result<()> {
    // Canonical two-channel IEEE FLOAT WAVE: no quantization of quiet cases.
    let bytes = u32::try_from(n * 8)?;
    let mut data = b"RIFF".to_vec();
    data.extend((48 + bytes).to_le_bytes());
    data.extend(b"WAVEfmt ");
    data.extend(16_u32.to_le_bytes());
    data.extend(3_u16.to_le_bytes());
    data.extend(2_u16.to_le_bytes());
    data.extend(48_000_u32.to_le_bytes());
    data.extend((48_000_u32 * 8).to_le_bytes());
    data.extend(8_u16.to_le_bytes());
    data.extend(32_u16.to_le_bytes());
    data.extend(b"fact");
    data.extend(4_u32.to_le_bytes());
    data.extend(u32::try_from(n)?.to_le_bytes());
    data.extend(b"data");
    data.extend(bytes.to_le_bytes());
    for i in 0..n {
        for x in sampler(i) {
            assert!(x.is_finite());
            data.extend((x as f32).to_le_bytes());
        }
    }
    fs::write(path, data)?;
    Ok(())
}
fn picture(tools: &MediaTools, out: &Path, fps: u32, frames: usize) -> Result<()> {
    checked(
        ff(tools)
            .args([
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc2=size=128x72:rate={fps}"),
                "-frames:v",
                &frames.to_string(),
                "-c:v",
                "libx264",
                "-threads:v",
                "1",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-video_track_timescale",
                &fps.to_string(),
            ])
            .arg(out),
    )?;
    Ok(())
}
fn decode(tools: &MediaTools, p: &Path) -> Result<Vec<[f32; 2]>> {
    let raw = checked(ff(tools).arg("-i").arg(p).args([
        "-map",
        "0:a:0",
        "-c:a",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ]))?
    .stdout;
    assert_eq!(raw.len() % 8, 0);
    let wave: Vec<_> = raw
        .chunks_exact(8)
        .map(|p| {
            [
                f32::from_le_bytes(p[..4].try_into().unwrap()),
                f32::from_le_bytes(p[4..].try_into().unwrap()),
            ]
        })
        .collect();
    assert!(wave.iter().flatten().all(|v| v.is_finite()));
    Ok(wave)
}
fn raw_pcm(path: &Path, data: &[[f32; 2]]) -> Result<()> {
    let bytes: Vec<_> = data
        .iter()
        .flat_map(|x| x.iter().flat_map(|s| s.to_le_bytes()))
        .collect();
    fs::write(path, bytes)?;
    Ok(())
}
fn ebur(tools: &MediaTools, dir: &Path, data: &[[f32; 2]]) -> Result<(f64, f64)> {
    // ffmpeg gets the physically isolated host-sliced post-AAC signal. It
    // provides a separate loudness implementation and a DIFFERENT TP FIR.
    let p = dir.join("ffmpeg-ebur128-oracle.f32le");
    raw_pcm(&p, data)?;
    let out = checked(
        ff(tools)
            .args([
                "-v", "info", "-nostats", "-f", "f32le", "-ar", "48000", "-ac", "2", "-i",
            ])
            .arg(&p)
            .args([
                "-af",
                "ebur128=peak=true:framelog=verbose",
                "-f",
                "null",
                "-",
            ]),
    )?;
    let log = String::from_utf8(out.stderr)?;
    let metric = |key| -> Result<f64> {
        Ok(log
            .lines()
            .rev()
            .map(str::trim)
            .find_map(|s| s.strip_prefix(key))
            .context("missing ebur128 summary metric")?
            .split_whitespace()
            .next()
            .context("empty ebur128 number")?
            .parse()?)
    };
    Ok((metric("I:")?, metric("Peak:")?))
}

fn iir(input: &[f64], (b, a): ([f64; 3], [f64; 2])) -> Vec<f64> {
    let mut x = vec![0.0, 0.0];
    x.extend_from_slice(input);
    let mut y = vec![0.0; x.len()];
    for i in 2..x.len() {
        y[i] =
            b[0] * x[i] + b[1] * x[i - 1] + b[2] * x[i - 2] - (a[0] * y[i - 1] + a[1] * y[i - 2]);
    }
    y.drain(..2);
    y
}
fn lufs(power: f64) -> f64 {
    -0.691 + 10.0 * power.log10()
}
fn mean(a: &[f64]) -> f64 {
    a.iter().sum::<f64>() / a.len() as f64
}

#[derive(Debug)]
struct Gate {
    result: IntegratedLoudness,
    total: usize,
    absolute: usize,
    relative: usize,
    solely_absolute: f64,
}
fn gate(data: &[[f32; 2]]) -> Gate {
    let weighted: [Vec<f64>; 2] = std::array::from_fn(|ch| {
        let signal: Vec<_> = data.iter().map(|s| f64::from(s[ch])).collect();
        iir(&iir(&signal, SHELF), RLB)
    });
    let power: Vec<_> = weighted[0]
        .iter()
        .zip(&weighted[1])
        .map(|(l, r)| l * l + r * r)
        .collect();
    let blocks: Vec<_> = power.windows(19_200).step_by(4_800).map(mean).collect();
    if blocks.is_empty() {
        return Gate {
            result: InsufficientDuration,
            total: 0,
            absolute: 0,
            relative: 0,
            solely_absolute: f64::NEG_INFINITY,
        };
    }
    let abs: Vec<_> = blocks
        .iter()
        .copied()
        .filter(|z| lufs(*z) > -70.0)
        .collect();
    if abs.is_empty() {
        return Gate {
            result: BelowGate,
            total: blocks.len(),
            absolute: 0,
            relative: 0,
            solely_absolute: f64::NEG_INFINITY,
        };
    }
    let solely_absolute = lufs(mean(&abs));
    let rel: Vec<_> = abs
        .iter()
        .copied()
        .filter(|z| lufs(*z) > solely_absolute - 10.0)
        .collect();
    Gate {
        result: Lufs(lufs(mean(&rel))),
        total: blocks.len(),
        absolute: abs.len(),
        relative: rel.len(),
        solely_absolute,
    }
}
fn scatter(input: &[[f32; 2]]) -> Vec<[f64; 2]> {
    // Batch convolution by scattering each nonzero-position original sample
    // to 48 quarter-ticks. No phase history or synthetic reader frames.
    let h: Vec<_> = KERN
        .iter()
        .chain(KERN.iter().rev())
        .map(|&x| f64::from(x))
        .collect();
    let mut y = vec![[0.0, 0.0]; input.len() * 4 + 47];
    for (i, &[l, r]) in input.iter().enumerate() {
        let (l, r) = (f64::from(l), f64::from(r));
        for (pair, &coeff) in y[4 * i..4 * i + 48].iter_mut().zip(&h) {
            pair[0] += l * coeff;
            pair[1] += r * coeff;
        }
    }
    y
}
fn peak(quarter: &[[f64; 2]]) -> [f64; 2] {
    quarter.iter().fold([0.0_f64; 2], |old, &[l, r]| {
        [old[0].max(l.abs() / 8192.0), old[1].max(r.abs() / 8192.0)]
    })
}
fn db(x: f64) -> f64 {
    20.0 * x.log10()
}
fn integrated(value: IntegratedLoudness) -> f64 {
    match value {
        Lufs(n) => n,
        other => panic!("expected numeric loudness, got {other:?}"),
    }
}
fn store_python_case(
    label: &str,
    data: &[[f32; 2]],
    got: ExtendedProgramAudioLevels,
) -> Result<()> {
    if let Some(dir) = std::env::var_os("KADRS_V49_ORACLE_DIR") {
        let dir = Path::new(&dir);
        raw_pcm(&dir.join(format!("{label}.raw")), data)?;
        let value = match got.integrated {
            Lufs(n) => format!("{n:.17e}"),
            BelowGate => "below".to_owned(),
            InsufficientDuration => "short".to_owned(),
        };
        fs::write(
            dir.join(format!("{label}.txt")),
            format!(
                "{} {value} {:.17e} {:.17e}\n",
                data.len(),
                got.true_peak[0],
                got.true_peak[1],
            ),
        )?;
    }
    Ok(())
}

fn inspect<'a>(
    t: &MediaTools,
    baked: &(kadrs::model::Media, ProgramClock),
    audio: &'a [[f32; 2]],
    start: u64,
    end: u64,
) -> Result<(ExtendedProgramAudioLevels, &'a [[f32; 2]], Gate)> {
    let (media, clock) = baked;
    let (lo, hi) = (
        start * 48_000 / u64::from(clock.fps()),
        end * 48_000 / u64::from(clock.fps()),
    );
    let range = AudioFrameRange::new(*clock, start, end)?;
    assert_eq!((range.start_sample(), range.end_sample()), (lo, hi));
    let data = &audio[lo as usize..hi as usize];
    let actual = measure_program_audio_extended(t, media, *clock, range, &OFF)?;
    let old = measure_program_audio(t, media, *clock, range, &OFF)?;
    assert_eq!(actual.basic, old, "0.49 modified the plain 0.48 path");
    assert_eq!(actual.basic.range.sample_count(), data.len() as u64);
    for (i, channel) in actual.basic.channels.iter().enumerate() {
        let mono: Vec<f64> = data.iter().map(|x| f64::from(x[i]).abs()).collect();
        assert_eq!(channel.sample_peak, mono.iter().copied().fold(0., f64::max));
        assert_eq!(
            channel.full_scale_or_over,
            mono.iter().filter(|&&s| s >= 1.).count() as u64
        );
        assert!(
            (channel.rms - (mono.iter().map(|s| s * s).sum::<f64>() / mono.len() as f64).sqrt())
                .abs()
                < 3e-13
        );
    }
    let extended = scatter(data);
    let expected_tp = peak(&extended[24..24 + 4 * data.len()]);
    for (channel, &expected) in expected_tp.iter().enumerate() {
        assert!(
            (actual.true_peak[channel] - expected).abs() <= 1e-12,
            "channel {channel}, frames {start}..{end}: {:?} vs {expected_tp:?}",
            actual.true_peak
        );
    }
    let reference = gate(data);
    match (actual.integrated, reference.result) {
        (Lufs(a), Lufs(b)) => assert!(
            (a - b).abs() <= 2e-8,
            "frames {start}..{end}: {a} LUFS vs {b}"
        ),
        (a, b) => assert_eq!(a, b, "frames {start}..{end}"),
    }
    Ok((actual, data, reference))
}
fn sound_header(t: &MediaTools, p: &Path, n: u64) -> Result<()> {
    let streams = probe(t, p, &["-select_streams", "a", "-show_streams"])?;
    let s = &streams["streams"][0];
    assert_eq!(
        (s["codec_name"].as_str(), s["profile"].as_str()),
        (Some("aac"), Some("LC"))
    );
    assert_eq!(num(&s["sample_rate"])?, 48_000);
    assert_eq!(s["channel_layout"], "stereo");
    assert_eq!(num(&s["start_pts"])?, 0);
    assert_eq!(s["time_base"], "1/48000");
    assert_eq!(num(&s["duration_ts"])?, n);
    Ok(())
}
fn packet_witness(t: &MediaTools, p: &Path) -> Result<Value> {
    probe(t,p,&["-show_packets","-show_data_hash","sha256","-show_entries",
        "packet=stream_index,pts,dts,duration,data_hash:packet_side_data=side_data_type,skip_samples,discard_padding"])
}

#[test]
fn actual_program_loudness_keeps_048_metrics_exact_clocks_and_exports() -> Result<()> {
    let t = MediaTools::discover()?;
    let d = tempfile::tempdir()?;
    let v = d.path().join("original-video.mp4");
    let a = d.path().join("original-stereo.wav");
    let b = d.path().join("original-mixed-right.wav");
    picture(&t, &v, 120, 360)?;
    write_wave(&a, 3 * RATE, |i| {
        if i < 26_000 {
            return [0., 0.];
        }
        if i.abs_diff(49_968) < 4 {
            return [-0.73, 0.45];
        }
        [0.24 * wave(i, 997.), 0.10 * wave(i, 431.)]
    })?;
    write_wave(&b, 2 * RATE, |i| {
        [0.03 * wave(i, 2107.), 0.17 * wave(i, 769.)]
    })?;
    let originals = [&v, &a, &b]
        .map(fs::read)
        .into_iter()
        .collect::<std::io::Result<Vec<_>>>()?;
    let (ap, alen) = t.probe_audio(&a)?;
    let (bp, blen) = t.probe_audio(&b)?;
    let video = t.probe(&v)?;
    for (fps, frames) in [(24, 60), (30, 75), (60, 150), (120, 301)] {
        let started = Instant::now();
        let mut cut = Timeline::default();
        cut.base.width = 128;
        cut.base.height = 72;
        cut.base.fps = fps;
        cut.base.clips.push(Clip {
            id: 8,
            media: video.clone(),
            in_ms: 41,
            out_ms: 2549,
            blur_frames: 0,
            volume: 0.,
        });
        cut.audio = vec![
            AudioClip {
                id: 9,
                path: ap.clone(),
                source_duration_ms: alen,
                in_ms: 41,
                out_ms: 2549,
                start_ms: 0,
                gain: 0.68,
                track: 0,
            },
            AudioClip {
                id: 10,
                path: bp.clone(),
                source_duration_ms: blen,
                in_ms: 221,
                out_ms: 1397,
                start_ms: 762,
                gain: 0.48,
                track: 1,
            },
        ];
        cut.set_track_enabled(TrackKind::Audio, 1, true)?;
        cut.validate()?;
        let source = d.path().join(format!("program-{fps}.kadrs"));
        cut.save(&source)?;
        let saved = fs::read(&source)?;
        let snapshot = serde_json::to_vec(&cut)?;
        let p = d.path().join(format!("program-{fps}.mp4"));
        render(&t, &cut, &p, |_| {})?;
        let bytes = fs::read(&p)?;
        let baked = t.probe_baked_program(&p, fps)?;
        assert_eq!(baked.1.frames(), frames);
        let target = frames * 48_000 / u64::from(fps);
        sound_header(&t, &p, target)?;
        let pcm = decode(&t, &p)?;
        let padding = pcm.len() as u64 - target;
        assert_ne!(target % 1024, 0);
        assert!(
            (1..1024).contains(&padding),
            "fixture needs a real hidden AAC tail"
        );
        // Leave at least 83ms before the authored attack. The codec's
        // real pre-ringing immediately before the attack is not silence.
        let silent_end = (u64::from(fps) * 2).div_ceil(5);
        let zero = inspect(&t, &baked, &pcm, 0, silent_end)?;
        assert_eq!(zero.0.integrated, BelowGate);
        assert_eq!(zero.0.true_peak, [0.0; 2]);
        let eof = inspect(&t, &baked, &pcm, frames - 1, frames)?.0;
        assert_eq!(eof.integrated, InsufficientDuration);
        assert!(eof.true_peak.iter().all(|v| *v > 0.05));
        let near = inspect(&t, &baked, &pcm, u64::from(fps) - 1, u64::from(fps) + 1)?.0;
        assert_ne!(near.true_peak[0], near.true_peak[1]);
        let (all, feed, g) = inspect(&t, &baked, &pcm, 0, frames)?;
        let (external_lufs, external_tp) = ebur(&t, d.path(), feed)?;
        assert!((integrated(all.integrated) - external_lufs).abs() <= 0.10);
        if fps == 120 {
            store_python_case("compose120", feed, all)?;
        }
        let witness = packet_witness(&t, &p)?;
        let priming = witness["packets"]
            .as_array()
            .context("missing packets")?
            .iter()
            .find(|x| x["stream_index"] == 1)
            .context("missing AAC packet")?;
        assert_eq!(priming["pts"], -1024);
        assert_eq!(priming["side_data_list"][0]["skip_samples"], 1024);
        let after = d.path().join(format!("repeat-{fps}.mp4"));
        render(&t, &cut, &after, |_| {})?;
        assert_eq!(fs::read(&after)?, bytes);
        assert_eq!(packet_witness(&t, &after)?, witness);
        assert_eq!(decode(&t, &after)?, pcm);
        assert_eq!(fs::read(&p)?, bytes);
        assert_eq!(fs::read(&source)?, saved);
        assert_eq!(serde_json::to_vec(&cut)?, snapshot);
        assert_eq!(Timeline::load(&source)?, cut);
        eprintln!("real compose {fps} fps / {frames} frames: selected {target}/{} physical PCM (=+{padding}), LUFS {:.10} / FFmpeg {external_lufs}, Annex L/R {:?}, FFmpeg max {external_tp} dB (different FIR), gate {}/{}/{}, EOF {:?}, export {} bytes exact, {}ms",
            pcm.len(), integrated(all.integrated), all.true_peak, g.total, g.absolute, g.relative,
            eof.true_peak, bytes.len(), started.elapsed().as_millis());
    }
    for (p, bytes) in [&v, &a, &b].into_iter().zip(originals) {
        assert_eq!(fs::read(p)?, bytes);
    }
    Ok(())
}
fn mux(t: &MediaTools, v: &Path, wav: &Path, out: &Path, codec: &[&str]) -> Result<()> {
    checked(
        ff(t)
            .arg("-i")
            .arg(v)
            .arg("-i")
            .arg(wav)
            .args([
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-c:v",
                "copy",
                "-video_track_timescale",
                "60",
                "-movie_timescale",
                "48000",
            ])
            .args(codec)
            .args(["-movflags", "+faststart"])
            .arg(out),
    )?;
    Ok(())
}
fn gate_pcm(i: usize) -> [f64; 2] {
    let t = i as f64 / 48_000.0;
    let x = wave(i, 1000.);
    match t {
        t if t < 1. => [0., 0.],
        t if t < 2. => [0.000081 * x, 0.000050 * wave(i, 997.)],
        t if t < 3. => [0.00078 * x, 0.00039 * wave(i, 1111.)],
        t if t < 4. => [0.015 * x, 0.003 * wave(i, 1273.)],
        t if t < 5.2 => [0.13 * x, 0.],
        t if t < 6.4 => [0.13 * x, 0.13 * x],
        _ => [
            1.04 * (TAU * (i % 8) as f64 / 8. + PI / 8.).sin(),
            0.22 * wave(i, 799.),
        ],
    }
}
#[test]
fn true_intersample_peak_two_distinct_gates_and_exact_block_boundaries() -> Result<()> {
    let t = MediaTools::discover()?;
    let d = tempfile::tempdir()?;
    let picture_path = d.path().join("picture.mp4");
    let wave_path = d.path().join("purpose-built-signal.wav");
    let p = d.path().join("baked-shape-gates.mp4");
    picture(&t, &picture_path, 60, 453)?;
    write_wave(&wave_path, 453 * 800, gate_pcm)?;
    mux(
        &t,
        &picture_path,
        &wave_path,
        &p,
        &["-c:a", "aac", "-b:a", "320k"],
    )?;
    let baked = t.probe_baked_program(&p, 60)?;
    assert_eq!(baked.1.frames(), 453);
    sound_header(&t, &p, 453 * 800)?;
    let pcm = decode(&t, &p)?;
    let (quiet, quiet_feed, _) = inspect(&t, &baked, &pcm, 76, 110)?;
    assert_eq!(quiet.integrated, BelowGate);
    assert!(quiet.basic.channels.iter().all(|c| c.rms > 1e-6));
    store_python_case("quiet-gated", quiet_feed, quiet)?;
    let soft = inspect(&t, &baked, &pcm, 136, 168)?.0.integrated;
    assert!((-69.0..-60.0).contains(&integrated(soft)));
    let short = inspect(&t, &baked, &pcm, 252, 275)?.0;
    assert_eq!(short.integrated, InsufficientDuration);
    assert!(short.true_peak[0] > 0.10);
    let (exact, exact_feed, exact_gate) = inspect(&t, &baked, &pcm, 252, 276)?;
    assert_eq!(exact_gate.total, 1);
    assert!((-24.5..-19.0).contains(&integrated(exact.integrated)));
    store_python_case("one-block", exact_feed, exact)?;

    let (mono, mono_feed, _) = inspect(&t, &baked, &pcm, 258, 294)?;
    let (dual, dual_feed, _) = inspect(&t, &baked, &pcm, 324, 360)?;
    let a = integrated(mono.integrated);
    let b = integrated(dual.integrated);
    assert_eq!(mono.basic.channels[1].sample_peak, 0.0);
    assert!(((b - a) - 10.0 * 2.0_f64.log10()).abs() < 0.06);
    let em = ebur(&t, d.path(), mono_feed)?.0;
    let ed = ebur(&t, d.path(), dual_feed)?.0;
    assert!((em - a).abs() <= 0.10 && (ed - b).abs() <= 0.10);

    let (large, large_feed, large_gate) = inspect(&t, &baked, &pcm, 0, 453)?;
    assert!(large_gate.total > large_gate.absolute && large_gate.absolute > large_gate.relative);
    let all = integrated(large.integrated);
    assert!(all - large_gate.solely_absolute > 1.0);
    let ext = ebur(&t, d.path(), large_feed)?;
    assert!((ext.0 - all).abs() <= 0.10);
    store_python_case("absolute-and-relative", large_feed, large)?;

    // The strongest programme audio enters ONLY after the complete first
    // 400ms block; short end remainder changes peak but must not change I.
    let a0 = inspect(&t, &baked, &pcm, 359, 383)?.0;
    let (a1, _, a1g) = inspect(&t, &baked, &pcm, 359, 386)?;
    assert_eq!(a1g.total, 1);
    assert_eq!(a0.integrated, a1.integrated);
    assert!(a1.true_peak[0] > a0.true_peak[0] * 2.);

    let (phase, phase_feed, _) = inspect(&t, &baked, &pcm, 396, 432)?;
    assert!(phase.basic.channels[0].sample_peak < 1.);
    assert!(phase.true_peak[0] > 1.025 && phase.true_peak[1] < 0.30);
    let ff = ebur(&t, d.path(), phase_feed)?;
    assert!((integrated(phase.integrated) - ff.0).abs() <= 0.10);
    store_python_case("physical-off-grid", phase_feed, phase)?;
    let x: Vec<_> = (0..4096)
        .map(|i| {
            [
                (1.04 * (TAU * (i % 8) as f64 / 8. + PI / 8.).sin()) as f32,
                0.0,
            ]
        })
        .collect();
    let q = scatter(&x);
    let steady = peak(&q[96..4 * x.len() - 96])[0];
    assert!((db(steady) - db(1.04)).abs() <= 0.10);
    eprintln!("gates blocks {}/{}/{}, abs-only {:.10}, integrated {all:.10}; FFmpeg {}; nonzero below {:?}; above absolute {:.10}; 23f n/a and 24f {:.10}; mono/dual {a:.10}/{b:.10} = +{:.8} LU (FFmpeg {em}/{ed})",
        large_gate.total, large_gate.absolute, large_gate.relative, large_gate.solely_absolute,
        ext.0, quiet.basic.channels.map(|c| c.rms), integrated(soft), integrated(exact.integrated), b-a);
    eprintln!("off-grid real 6 kHz AAC physical L sample_peak {:.12} ({:.6} dBFS), Annex2 L/R {:?}, L {:.6} dBTP vs FFmpeg max {} dB (not same interpolation); ideal 6 kHz interior {:.6} vs {:.6} dB",
        phase.basic.channels[0].sample_peak, db(phase.basic.channels[0].sample_peak), phase.true_peak,
        db(phase.true_peak[0]), ff.1, db(steady), db(1.04));
    Ok(())
}

#[test]
fn extended_is_fail_closed_for_real_incompatible_shifted_clocks_and_truncated_bake() -> Result<()> {
    let t = MediaTools::discover()?;
    let d = tempfile::tempdir()?;
    let v = d.path().join("proper-video.mp4");
    let a = d.path().join("tone.wav");
    picture(&t, &v, 60, 151)?;
    write_wave(&a, 151 * 800, |i| {
        [0.18 * wave(i, 545.), 0.30 * wave(i, 997.)]
    })?;
    let good = d.path().join("valid.mp4");
    mux(&t, &v, &a, &good, &["-c:a", "aac"])?;
    let (m, c) = t.probe_baked_program(&good, 60)?;
    let r = AudioFrameRange::new(c, 120, 151)?;
    let old = fs::read(&good)?;
    assert!(measure_program_audio_extended(&t, &m, c, r, &AtomicBool::new(true)).is_err());
    let other = AudioFrameRange::new(ProgramClock::new(120, 302)?, 120, 151)?;
    assert!(measure_program_audio_extended(&t, &m, c, other, &OFF).is_err());
    for (n, opts) in [
        ("44100", &["-c:a", "aac", "-ar", "44100"][..]),
        ("mono", &["-c:a", "aac", "-ac", "1"]),
        ("alac", &["-c:a", "alac"]),
    ] {
        let p = d.path().join(format!("wrong-{n}.mp4"));
        mux(&t, &v, &a, &p, opts)?;
        let (mi, ci) = t.probe_baked_program(&p, 60)?;
        assert_eq!(ci, c);
        let before = fs::read(&p)?;
        let err = measure_program_audio_extended(&t, &mi, ci, r, &OFF)
            .expect_err("wrong PCM profile was accepted");
        assert_eq!(before, fs::read(p)?);
        eprintln!("extended refused actual wrong {n}: {err:#}");
    }
    let p = d.path().join("truncated-but-valid-moov.mp4");
    fs::write(&p, &old[..old.len() * 3 / 4])?;
    let (wrong, cw) = t.probe_baked_program(&p, 60)?;
    assert_eq!(cw, c);
    sound_header(&t, &p, 151 * 800)?;
    let err = measure_program_audio_extended(&t, &wrong, cw, r, &OFF)
        .expect_err("partial loudness publication");
    eprintln!("extended truncated before exact EOF with valid headers: {err:#}");
    let lost = d.path().join("removed-after-proof.mp4");
    fs::write(&lost, &old)?;
    let (stale, cs) = t.probe_baked_program(&lost, 60)?;
    fs::remove_file(&lost)?;
    assert!(measure_program_audio_extended(&t, &stale, cs, r, &OFF).is_err());
    assert_eq!(fs::read(&good)?, old);
    Ok(())
}
