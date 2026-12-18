//! Independent production FFmpeg acceptance for the fractional-ms native V1 clock.
//! Expected source frames and sample segments below are authored fixture arithmetic,
//! never derived from PrecisionChange, Timeline::video_spans, or its native DTO.
use kadrs::compose::render_with_settings;
use kadrs::export_settings::{ExportSettings, VideoRate};
use kadrs::media::MediaTools;
use kadrs::precision_edit::{plan, plan_native, Operation};
use kadrs::timeline::{AudioClip, Timeline};
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;

const WIDTH: u32 = 224;
const HEIGHT: u32 = 126;
const SRC_MS: usize = 3500;
const RATE: usize = 48000;
const SOURCE_MS: [(usize, usize); 4] = [(1750, 2250), (2250, 2750), (1250, 1750), (2500, 3000)];
const GUIDE_MS: usize = 1550;
const GUIDE_GAIN: f32 = 0.42;
const MAX_AAC_CUT_SAMPLES: isize = 48; // 1 ms; shortest supported frame here is 400 samples
const MAX_INTERIOR_LAG: isize = 2;
type Pcm = [f32; 2];
type Ranges = [(usize, usize); 4];

fn invoke(cmd: &mut Command) -> Vec<u8> {
    let output = cmd.output().expect("run local FFmpeg process");
    assert!(
        output.status.success(),
        "{cmd:?}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn synth_source(src: usize, n: usize) -> Pcm {
    use std::f64::consts::TAU;
    let t = n as f64 / RATE as f64;
    let r = src as f64;
    let tone = |phase: f64| (TAU * phase).sin();
    // Two stereo phase codes with incommensurate glides and a nonstationary
    // envelope; no same-coloured tone can mask a copied frame-sized block.
    let left = (0.137 + 0.029 * tone(5.3 * t + r * 0.11))
        * tone((313.0 + 119.0 * r) * t + (76.0 + 23.0 * r) * t * t)
        + 0.063 * tone((1289.0 + 139.0 * r) * t + 0.014 * tone(12.1 * t));
    let right = (0.152 + 0.026 * tone(7.7 * t + r * 0.21))
        * tone((433.0 + 157.0 * r) * t + (54.0 + 29.0 * r) * t * t)
        + 0.053 * tone((1447.0 + 131.0 * r) * t + 0.021 * tone(9.7 * t));
    [left as f32, right as f32]
}

fn synth_guide(n: usize) -> Pcm {
    let mut x = 0.;
    for (i, ms) in [240, 655, 1035, 1255].into_iter().enumerate() {
        let start = ms * 48;
        let width = 3072;
        if let Some(q) = n.checked_sub(start).filter(|q| *q < width) {
            let time = q as f64 / RATE as f64;
            let smooth = (std::f64::consts::PI * q as f64 / width as f64)
                .sin()
                .powi(2);
            x += 0.13 * smooth * (std::f64::consts::TAU * (3475. + 150. * i as f64) * time).sin();
        }
    }
    [x as f32, (-0.83 * x) as f32]
}

fn write_pcm(path: &Path, samples: impl Iterator<Item = Pcm>, count: usize) -> Vec<Pcm> {
    let scale = i16::MAX as f32;
    let size = (count * 4) as u32;
    let mut out = Vec::with_capacity(size as usize + 44);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + size).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&2_u16.to_le_bytes());
    out.extend_from_slice(&(RATE as u32).to_le_bytes());
    out.extend_from_slice(&(RATE as u32 * 4).to_le_bytes());
    out.extend_from_slice(&4_u16.to_le_bytes());
    out.extend_from_slice(&16_u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&size.to_le_bytes());
    let saved: Vec<_> = samples
        .map(|pair| {
            pair.map(|x| {
                assert!(x.is_finite() && x.abs() < 0.5);
                let quantized = (x * scale).round() as i16;
                out.extend_from_slice(&quantized.to_le_bytes());
                quantized as f32 / 32768.
            })
        })
        .collect();
    assert_eq!(saved.len(), count);
    fs::write(path, out).unwrap();
    saved
}

fn make_source(tools: &MediaTools, fps: u32, src: usize, file: &Path, pcm: &Path) {
    let source_count = SRC_MS * 48;
    write_pcm(
        pcm,
        (0..source_count).map(|i| synth_source(src, i)),
        source_count,
    );
    let ord_base = (src + 1) * 2048 + 1;
    // Encoded row is independent of audio. The bar payload deliberately differs
    // from existing old-clock test fixtures, and the rest of the picture moves.
    let image = format!(
        "nullsrc=s={WIDTH}x{HEIGHT}:r={fps}:d=3.5,geq=lum='if(between(Y,24,55),32+191*mod(floor(({ord_base}+3*N)/pow(2,floor(X/16))),2),38+84*lt(abs(X-mod(7*N+39*{src},W)),13))':cb={}:cr={}",
        98 + 17 * src,
        166 - 13 * src
    );
    invoke(
        Command::new(tools.ffmpeg())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-filter_threads",
                "1",
                "-f",
                "lavfi",
                "-i",
                &image,
                "-i",
            ])
            .arg(pcm)
            .args([
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-vf",
                "setsar=1",
                "-pix_fmt",
                "yuv420p",
                "-fps_mode",
                "passthrough",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-crf",
                "0",
                "-threads:v",
                "1",
                "-c:a",
                "aac",
                "-b:a",
                "320k",
                "-video_track_timescale",
                "120000",
            ])
            .arg(file),
    );
    fs::remove_file(pcm).unwrap();
}

fn probe(tools: &MediaTools, file: &Path, params: &[&str]) -> Value {
    let sibling = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    serde_json::from_slice(&invoke(
        Command::new(sibling)
            .args(["-v", "error"])
            .args(params)
            .args(["-of", "json"])
            .arg(file),
    ))
    .unwrap()
}

fn decoded_picture_ids(tools: &MediaTools, file: &Path) -> Vec<usize> {
    let bytes = invoke(
        Command::new(tools.ffmpeg())
            .args(["-nostdin", "-v", "error", "-threads", "1", "-i"])
            .arg(file)
            .args([
                "-map",
                "0:v:0",
                "-an",
                "-filter_threads",
                "1",
                "-vf",
                "crop=224:8:0:36,scale=112:1:flags=area,format=gray",
                "-fps_mode",
                "passthrough",
                "-c:v",
                "rawvideo",
                "-threads:v",
                "1",
                "-f",
                "rawvideo",
                "pipe:1",
            ]),
    );
    assert_eq!(bytes.len() % 112, 0);
    bytes
        .chunks_exact(112)
        .map(|line| {
            (0..14).fold(0, |value, bit| {
                let x = line[bit * 8 + 4];
                assert!(!(77..=175).contains(&x), "ambiguous source barcode {x}");
                value | (usize::from(x >= 124) << bit)
            })
        })
        .collect()
}

fn pcm(tools: &MediaTools, file: &Path) -> Vec<Pcm> {
    let bytes = invoke(
        Command::new(tools.ffmpeg())
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(file)
            .args([
                "-map", "0:a:0", "-ar", "48000", "-ac", "2", "-f", "f32le", "pipe:1",
            ]),
    );
    assert_eq!(bytes.len() % 8, 0);
    bytes
        .chunks_exact(8)
        .map(|p| {
            [
                f32::from_le_bytes(p[..4].try_into().unwrap()),
                f32::from_le_bytes(p[4..].try_into().unwrap()),
            ]
        })
        .collect()
}

fn integer(v: &Value) -> i64 {
    v.as_i64().or_else(|| v.as_str()?.parse().ok()).unwrap()
}
fn rational(v: &Value) -> (i64, i64) {
    let (a, b) = v.as_str().unwrap().split_once('/').unwrap();
    (a.parse().unwrap(), b.parse().unwrap())
}

fn check_clock(tools: &MediaTools, file: &Path, fps: u32, frames: usize, samples: usize) {
    let v = probe(tools, file, &[
        "-select_streams", "v:0", "-show_streams", "-show_frames", "-show_entries",
        "stream=codec_name,time_base,avg_frame_rate,start_pts,duration_ts:frame=best_effort_timestamp",
    ]);
    let s = &v["streams"][0];
    assert_eq!(s["codec_name"], "h264");
    assert_eq!(integer(&s["start_pts"]), 0);
    assert_eq!(rational(&s["avg_frame_rate"]), (fps.into(), 1));
    let (a, b) = rational(&s["time_base"]);
    assert_eq!(
        integer(&s["duration_ts"]) * a * i64::from(fps),
        frames as i64 * b,
        "{file:?}"
    );
    let f = v["frames"].as_array().unwrap();
    assert_eq!(f.len(), frames, "{file:?}");
    for (i, item) in f.iter().enumerate() {
        assert_eq!(
            integer(&item["best_effort_timestamp"]) * a * i64::from(fps),
            i as i64 * b,
            "{i} in {file:?}"
        );
    }
    let audio = probe(tools, file, &[
        "-select_streams", "a:0", "-show_streams", "-show_packets", "-show_entries",
        "stream=codec_name,time_base,channels,sample_rate,start_pts,duration_ts:packet=pts,duration,side_data_list",
    ]);
    let s = &audio["streams"][0];
    assert_eq!(s["codec_name"], "aac");
    assert_eq!(integer(&s["channels"]), 2);
    assert_eq!(integer(&s["sample_rate"]), RATE as i64);
    assert_eq!(rational(&s["time_base"]), (1, RATE as i64));
    assert_eq!(integer(&s["start_pts"]), 0);
    assert_eq!(integer(&s["duration_ts"]), samples as i64, "{file:?}");
    let packets = audio["packets"].as_array().unwrap();
    assert_eq!(integer(&packets[0]["pts"]), -1024);
    assert!(packets[0]["side_data_list"]
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x["skip_samples"] == 1024));
    let mut end = 0;
    for p in &packets[1..] {
        assert_eq!(integer(&p["pts"]), end);
        let count = integer(&p["duration"]);
        assert!((1..=1024).contains(&count));
        end += count;
    }
    assert_eq!(end, samples as i64);
}

fn dot_correlation(actual: &[Pcm], expected: &[Pcm]) -> f64 {
    let (a2, b2, ab) = actual
        .iter()
        .zip(expected)
        .flat_map(|(a, b)| a.iter().zip(b))
        .fold((0.0, 0.0, 0.0), |(aa, bb, ab), (&x, &y)| {
            let (x, y) = (f64::from(x), f64::from(y));
            (aa + x * x, bb + y * y, ab + x * y)
        });
    assert!(a2 > 0.1 && b2 > 0.1);
    ab / (a2 * b2).sqrt()
}
fn sse(a: Pcm, b: Pcm) -> f64 {
    a.into_iter()
        .zip(b)
        .map(|(x, y)| f64::from(x - y).powi(2))
        .sum()
}
fn add(a: Pcm, b: Pcm) -> Pcm {
    [a[0] + b[0] * GUIDE_GAIN, a[1] + b[1] * GUIDE_GAIN]
}

fn baseline_frames(fps: u32) -> Ranges {
    SOURCE_MS.map(|(l, r)| {
        assert_eq!(l * fps as usize % 1000, 0);
        assert_eq!(r * fps as usize % 1000, 0);
        (l * fps as usize / 1000, r * fps as usize / 1000)
    })
}
fn independent_ranges(base: Ranges, op: Operation, frames: usize) -> Ranges {
    let [a, b, c, d] = base;
    match op {
        Operation::RippleHead => [a, (b.0 + frames, b.1), c, d],
        Operation::RippleTail => [a, (b.0, b.1 + frames), c, d],
        Operation::Slip => [a, (b.0 + frames, b.1 + frames), c, d],
        Operation::Slide => [(a.0, a.1 + frames), b, (c.0 + frames, c.1), d],
        Operation::Roll => unreachable!("Roll has its own one-frame oracle"),
    }
}
fn expected_ids(ranges: Ranges) -> Vec<usize> {
    ranges
        .into_iter()
        .enumerate()
        .flat_map(|(i, (l, r))| (l..r).map(move |n| (i + 1) * 2048 + 1 + 3 * n))
        .collect()
}

fn assert_audiovisual(
    tools: &MediaTools,
    file: &Path,
    fps: u32,
    ranges: Ranges,
    sources: &[Vec<Pcm>; 4],
    guide: &[Pcm],
) {
    let stride = RATE / fps as usize;
    assert_eq!(stride * fps as usize, RATE);
    let ids = expected_ids(ranges);
    let total = ids.len() * stride;
    check_clock(tools, file, fps, ids.len(), total);
    assert_eq!(
        decoded_picture_ids(tools, file),
        ids,
        "pixel ordinal / donor: {file:?}"
    );
    let p = pcm(tools, file);
    assert!((total..total + 1024).contains(&p.len()), "{file:?}");
    assert!(p.iter().flatten().all(|v| v.is_finite() && v.abs() < 0.7));
    let cue = |sample: usize| guide.get(sample).copied().unwrap_or([0.; 2]);
    let mut expected = Vec::with_capacity(total);
    let mut ends = Vec::new();
    for (src, (from, to)) in ranges.into_iter().enumerate() {
        for s in &sources[src][from * stride..to * stride] {
            expected.push(add(*s, cue(expected.len())));
        }
        ends.push(expected.len());
    }
    let mut max_interior_lag = 0;
    let mut min_correlation = 1.0_f64;
    let mut offset = 0;
    for end in &ends {
        let orig = &expected[offset + 1000..end - 1000];
        let best = (-8_isize..=8)
            .map(|shift| {
                (
                    shift,
                    dot_correlation(
                        &p[(offset as isize + 1000 + shift) as usize
                            ..(*end as isize - 1000 + shift) as usize],
                        orig,
                    ),
                )
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap();
        assert!(
            best.1 > 0.99 && best.0.abs() <= MAX_INTERIOR_LAG,
            "{file:?}: {best:?}"
        );
        min_correlation = min_correlation.min(best.1);
        max_interior_lag = max_interior_lag.max(best.0.abs());
        offset = *end;
    }
    let mut cut_errors = Vec::new();
    for (i, &cut) in ends.iter().take(3).enumerate() {
        let left_out = (ranges[i].1 * stride) as isize;
        let right_in = (ranges[i + 1].0 * stride) as isize;
        let pad = 112_isize;
        // Independent best-change-point estimator. Each source is extended
        // locally past the proposed seam, but at its own fixed sample phase.
        let two: Vec<_> = (-pad..pad)
            .map(|j| {
                let sample = (cut as isize + j) as usize;
                (
                    sse(
                        p[sample],
                        add(sources[i][(left_out + j) as usize], cue(sample)),
                    ),
                    sse(
                        p[sample],
                        add(sources[i + 1][(right_in + j) as usize], cue(sample)),
                    ),
                )
            })
            .collect();
        let mut cost: f64 = two.iter().map(|(_, r)| r).sum();
        let (mut best, mut where_) = (cost, -pad);
        for (ind, (l, r)) in two.into_iter().enumerate() {
            cost += l - r;
            if cost < best {
                best = cost;
                where_ = ind as isize + 1 - pad;
            }
        }
        assert!(
            where_.abs() <= MAX_AAC_CUT_SAMPLES,
            "{file:?} seam {cut}: {where_} samples"
        );
        cut_errors.push(where_);
    }
    eprintln!(
        "{} {fps} fps: {} frames, {total} authored audio samples, min interior correlation {min_correlation:.6}, max lag {max_interior_lag}, seam residuals {cut_errors:?}",
        file.file_name().unwrap().to_string_lossy(),
        ids.len()
    );
}

fn render(tools: &MediaTools, cut: &Timeline, path: &Path) {
    let mut s = ExportSettings::from_timeline(cut);
    s.video_rate = VideoRate::Crf(0);
    s.audio_kbps = 320;
    render_with_settings(tools, cut, path, &s, |_| {}).unwrap();
}
fn save_native(cut: &Timeline, path: &Path, fps: u32, ranges: Ranges) -> Timeline {
    cut.save(path).unwrap();
    let v: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(v["version"], 18);
    let n = &v["timeline"]["native_v1"];
    assert_eq!(n["fps"], fps);
    let c = n["clips"].as_array().unwrap();
    assert_eq!(c.len(), 4);
    for (index, ((l, r), row)) in ranges.into_iter().zip(c).enumerate() {
        assert_eq!(integer(&row["id"]), index as i64 + 1);
        assert!(row.get("gap").is_none_or(|x| integer(x) == 0));
        assert_eq!(
            (integer(&row["source_in"]), integer(&row["source_out"])),
            (l as i64, r as i64)
        );
    }
    Timeline::load(path).unwrap()
}

#[test]
fn native_one_frame_ripple_slip_slide_at_24_60_120_with_exact_pcm_and_roundtrip() {
    let tools =
        MediaTools::discover().expect("FFmpeg/FFprobe are required for native V1 acceptance");
    for fps in [24, 60, 120] {
        let tmp = tempfile::tempdir().unwrap();
        let location = tmp.path();
        let mut cut = Timeline::default();
        cut.base.width = WIDTH;
        cut.base.height = HEIGHT;
        cut.base.fps = fps;
        let media =
            ["Quartz", "Jade", "Cobalt", "Coral"].map(|s| location.join(format!("{s}.mp4")));
        for (i, file) in media.iter().enumerate() {
            make_source(
                &tools,
                fps,
                i,
                file,
                &location.join(format!("{i}-source.wav")),
            );
            check_clock(&tools, file, fps, SRC_MS * fps as usize / 1000, SRC_MS * 48);
            let p = tools.probe(file).unwrap();
            assert!(p.has_audio);
            cut.append_video(p).unwrap();
            cut.trim_video(i, SOURCE_MS[i].0 as u64, SOURCE_MS[i].1 as u64)
                .unwrap();
        }
        let source_bytes = media.each_ref().map(|p| fs::read(p).unwrap());
        let src_pcm = media.each_ref().map(|p| pcm(&tools, p));
        let guide_path = location.join("Independent guide.wav");
        let num_guide = GUIDE_MS * 48;
        let guide = write_pcm(&guide_path, (0..num_guide).map(synth_guide), num_guide);
        let guide_bytes = fs::read(&guide_path).unwrap();
        cut.audio.push(AudioClip {
            id: 5,
            path: guide_path,
            source_duration_ms: GUIDE_MS as u64,
            in_ms: 0,
            out_ms: GUIDE_MS as u64,
            start_ms: 0,
            gain: GUIDE_GAIN,
            track: 0,
        });
        cut.validate().unwrap();
        let old_project = location.join("Legacy.kadrs");
        cut.save(&old_project).unwrap();
        let old: Value = serde_json::from_slice(&fs::read(&old_project).unwrap()).unwrap();
        assert!(integer(&old["version"]) < 18);
        assert!(old["timeline"]["native_v1"].is_null());
        let legacy = Timeline::load(&old_project).unwrap();
        assert_eq!(cut, legacy);
        assert!(plan(&legacy, 2, Operation::Slip, 0, false)
            .unwrap()
            .is_none());
        assert!(plan(&legacy, 2, Operation::Slip, 1, false).is_err());
        assert!(plan_native(&legacy, 2, Operation::Slip, 0, false)
            .unwrap()
            .is_none());
        let plain = location.join("legacy-original.mp4");
        let plain_again = location.join("legacy-reopened.mp4");
        render(&tools, &cut, &plain);
        render(&tools, &legacy, &plain_again);
        // H264/AAC/container bytes, not just model equality or perceptual proxy.
        assert!(
            fs::read(&plain).unwrap() == fs::read(&plain_again).unwrap(),
            "unchanged legacy bytes at {fps} fps"
        );
        let baseline = baseline_frames(fps);
        assert_audiovisual(&tools, &plain, fps, baseline, &src_pcm, &guide);

        for (op, label) in [
            (Operation::RippleHead, "head"),
            (Operation::RippleTail, "tail"),
            (Operation::Slip, "slip"),
            (Operation::Slide, "slide"),
        ] {
            let expected = independent_ranges(baseline, op, 1);
            let tentative = plan_native(&legacy, 2, op, 1, false)
                .unwrap()
                .unwrap()
                .timeline;
            assert_eq!(tentative.audio, legacy.audio);
            assert_eq!(legacy, cut);
            let after = save_native(
                &tentative,
                &location.join(format!("{label}.kadrs")),
                fps,
                expected,
            );
            assert_eq!(after, tentative);
            let movie = location.join(format!("{label}.mp4"));
            render(&tools, &after, &movie);
            assert_audiovisual(&tools, &movie, fps, expected, &src_pcm, &guide);

            let mut wrong = ExportSettings::from_timeline(&after);
            wrong.fps = if fps == 120 { 60 } else { 120 };
            let invalid = location.join(format!("{label}-wrong-fps.mp4"));
            assert!(render_with_settings(&tools, &after, &invalid, &wrong, |_| {}).is_err());
            assert!(!invalid.exists(), "frame-rate refusal published an output");
        }

        // Repeated signed cycles start from independent known frame ranges.
        // Leave an odd positive remainder so a drifting ms approximation
        // cannot hide merely because forward/inverse rounding cancels.
        let mut walk = legacy.clone();
        let mut net = 0_i64;
        for delta in [
            1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1, 1, 1, -1, 1, 1,
        ] {
            net += delta;
            walk = plan_native(&walk, 2, Operation::Slide, delta, false)
                .unwrap()
                .unwrap()
                .timeline;
            if net == 7 {
                walk = save_native(
                    &walk,
                    &location.join("cycle-mid.kadrs"),
                    fps,
                    independent_ranges(baseline, Operation::Slide, net as usize),
                );
            }
        }
        assert_eq!(net, 3);
        assert_eq!(walk.audio, legacy.audio);
        let expected = independent_ranges(baseline, Operation::Slide, net as usize);
        let mov = location.join("signed-cycle.mp4");
        render(&tools, &walk, &mov);
        assert_audiovisual(&tools, &mov, fps, expected, &src_pcm, &guide);
        for (i, file) in media.iter().enumerate() {
            assert_eq!(fs::read(file).unwrap(), source_bytes[i]);
        }
        assert_eq!(fs::read(&legacy.audio[0].path).unwrap(), guide_bytes);
        assert_eq!(Timeline::load(&old_project).unwrap(), legacy);
    }
}
