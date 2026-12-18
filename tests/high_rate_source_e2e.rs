//! Independent actual H.264 frames and clock oracle. Barcodes are authored
//! in each original Y plane before FFmpeg sees it. References come from
//! sequential full decodes and FFprobe presentation integers, never the
//! production seek, frame conversion, retime graph, or system clock.
use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::render,
    high_rate_source::{
        high_rate_hint, preview_high_rate_frame, verify_high_rate_source, HighRateSource,
    },
    media::{command, MediaTools},
    model::Clip,
    retime::Retime,
    timeline::{AudioClip, Timeline},
};
use serde_json::Value;
use std::{
    f64::consts::TAU,
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::AtomicBool,
    time::Instant,
};
const W: usize = 128;
const H: usize = 72;
const BYTES: usize = 4 * W * H;
const PCM: u64 = 48_000;
const V1: u64 = 8;
const COL: usize = 8;
static GO: AtomicBool = AtomicBool::new(false);

// Sustained independent left/right spectral witnesses. The .275s and
// 1.225s attacks mark physical programme positions, not an AAC PTS tag.
const TONES: [[f64; 2]; 2] = [[437., 731.], [877., 1151.]];
const ATTACK: [f64; 2] = [0.275, 1.225];

fn ff(t: &MediaTools) -> Command {
    let mut cmd = command(t.ffmpeg());
    cmd.args([
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-filter_threads",
        "1",
    ]);
    cmd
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
fn probe(t: &MediaTools, p: &Path, opts: &[&str]) -> Result<Value> {
    let beside = t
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
                .args(opts)
                .args(["-of", "json"])
                .arg(p),
        )?
        .stdout,
    )?)
}
fn int(v: &Value) -> Result<i128> {
    if let Some(n) = v.as_i64() {
        Ok(i128::from(n))
    } else {
        Ok(v.as_str()
            .context("missing physical integer clock")?
            .parse()?)
    }
}
fn pair(s: &Value) -> Result<(u64, u64)> {
    let (a, b) = s
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("missing actual rational")?;
    Ok((a.parse()?, b.parse()?))
}
fn header(t: &MediaTools, p: &Path, selector: &str) -> Result<Value> {
    let report = probe(t, p, &["-select_streams", selector, "-show_streams"])?;
    Ok(report["streams"][0].clone())
}

#[derive(Clone, Copy, Debug)]
struct Format {
    slug: &'static str,
    suffix: &'static str,
    rate: &'static str,
    count: usize,
    ticks: u32,
    duration_ms: u64,
    audio_first: bool,
    vfr: bool,
}
const C144: Format = Format {
    slug: "c144",
    suffix: "mp4",
    rate: "144",
    count: 288,
    ticks: 14_400,
    duration_ms: 2_000,
    audio_first: false,
    vfr: false,
};
const C240: Format = Format {
    slug: "c240",
    suffix: "mov",
    rate: "240",
    count: 480,
    ticks: 24_000,
    duration_ms: 2_000,
    audio_first: true,
    vfr: false,
};
const C120: Format = Format {
    slug: "c120",
    suffix: "mp4",
    rate: "120",
    count: 120,
    ticks: 12_000,
    duration_ms: 1_000,
    audio_first: false,
    vfr: false,
};
const NTSC: Format = Format {
    slug: "ntsc",
    suffix: "mp4",
    rate: "24000/1001",
    count: 48,
    ticks: 24_000,
    duration_ms: 2_002,
    audio_first: false,
    vfr: false,
};
const VFR: Format = Format {
    slug: "vfr",
    suffix: "mp4",
    rate: "288",
    count: 288,
    ticks: 14_400,
    duration_ms: 1_000,
    audio_first: false,
    vfr: true,
};

fn stimulus_audio(path: &Path, n: u64) -> Result<()> {
    let bytes = u32::try_from(n * 4)?;
    let mut w = BufWriter::new(File::create(path)?);
    w.write_all(b"RIFF")?;
    w.write_all(&(36 + bytes).to_le_bytes())?;
    w.write_all(b"WAVEfmt ")?;
    w.write_all(&16_u32.to_le_bytes())?;
    w.write_all(&1_u16.to_le_bytes())?;
    w.write_all(&2_u16.to_le_bytes())?;
    w.write_all(&48_000_u32.to_le_bytes())?;
    w.write_all(&192_000_u32.to_le_bytes())?;
    w.write_all(&4_u16.to_le_bytes())?;
    w.write_all(&16_u16.to_le_bytes())?;
    w.write_all(b"data")?;
    w.write_all(&bytes.to_le_bytes())?;
    for i in 0..n {
        let s = i as f64 / PCM as f64;
        let signal = if (0.275..0.925).contains(&s) {
            Some(0)
        } else if (1.225..1.775).contains(&s) {
            Some(1)
        } else {
            None
        };
        for (c, a) in [0.31, 0.19].into_iter().enumerate() {
            let v = signal.map_or(0.0, |j| a * (TAU * TONES[j][c] * s).sin());
            w.write_all(&((v * 32_767.).round() as i16).to_le_bytes())?;
        }
    }
    w.flush()?;
    Ok(())
}
fn picture(id: usize) -> Vec<u8> {
    assert!(id < 1024);
    let mut data = vec![128_u8; W * H * 3 / 2];
    for y in 0..H {
        for x in 0..W {
            data[y * W + x] = (40 + ((x / 8 + y / 6 + id / 4) % 46)) as u8;
        }
    }
    let accent = 8 + (id * 3 % 98);
    for y in 53..68 {
        data[y * W + accent..y * W + accent + 9].fill(187);
    }
    let bits = |cell: usize| match cell {
        0 => true,
        11 => false,
        bit => id & (1 << (bit - 1)) != 0,
    };
    for c in 0..12 {
        let x = COL + c * COL;
        for (row, invert) in [(7, false), (27, true)] {
            let ink = if bits(c) ^ invert { 227 } else { 23 };
            for y in row..row + 12 {
                data[y * W + x..y * W + x + COL].fill(ink);
            }
        }
    }
    data
}
fn original(t: &MediaTools, d: &Path, f: Format) -> Result<PathBuf> {
    let raw = d.join(format!("{}.yuv", f.slug));
    let a = d.join(format!("{}.wav", f.slug));
    let p = d.join(format!("{}.{}", f.slug, f.suffix));
    {
        let mut file = BufWriter::new(File::create(&raw)?);
        for id in 0..f.count {
            file.write_all(&picture(id))?;
        }
        file.flush()?;
    }
    stimulus_audio(&a, f.duration_ms * PCM / 1_000)?;
    let mut cmd = ff(t);
    cmd.args([
        "-f",
        "rawvideo",
        "-pixel_format",
        "yuv420p",
        "-video_size",
        "128x72",
        "-framerate",
        f.rate,
        "-i",
    ])
    .arg(&raw)
    .arg("-i")
    .arg(&a);
    if f.audio_first {
        cmd.args(["-map", "1:a:0", "-map", "0:v:0"]);
    } else {
        cmd.args(["-map", "0:v:0", "-map", "1:a:0"]);
    }
    if f.vfr {
        // 144 unique pictures in one second; preserved exact raw PTS alternate
        // 150/50 ticks. Average 144 is deliberately not admission evidence.
        cmd.args(["-vf", "select=eq(mod(n\\,4)\\,0)+eq(mod(n\\,4)\\,3)"]);
    }
    checked(
        cmd.args([
            "-c:v",
            "libx264",
            "-threads:v",
            "1",
            "-preset",
            "fast",
            "-crf",
            "12",
            "-bf",
            "3",
            "-x264-params",
            "b-adapt=0:keyint=72:min-keyint=72:scenecut=0",
            "-fps_mode",
            "passthrough",
            "-video_track_timescale",
            &f.ticks.to_string(),
            "-movie_timescale",
            "48000",
            "-c:a",
            "alac",
            "-movflags",
            "+faststart",
        ])
        .arg(&p),
    )?;
    fs::remove_file(raw)?;
    fs::remove_file(a)?;
    Ok(p)
}
fn barcode(frame: &[u8]) -> usize {
    assert_eq!(frame.len(), BYTES);
    let sample = |x: usize, y: usize| {
        let off = 4 * (y * W + x);
        assert_eq!(frame[off + 3], 255);
        let y = frame[off..off + 3]
            .iter()
            .map(|&v| u16::from(v))
            .sum::<u16>()
            / 3;
        assert!(
            y < 62 || y > 179,
            "blurred/ambiguous physical tag at {x},{off}: {y}"
        );
        y > 128
    };
    let bit = |c: usize| {
        let x = COL + c * COL + COL / 2;
        let a = sample(x, 12);
        let b = sample(x, 33);
        assert_ne!(a, b, "physical barcode parity at cell {c}");
        a
    };
    assert!(bit(0) && !bit(11), "picture has no authored guards");
    (1..=10).map(|c| (bit(c) as usize) << (c - 1)).sum()
}
fn video(t: &MediaTools, p: &Path) -> Result<Vec<u8>> {
    let rgba = checked(ff(t).arg("-i").arg(p).args([
        "-map",
        "0:v:0",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "rgba",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?
    .stdout;
    assert_eq!(rgba.len() % BYTES, 0);
    Ok(rgba)
}
fn audio(t: &MediaTools, p: &Path) -> Result<Vec<[f32; 2]>> {
    let data = checked(ff(t).arg("-i").arg(p).args([
        "-map",
        "0:a:0",
        "-c:a",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ]))?
    .stdout;
    assert_eq!(data.len() % 8, 0);
    let pcm: Vec<_> = data
        .chunks_exact(8)
        .map(|b| {
            [
                f32::from_le_bytes(b[0..4].try_into().unwrap()),
                f32::from_le_bytes(b[4..8].try_into().unwrap()),
            ]
        })
        .collect();
    assert!(pcm.iter().flatten().all(|v| v.is_finite()));
    Ok(pcm)
}
fn physical_report(t: &MediaTools, path: &Path) -> Result<(Vec<i128>, usize, i128)> {
    let report = probe(
        t,
        path,
        &[
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_entries",
            "frame=pts,best_effort_timestamp,stream_index,pict_type,interlaced_frame",
        ],
    )?;
    let frames = report["frames"]
        .as_array()
        .context("missing actual decoded clock")?;
    let mut bframes = 0;
    let stream = int(&frames[0]["stream_index"])?;
    let pts = frames
        .iter()
        .map(|frame| {
            assert_eq!(int(&frame["stream_index"])?, stream);
            assert_eq!(int(&frame["interlaced_frame"])?, 0);
            let pt = int(&frame["pts"])?;
            assert_eq!(pt, int(&frame["best_effort_timestamp"])?);
            bframes += usize::from(frame["pict_type"] == "B");
            Ok(pt)
        })
        .collect::<Result<_>>()?;
    Ok((pts, bframes, stream))
}
fn actual_original(t: &MediaTools, path: &Path, f: Format) -> Result<(Vec<u8>, Vec<i128>, usize)> {
    let h = header(t, path, "v:0")?;
    assert_eq!(h["codec_name"], "h264");
    assert_eq!(int(&h["start_pts"])?, 0);
    assert_eq!(pair(&h["time_base"])?, (1, u64::from(f.ticks)));
    let (pts, b, s) = physical_report(t, path)?;
    assert!(b > 0, "source must be genuine reordered H.264");
    assert_eq!(s, i128::from(u8::from(f.audio_first)));
    let ids: Vec<_> = if f.vfr {
        assert_eq!(pair(&h["avg_frame_rate"])?, (144, 1));
        assert_eq!(pair(&h["r_frame_rate"])?, (288, 1));
        (0..144).map(|i| 2 * i + i % 2).collect()
    } else {
        (0..f.count).collect()
    };
    let step = if f.vfr {
        50
    } else if f.rate.contains('/') {
        1001
    } else {
        100
    };
    assert_eq!(
        pts,
        ids.iter().map(|i| *i as i128 * step).collect::<Vec<_>>()
    );
    let decoded = video(t, path)?;
    assert_eq!(
        decoded.chunks_exact(BYTES).map(barcode).collect::<Vec<_>>(),
        ids
    );
    Ok((decoded, pts, b))
}
fn settings(t: &MediaTools, path: &Path, f: Format) -> Result<Timeline> {
    let mut cut = Timeline::default();
    cut.base.width = W as u32;
    cut.base.height = H as u32;
    cut.base.fps = 60;
    let m = t.probe(path)?;
    assert_eq!(m.duration_ms, f.duration_ms);
    assert!(m.has_audio);
    cut.base.clips.push(Clip {
        id: V1,
        in_ms: 0,
        out_ms: m.duration_ms,
        media: m,
        blur_frames: 0,
        volume: 0.83,
    });
    cut.validate()?;
    Ok(cut)
}
fn programme(t: &MediaTools, p: &Path, count: u64) -> Result<(Vec<u8>, Vec<[f32; 2]>)> {
    let (m, c) = t.probe_baked_program(p, 60)?;
    assert_eq!(c.fps(), 60);
    assert_eq!(c.frames(), count);
    assert!(m.has_audio);
    let h = header(t, p, "v:0")?;
    assert_eq!(pair(&h["time_base"])?, (1, 60));
    assert_eq!(int(&h["duration_ts"])?, i128::from(count));
    let (pts, _, _) = physical_report(t, p)?;
    assert_eq!(pts, (0..i128::from(count)).collect::<Vec<_>>());
    let a = header(t, p, "a:0")?;
    assert_eq!(a["codec_name"], "aac");
    assert_eq!(a["channel_layout"], "stereo");
    assert_eq!(pair(&a["time_base"])?, (1, 48_000));
    assert_eq!(int(&a["sample_rate"])?, 48_000);
    assert_eq!(int(&a["start_pts"])?, 0);
    let valid = count * PCM / 60;
    assert_eq!(int(&a["duration_ts"])?, i128::from(valid));
    let pcm = audio(t, p)?;
    assert!((valid..valid + 1024).contains(&(pcm.len() as u64)));
    let pixels = video(t, p)?;
    assert_eq!(pixels.len(), count as usize * BYTES);
    Ok((pixels, pcm))
}
fn packets(t: &MediaTools, p: &Path) -> Result<Value> {
    probe(t,p,&["-show_packets","-show_data_hash","sha256","-show_entries",
        "packet=stream_index,pts,dts,duration,data_hash:packet_side_data=side_data_type,skip_samples,discard_padding"])
}
fn energy(block: &[[f32; 2]], ch: usize) -> f64 {
    (block.iter().map(|x| f64::from(x[ch]).powi(2)).sum::<f64>() / block.len() as f64).sqrt()
}
fn pitch(pcm: &[[f32; 2]], channel: usize, centre: f64) -> (usize, f64) {
    // Hann-windowed direct DFT over an interior 250ms window. First search
    // all 80..1600 Hz (including a possible 1/4-rate repitch); narrow only
    // after finding the global candidate on a 4 Hz grid. Phasor recurrence
    // avoids a sine call for every input sample/Fourier bin.
    let lo = ((centre - 0.125) * PCM as f64) as usize;
    let hi = ((centre + 0.125) * PCM as f64) as usize;
    let n = hi - lo;
    let mut gain = 0.0;
    let tapered: Vec<_> = pcm[lo..hi]
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let w = 0.5 - 0.5 * (TAU * i as f64 / (n - 1) as f64).cos();
            gain += w;
            f64::from(v[channel]) * w
        })
        .collect();
    let power = |f: usize| {
        let (step_y, step_x) = (TAU * f as f64 / PCM as f64).sin_cos();
        let (mut x, mut y, mut re, mut im) = (1.0, 0.0, 0.0, 0.0);
        for &v in &tapered {
            re += v * x;
            im += v * y;
            (x, y) = (x * step_x - y * step_y, y * step_x + x * step_y);
        }
        re * re + im * im
    };
    let coarse = (80..=1600)
        .step_by(4)
        .map(|f| (f, power(f)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .unwrap()
        .0;
    let (f, p) = (coarse - 8..=coarse + 8)
        .map(|f| (f, power(f)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .unwrap();
    (f, 2.0 * p.sqrt() / gain)
}
fn sound_witness(pcm: &[[f32; 2]], factor: f64) -> ([f64; 2], [[usize; 2]; 2]) {
    let (mut measured, mut peaks) = ([0.; 2], [[0; 2]; 2]);
    for (i, &onset) in ATTACK.iter().enumerate() {
        let target = onset * factor;
        let within = (target - 0.20).max(0.0);
        let starting = (within * PCM as f64).round() as usize;
        let test = &pcm[starting..starting + 24_000];
        let k = test
            .chunks_exact(240)
            .position(|x| energy(x, 0) > 0.100)
            .expect("there must be an audible programme event");
        measured[i] = (starting + k * 240) as f64 / PCM as f64;
        assert!(
            (measured[i] - target).abs() <= 0.120,
            "atempo attack {i}: observed={}s expected={}s",
            measured[i],
            target
        );
        for ch in 0..2 {
            let (freq, amplitude) = pitch(pcm, ch, (onset + 0.275) * factor);
            peaks[i][ch] = freq;
            assert!(
                amplitude > 0.045,
                "no dominant physical tone in region {i}, channel {ch}"
            );
            let nominal = TONES[i][ch];
            // Existing cascaded atempo can shift the strongest local bin
            // slightly. This is pitch retention in bounded measurements,
            // not equality with original PCM or the exact source tone.
            let tolerance_hz = if factor == 1.0 { 5.0 } else { nominal * 0.01 };
            assert!(
                (freq as f64 - nominal).abs() <= tolerance_hz,
                "energy shifted pitch for region {i}, channel {ch}: {peaks:?}, nominal {nominal}, tolerance {tolerance_hz} Hz"
            );
        }
    }
    (measured, peaks)
}
fn preserve_a1(
    t: &MediaTools,
    d: &Path,
    muted: &Timeline,
    f: Format,
    expected_ids: &[usize],
) -> Result<(usize, usize)> {
    // The muted V1's embedded ALAC is present and must stay muted, but the
    // normal independent mixer still receives a real stereo A1. Compare to
    // an audio-only timeline that fills the very same Program length with
    // black and uses precisely this A1 source, trim, placement and gain.
    let length = muted.duration_ms();
    let start_ms = 713;
    let in_ms = 41;
    let out_ms = length - start_ms + in_ms;
    let wav = d.join(format!("{}-independent-a1.wav", f.slug));
    stimulus_audio(&wav, out_ms * PCM / 1_000)?;
    let source_bytes = fs::read(&wav)?;
    let (path, source_duration_ms) = t.probe_audio(&wav)?;
    let a1 = AudioClip {
        id: 90,
        path,
        source_duration_ms,
        in_ms,
        out_ms,
        start_ms,
        gain: 0.61,
        track: 0,
    };
    let mut with_a1 = muted.clone();
    with_a1.audio.push(a1.clone());
    let mut only_a1 = Timeline::default();
    only_a1.base.width = muted.base.width;
    only_a1.base.height = muted.base.height;
    only_a1.base.fps = 60;
    only_a1.audio.push(a1);
    with_a1.validate()?;
    only_a1.validate()?;
    assert_eq!(with_a1.duration_ms(), length);
    assert_eq!(only_a1.duration_ms(), length);
    let version = d.join(format!("{}-muted-conform-a1.kadrs", f.slug));
    with_a1.save(&version)?;
    let saved = fs::read(&version)?;
    let reopened = Timeline::load(&version)?;
    assert_eq!(reopened, with_a1);
    let out = d.join(format!("{}-muted-conform-a1.mp4", f.slug));
    let black = d.join(format!("{}-black-a1.mp4", f.slug));
    render(t, &reopened, &out, |_| {})?;
    let (pixels, pcm) = programme(t, &out, f.count as u64)?;
    assert_eq!(
        pixels.chunks_exact(BYTES).map(barcode).collect::<Vec<_>>(),
        expected_ids
    );
    render(t, &only_a1, &black, |_| {})?;
    let (_, reference) = programme(t, &black, f.count as u64)?;
    assert_eq!(pcm, reference, "muted V1 altered the independent A1 mix");
    assert!(pcm[20_000..30_000].iter().all(|v| *v == [0., 0.]));
    assert!(
        energy(&pcm[48_000..52_000], 0) > 0.10,
        "an audible A1 witness, not accidental total mute, is required"
    );
    let audio_packets = |p| {
        probe(t,p,&["-select_streams","a:0","-show_packets","-show_data_hash","sha256",
        "-show_entries","packet=stream_index,pts,dts,duration,data_hash:packet_side_data=side_data_type,skip_samples,discard_padding"])
    };
    let actual = audio_packets(&out)?;
    assert_eq!(
        actual,
        audio_packets(&black)?,
        "independent A1 encoded AAC packets/PTS changed"
    );
    assert_eq!(fs::read(&version)?, saved);
    assert_eq!(fs::read(&wav)?, source_bytes);
    Ok((
        pcm.len(),
        actual["packets"]
            .as_array()
            .context("missing real A1 AAC packets")?
            .len(),
    ))
}

fn record_legacy(d: &Path, name: &str, cut: &Timeline, video: &Path) -> Result<()> {
    if let Some(folder) = std::env::var_os("KADRS_V50_LEGACY_DIR") {
        let dst = Path::new(&folder);
        let mut side = cut.clone();
        let m = &mut side.base.clips[0].media;
        assert!(m.path.starts_with(d));
        let copy = dst.join(m.path.file_name().unwrap());
        if !copy.is_file() {
            fs::copy(&m.path, &copy)?;
        }
        m.path = copy;
        side.save(&dst.join(format!("{name}.kadrs")))?;
        fs::copy(video, dst.join(format!("{name}-candidate050.mp4")))?;
    }
    Ok(())
}
fn source_monitor(
    t: &MediaTools,
    s: &HighRateSource,
    frames: &[u8],
    rate: u32,
    count: u64,
) -> Result<usize> {
    let sec = u64::from(rate);
    // Not sorted: exact forward/backward, random, GOP, native-second seek,
    // a final frame and a backwards request from EOF.
    let selections = [
        0,
        1,
        71,
        72,
        sec - 1,
        sec,
        sec + 1,
        count - 2,
        count - 1,
        sec + 37,
        3,
        sec - 2,
    ];
    for &i in &selections {
        let got = preview_high_rate_frame(t, s, i, W as u32, H as u32, &GO)?;
        assert_eq!(barcode(&got), i as usize);
        assert_eq!(
            got,
            frames[i as usize * BYTES..(i as usize + 1) * BYTES],
            "Source differs from independent full sequential decode at {rate}p ordinal {i}"
        );
    }
    assert!(preview_high_rate_frame(t, s, count, W as u32, H as u32, &GO).is_err());
    assert!(preview_high_rate_frame(t, s, 0, 962, 542, &GO).is_err());
    assert!(preview_high_rate_frame(t, s, 0, W as u32, H as u32, &AtomicBool::new(true)).is_err());
    Ok(selections.len())
}

#[test]
fn genuine_144_240_source_and_60p_all_picture_forward_conform() -> Result<()> {
    let t = MediaTools::discover()?;
    let d = tempfile::tempdir()?;
    for (f, native, speed) in [(C144, 144, 60_f32 / 144.), (C240, 240, 0.25)] {
        let started = Instant::now();
        let p = original(&t, d.path(), f)?;
        let bytes = fs::read(&p)?;
        let (source_frames, expected_pts, bframes) = actual_original(&t, &p, f)?;
        let source_pcm = audio(&t, &p)?;
        assert_eq!(source_pcm.len(), 96_000);
        let (reference_attacks, reference_pitch) = sound_witness(&source_pcm, 1.0);
        let mut cut = settings(&t, &p, f)?;
        let m = cut.base.clips[0].media.clone();
        let ordinary = d.path().join(format!("{}-60-original-speed.mp4", f.slug));
        render(&t, &cut, &ordinary, |_| {})?;
        let (coarse, normal_sound) = programme(&t, &ordinary, 120)?;
        let normal_ids: Vec<_> = coarse.chunks_exact(BYTES).map(barcode).collect();
        assert_eq!(normal_ids.len(), 120);
        assert!(normal_ids.windows(2).all(|a| a[0] < a[1]));
        assert!(normal_ids.last().unwrap() < &f.count);
        assert!(
            normal_ids.windows(2).any(|a| a[1] - a[0] > 1),
            "ordinary must visibly decimate"
        );
        let (regular_attack, regular_pitch) = sound_witness(&normal_sound, 1.);
        record_legacy(d.path(), &format!("{}-ordinary", f.slug), &cut, &ordinary)?;
        let ordinary_snapshot = serde_json::to_vec(&cut)?;
        let old_track = fs::read(&ordinary)?;
        assert_eq!(high_rate_hint(&t, &m, &GO)?, Some(native));
        let proof = verify_high_rate_source(&t, &m, &GO)?;
        assert_eq!((proof.fps(), proof.frames()), (native, f.count as u64));
        for (i, &actual) in expected_pts.iter().enumerate() {
            let (tick, a, b) = proof
                .frame_pts(i as u64)
                .context("missing certified ordinal")?;
            assert!(a > 0 && b > 0);
            assert_eq!(
                i128::from(tick) * i128::from(a) * i128::from(f.ticks),
                actual * i128::from(b)
            );
        }
        assert!(proof.frame_pts(f.count as u64).is_none());
        assert_eq!(serde_json::to_vec(&cut)?, ordinary_snapshot);
        assert_eq!(fs::read(&ordinary)?, old_track);
        let seeks = source_monitor(&t, &proof, &source_frames, native, f.count as u64)?;

        cut.set_primary_retime(V1, Retime::Forward { speed })?;
        let inherited_path = d
            .path()
            .join(format!("{}-unmuted-stock-retimed.mp4", f.slug));
        render(&t, &cut, &inherited_path, |_| {})?;
        let (_, inherited_sound) = programme(&t, &inherited_path, f.count as u64)?;
        let (old_attacks, old_pitches) = sound_witness(&inherited_sound, native as f64 / 60.);
        record_legacy(
            d.path(),
            &format!("{}-forward-unmuted", f.slug),
            &cut,
            &inherited_path,
        )?;

        // This is the explicitly muted new Source conform. The real ALAC
        // origin remains unchanged; ordinary unmuted retime is above.
        assert!(cut.base.clips[0].media.has_audio);
        cut.base.clips[0].volume = 0.0;
        cut.validate()?;
        let project_path = d.path().join(format!("{}-conform.kadrs", f.slug));
        let p1 = d.path().join(format!("{}-60-conform.mp4", f.slug));
        let p2 = d.path().join(format!("{}-60-conform-repeat.mp4", f.slug));
        cut.save(&project_path)?;
        let saved = fs::read(&project_path)?;
        let snapshot = serde_json::to_vec(&cut)?;
        let opened = Timeline::load(&project_path)?;
        assert_eq!(opened, cut);
        render(&t, &opened, &p1, |_| {})?;
        let (slow, slow_pcm) = programme(&t, &p1, f.count as u64)?;
        let every_id: Vec<_> = slow.chunks_exact(BYTES).map(barcode).collect();
        assert_eq!(every_id, (0..f.count).collect::<Vec<_>>());
        let (slow_m, slow_clock) = t.probe_baked_program(&p1, 60)?;
        for i in [0, 1, (f.count / 2) as u64, f.count as u64 - 1] {
            let px = t.preview_baked_program_frame(&slow_m, slow_clock, i, W as u32, H as u32)?;
            assert_eq!(barcode(&px), i as usize);
            assert_eq!(px,slow[i as usize * BYTES..(i as usize+1)*BYTES],
                "actual Program frame helper must produce the whole preserved sequence's requested frame");
        }
        assert!(
            slow_pcm.iter().all(|v| *v == [0., 0.]),
            "the explicitly muted conform must not emit anything from the real embedded ALAC"
        );
        render(&t, &cut, &p2, |_| {})?;
        assert_eq!(fs::read(&p1)?, fs::read(&p2)?);
        assert_eq!(packets(&t, &p1)?, packets(&t, &p2)?);
        assert_eq!(slow_pcm, audio(&t, &p2)?);
        assert_eq!(fs::read(&project_path)?, saved);
        assert_eq!(serde_json::to_vec(&cut)?, snapshot);
        let (a1_pcm, a1_packets) = preserve_a1(&t, d.path(), &cut, f, &every_id)?;
        assert_eq!(serde_json::to_vec(&cut)?, snapshot);
        proof.revalidate()?;
        assert_eq!(fs::read(&p)?, bytes);
        eprintln!("{} actual {native} CFR / source {} frames, {bframes} B, {seeks} Source RGBA seeks exact, source tick step={}, all {} muted 60p IDs, ordinary120 first/last={}/{}, valid PCM {}/{} decoded exact zero; independent A1 {a1_pcm} PCM frames and {a1_packets} AAC packets/PTS exact black baseline; muted repeat {} bytes exact, {}ms",
            f.suffix, f.count, expected_pts[1], every_id.len(), normal_ids[0], normal_ids[119],
            f.count*800, slow_pcm.len(), fs::metadata(&p1)?.len(),started.elapsed().as_millis());
        eprintln!("{native} raw attacks {reference_attacks:?}, ordinary {regular_attack:?}, UNMUTED legacy slow {old_attacks:?}; pitches raw {reference_pitch:?}, ordinary {regular_pitch:?}, unmuted legacy slow {old_pitches:?}");
    }
    Ok(())
}

#[test]
fn ordinary_120_fractional_and_real_vfr_are_not_promoted_by_a_rate_hint() -> Result<()> {
    let t = MediaTools::discover()?;
    let d = tempfile::tempdir()?;
    for (f, count, expected_hint) in [(C120, 60, None), (NTSC, 120, None), (VFR, 60, Some(144))] {
        let p = original(&t, d.path(), f)?;
        let bytes = fs::read(&p)?;
        let (frames, pts, b) = actual_original(&t, &p, f)?;
        let in_ok: Vec<_> = frames.chunks_exact(BYTES).map(barcode).collect();
        let v = header(&t, &p, "v:0")?;
        let avg = pair(&v["avg_frame_rate"])?;
        let tagged = pair(&v["r_frame_rate"])?;
        let mut cut = settings(&t, &p, f)?;
        let m = cut.base.clips[0].media.clone();
        assert_eq!(high_rate_hint(&t, &m, &GO)?, expected_hint);
        let fail = verify_high_rate_source(&t, &m, &GO)
            .expect_err("unsupported/irregular source promoted");
        if f.vfr {
            let deltas: Vec<_> = pts.windows(2).map(|p| p[1] - p[0]).collect();
            assert!(deltas.contains(&50) && deltas.contains(&150));
        }
        let a = d.path().join(format!("{}-60-ordinary.mp4", f.slug));
        render(&t, &cut, &a, |_| {})?;
        let (p0, s0) = programme(&t, &a, count)?;
        let displayed: Vec<_> = p0.chunks_exact(BYTES).map(barcode).collect();
        assert!(displayed.iter().all(|id| in_ok.contains(id)));
        assert!(displayed.windows(2).all(|i| i[0] <= i[1]));
        assert!(energy(&s0[24_000..28_000], 0) > 0.10);
        if f.slug == "c120" {
            assert_eq!(
                displayed,
                (0..120).step_by(2).collect::<Vec<_>>(),
                "ordinary exact 120 -> 60 keeps its existing even pictures"
            );
        }
        record_legacy(d.path(), &format!("{}-ordinary", f.slug), &cut, &a)?;
        if f.vfr {
            // Same factory speed as certified 144, but on a real false hint.
            // Retiming must still work as legacy (not promote it or fail).
            cut.set_primary_retime(
                V1,
                Retime::Forward {
                    speed: 60_f32 / 144.,
                },
            )?;
            let a = d.path().join("vfr-60-legacy-forward.mp4");
            render(&t, &cut, &a, |_| {})?;
            let (slow, _) = programme(&t, &a, 144)?;
            let fallback: Vec<_> = slow.chunks_exact(BYTES).map(barcode).collect();
            assert!(fallback.iter().all(|i| in_ok.contains(i)));
            assert_ne!(
                fallback, in_ok,
                "irregular physical time may not be relabelled exact"
            );
            record_legacy(d.path(), "vfr-forward", &cut, &a)?;
        }
        assert_eq!(fs::read(&p)?, bytes);
        eprintln!("{} true original {} decoded barcodes, {b} B pictures, avg {avg:?} r {tagged:?}: hint {expected_hint:?}, verifier refused ({fail:#}); ordinary 60p {count} frames, physical first/last {}/{}",
            f.slug, in_ok.len(),displayed[0],displayed[displayed.len()-1]);
    }
    Ok(())
}

#[test]
fn native_source_witness_refuses_missing_and_replaced_even_identical_bytes() -> Result<()> {
    let t = MediaTools::discover()?;
    let d = tempfile::tempdir()?;
    let p = original(&t, d.path(), C144)?;
    let bytes = fs::read(&p)?;
    let src = d.path().join("mutable-copy.mp4");
    let other = d.path().join("other-regular-inode.mp4");
    fs::copy(&p, &src)?;
    fs::copy(&p, &other)?;
    let imported = t.probe(&src)?;
    let old = verify_high_rate_source(&t, &imported, &GO)?;
    let end = old.frames() - 1;
    assert_eq!(
        barcode(&preview_high_rate_frame(
            &t, &old, end, W as u32, H as u32, &GO
        )?),
        end as usize
    );
    assert!(verify_high_rate_source(&t, &imported, &AtomicBool::new(true)).is_err());
    // Physically distinct file despite exactly matching bytes, unchanged rate,
    // length, timestamps in its stream and visible barcode.
    fs::rename(&other, &src)?;
    assert_eq!(fs::read(&src)?, bytes);
    assert!(old.revalidate().is_err());
    assert!(preview_high_rate_frame(&t, &old, 0, W as u32, H as u32, &GO).is_err());
    let reopen = MediaTools::discover()?;
    let fresh = verify_high_rate_source(&reopen, &reopen.probe(&src)?, &GO)?;
    assert_eq!(fresh.frames(), old.frames());
    fs::remove_file(&src)?;
    assert!(fresh.revalidate().is_err());
    assert!(preview_high_rate_frame(&reopen, &fresh, 0, W as u32, H as u32, &GO).is_err());
    assert!(high_rate_hint(&reopen, &imported, &GO).is_err());
    assert_eq!(fs::read(&p)?, bytes);
    eprintln!("Source actual certified frame {end} decoded; replaced regular file with identical bytes and then deletion both refused; untouched original {} bytes",bytes.len());
    Ok(())
}
