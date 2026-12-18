//! Independent, audible A/V proof through production FFmpeg. Program audio
//! is checked in decoded 48 kHz samples, not inferred from render settings or
//! container frame counts alone. A native 120 Hz visual ID proves no collapse.

use kadrs::{
    compose::render_with_settings,
    export_settings::ExportSettings,
    impact::ImpactPulse,
    media::MediaTools,
    timeline::{AudioClip, Timeline},
};
use serde_json::Value;
use std::{
    f64::consts::TAU,
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::tempdir;

const RATE: usize = 48_000;
const VIDEO_FPS: usize = 120;
const SAMPLES: usize = 60_000; // 1.25s; exact at 24, 60 and 120 fps.
const SOURCE_FRAMES: usize = SAMPLES * VIDEO_FPS / RATE;
const SIZE: (usize, usize) = (128, 72);
const BED_START: usize = 8_160; // 170ms, intentionally not frame-aligned.
const PRIMARY_HZ: [f64; 2] = [531.0, 917.0];
const BED_HZ: [f64; 2] = [1211.0, 1559.0];
const START: usize = 16_000;
const PEAK: usize = 24_000;
const HOLD_END: usize = 28_000;
const END: usize = 36_000;
const DEPTH: f64 = 0.56; // intensity 0.8 times duck 0.7.
const ODD_SAMPLE: usize = 43_600; // native 120 frame 109, not a 24/60-frame edge.

type Stereo = [f64; 2];

fn run(cmd: &mut Command) -> Output {
    let output = cmd
        .output()
        .unwrap_or_else(|e| panic!("start {cmd:?}: {e}"));
    assert!(
        output.status.success(),
        "{cmd:?}: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut cmd = Command::new(tools.ffmpeg());
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
    cmd
}

fn probe(tools: &MediaTools, path: &Path, args: &[&str]) -> Value {
    let candidate = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let mut cmd = if candidate.is_file() {
        Command::new(candidate)
    } else {
        Command::new("ffprobe")
    };
    let output = run(cmd
        .args(["-v", "error"])
        .args(args)
        .args(["-of", "json"])
        .arg(path));
    serde_json::from_slice(&output.stdout).unwrap()
}

fn num(v: &Value) -> f64 {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or_else(|| panic!("expected numeric ffprobe field, got {v}"))
}

fn oscillator(freq: f64, sample: usize) -> f64 {
    (TAU * freq * sample as f64 / RATE as f64).sin()
}

fn wave(path: &Path, samples: usize, frequencies: [f64; 2], amplitude: f64) {
    // Standard little-endian 16-bit stereo PCM. This avoids shell-generated
    // alignment assumptions and provides a known phase to check AAC priming.
    let bytes = (samples * 4) as u32;
    let mut data = b"RIFF".to_vec();
    data.extend((36 + bytes).to_le_bytes());
    data.extend(b"WAVEfmt ");
    data.extend(16u32.to_le_bytes());
    data.extend(1u16.to_le_bytes());
    data.extend(2u16.to_le_bytes());
    data.extend((RATE as u32).to_le_bytes());
    data.extend((RATE as u32 * 4).to_le_bytes());
    data.extend(4u16.to_le_bytes());
    data.extend(16u16.to_le_bytes());
    data.extend(b"data");
    data.extend(bytes.to_le_bytes());
    for i in 0..samples {
        for freq in frequencies {
            let code = (i16::MAX as f64 * amplitude * oscillator(freq, i)).round() as i16;
            data.extend(code.to_le_bytes());
        }
    }
    fs::write(path, data).unwrap();
}

fn fixture(tools: &MediaTools, media: &Path, primary: &Path, bed: &Path) {
    wave(primary, SAMPLES, PRIMARY_HZ, 0.18);
    wave(bed, SAMPLES - BED_START, BED_HZ, 0.07);
    let mut child = ffmpeg(tools)
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            "128x72",
            "-framerate",
            "120",
            "-i",
            "pipe:0",
            "-i",
        ])
        .arg(primary)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "12",
            "-bf",
            "0",
            "-threads:v",
            "2",
            "-video_track_timescale",
            "120000",
            "-c:a",
            "alac",
        ])
        .arg(media)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let (w, h) = SIZE;
    let mut data = vec![128u8; w * h * 3 / 2];
    let write = (|| {
        for id in 0..SOURCE_FRAMES {
            data[..w * h].fill(57);
            for y in 4..20 {
                let row = &mut data[y * w..(y + 1) * w];
                for b in 0..8 {
                    let one = (id & (1 << b)) != 0;
                    let level = |on| if on { 207 } else { 31 };
                    row[8 * b..8 * b + 8].fill(level(one));
                    row[64 + 8 * b..72 + 8 * b].fill(level(!one));
                }
            }
            input.write_all(&data)?;
        }
        Ok::<(), std::io::Error>(())
    })();
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(
        write.is_ok() && output.status.success(),
        "write fixture {write:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn render(tools: &MediaTools, timeline: &Timeline, path: &Path, size: (usize, usize), fps: usize) {
    let settings = ExportSettings {
        width: size.0 as u32,
        height: size.1 as u32,
        fps: fps as u32,
        audio_kbps: 320,
        ..ExportSettings::from_timeline(timeline)
    };
    render_with_settings(tools, timeline, path, &settings, |_| {})
        .unwrap_or_else(|e| panic!("render {path:?}: {e:#}"));
}

fn assert_clock(tools: &MediaTools, path: &Path, size: (usize, usize), fps: usize) {
    let streams = probe(tools, path, &[
        "-show_streams", "-show_entries",
        "stream=codec_name,width,height,r_frame_rate,nb_frames,duration,sample_rate,channels,start_time",
    ]);
    let v = &streams["streams"][0];
    let a = &streams["streams"][1];
    let frames = SAMPLES * fps / RATE;
    assert_eq!(v["codec_name"], "h264");
    assert_eq!(v["width"], size.0 as u64);
    assert_eq!(v["height"], size.1 as u64);
    assert_eq!(v["r_frame_rate"], format!("{fps}/1"));
    assert_eq!(num(&v["nb_frames"]) as usize, frames);
    assert_eq!(a["codec_name"], "aac");
    assert_eq!(num(&a["sample_rate"]), RATE as f64);
    assert_eq!(a["channels"], 2);
    assert_eq!(num(&a["start_time"]), 0.0);
    for stream in [v, a] {
        assert!(
            (num(&stream["duration"]) - 1.25).abs() < 0.000002,
            "{path:?}: {stream}"
        );
    }
    let frames_info = probe(
        tools,
        path,
        &[
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_entries",
            "frame=best_effort_timestamp_time",
        ],
    );
    let pts = frames_info["frames"].as_array().unwrap();
    assert_eq!(pts.len(), frames);
    for (n, frame) in pts.iter().enumerate() {
        let t = num(&frame["best_effort_timestamp_time"]);
        assert!(
            (t - n as f64 / fps as f64).abs() < 0.000002,
            "{fps} fps frame {n}: PTS {t}"
        );
    }
}

fn pcm(tools: &MediaTools, path: &Path) -> Vec<Stereo> {
    let audio = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ]));
    assert_eq!(audio.stdout.len() % 8, 0);
    let frames = audio.stdout.len() / 8;
    // The container trims priming before playback; the last decoded AAC frame
    // may include padded tail, but 60000 actual samples must exist.
    assert!(
        (SAMPLES..SAMPLES + 1024).contains(&frames),
        "{path:?}: {frames} decoded PCM samples"
    );
    audio.stdout[..SAMPLES * 8]
        .chunks_exact(8)
        .map(|pair| {
            [
                f32::from_le_bytes(pair[..4].try_into().unwrap()) as f64,
                f32::from_le_bytes(pair[4..].try_into().unwrap()) as f64,
            ]
        })
        .collect()
}

fn assert_priming(tools: &MediaTools, path: &Path, dry: &[Stereo]) {
    let json = probe(
        tools,
        path,
        &[
            "-select_streams",
            "a:0",
            "-show_packets",
            "-read_intervals",
            "%+#3",
        ],
    );
    let packets = json["packets"].as_array().unwrap();
    let packet = &packets[0];
    assert_eq!(
        num(&packet["pts"]),
        -1024.0,
        "negative encoder priming packet"
    );
    assert!(
        packet["side_data_list"]
            .as_array()
            .unwrap()
            .iter()
            .any(|side| {
                side["side_data_type"] == "Skip Samples" && side["skip_samples"] == 1024
            }),
        "{path:?}: first AAC packet missing discard metadata: {packet}"
    );

    // An audio export shifted by one AAC frame can carry seemingly correct
    // packet tags. Correlate actual dry PCM against authored stereo wave phase.
    let window = 3_900..7_200;
    let reference: Vec<_> = window
        .clone()
        .map(|n| {
            [
                0.18 * oscillator(PRIMARY_HZ[0], n),
                0.18 * oscillator(PRIMARY_HZ[1], n),
            ]
        })
        .collect();
    let norm = reference
        .iter()
        .map(|p| p[0] * p[0] + p[1] * p[1])
        .sum::<f64>();
    let (lag, score) = (-1_100i32..=1_100)
        .map(|lag| {
            let mut cross = 0.0;
            let mut power = 0.0;
            let first = (window.start as i32 + lag) as usize;
            for (p, r) in dry[first..first + reference.len()].iter().zip(&reference) {
                for c in 0..2 {
                    cross += p[c] * r[c];
                    power += p[c] * p[c];
                }
            }
            (lag, cross / (power * norm).sqrt())
        })
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .unwrap();
    assert!(
        lag.abs() <= 2 && score > 0.98,
        "AAC priming/PCM phase: lag {lag}, correlation {score:.5}"
    );
    eprintln!("AAC first PTS −1024/skips 1024, decoded dry phase lag {lag} samples; r={score:.6}");
}

fn clip_weight(sample: usize) -> f64 {
    match sample {
        s if s <= START || s >= END => 0.0,
        s if s < PEAK => (s - START) as f64 / (PEAK - START) as f64,
        s if s <= HOLD_END => 1.0,
        s => (END - s) as f64 / (END - HOLD_END) as f64,
    }
}

fn rms_ratio(dry: &[Stereo], active: &[Stereo], center: usize, channel: usize) -> (f64, f64) {
    let mut energy = [0.0; 3];
    for n in center - 240..center + 240 {
        let p = dry[n][channel];
        let q = active[n][channel];
        energy[0] += p * p;
        energy[1] += q * q;
        energy[2] += (p * (1.0 - DEPTH * clip_weight(n))).powi(2);
    }
    assert!(energy[0] > 0.1);
    (
        (energy[1] / energy[0]).sqrt(),
        (energy[2] / energy[0]).sqrt(),
    )
}

fn tone_amplitude(pcm: &[Stereo], ch: usize, hz: f64, offset: usize, clock_offset: usize) -> f64 {
    let window = &pcm[offset..offset + 2_880];
    let mut bins = [0.0; 2];
    for (i, p) in window.iter().enumerate() {
        let phase = TAU * hz * (offset + i - clock_offset) as f64 / RATE as f64;
        bins[0] += p[ch] * phase.sin();
        bins[1] += p[ch] * phase.cos();
    }
    2.0 * bins[0].hypot(bins[1]) / window.len() as f64
}

fn check_sound(dry: &[Stereo], active: &[Stereo], fps: usize) {
    for center in [
        9_600, 15_100, START, 18_000, 20_000, 22_900, PEAK, 25_800, 27_850, 28_800, 32_000, 34_500,
        END, 37_100, ODD_SAMPLE, 52_000,
    ] {
        for ch in 0..2 {
            let (measured, expected) = rms_ratio(dry, active, center, ch);
            assert!(
                (measured - expected).abs() < 0.045,
                "{fps} fps ch{ch} sample {center}: gain {measured:.4}, expected {expected:.4}"
            );
        }
    }
    for ch in 0..2 {
        // Both independently positioned sound sources are present in each stereo
        // channel and are attenuated by the same amount after the master mix.
        for (freq, start) in [(PRIMARY_HZ[ch], 0), (BED_HZ[ch], BED_START)] {
            let orig = tone_amplitude(dry, ch, freq, 24_500, start);
            let duck = tone_amplitude(active, ch, freq, 24_500, start);
            assert!(
                orig > 0.042 && (duck / orig - (1.0 - DEPTH)).abs() < 0.055,
                "post-mix duck fps{fps} ch{ch} {freq}Hz: dry {orig:.4}, duck {duck:.4}"
            );
        }
        let edge = 1.0 - DEPTH / 2.0;
        let attack = (19_000..=21_000)
            .step_by(48)
            .find(|&n| rms_ratio(dry, active, n, ch).0 <= edge);
        let release = (31_000..=33_000)
            .step_by(48)
            .find(|&n| rms_ratio(dry, active, n, ch).0 >= edge);
        assert!(
            attack.is_some_and(|s| s.abs_diff(20_000) <= 360),
            "fps{fps} ch{ch} attack half depth: {attack:?}"
        );
        assert!(
            release.is_some_and(|s| s.abs_diff(32_000) <= 360),
            "fps{fps} ch{ch} release half depth: {release:?}"
        );
        eprintln!("{fps} fps ch{ch} measured half-duck crossings: attack {} and release {}; model 20000/32000 samples", attack.unwrap(),release.unwrap());
    }
}

struct Visual {
    luma: Vec<f64>,
    ids: Vec<(usize, usize)>,
}

fn read_video(tools: &MediaTools, path: &Path, size: (usize, usize), fps: usize) -> Visual {
    let data = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "gray",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))
    .stdout;
    let (w, h) = size;
    assert_eq!(data.len(), w * h * SAMPLES * fps / RATE);
    let mut luma = Vec::new();
    let mut ids = Vec::new();
    for frame in data.chunks_exact(w * h) {
        let mut sum = 0u32;
        let mut count = 0u32;
        for y in h / 2..h * 3 / 4 {
            for x in w / 3..w * 2 / 3 {
                sum += u32::from(frame[y * w + x]);
                count += 1;
            }
        }
        luma.push(f64::from(sum) / f64::from(count));
        let code = |offset: usize| {
            (0..8)
                .filter(|b| frame[(h / 8) * w + (8 * b + 4 + offset) * w / SIZE.0] > 130)
                .fold(0, |bits, b| bits | (1 << b))
        };
        ids.push((code(0), code(64)));
    }
    Visual { luma, ids }
}

fn check_picture_sound(
    dry: &Visual,
    active: &Visual,
    dry_audio: &[Stereo],
    active_audio: &[Stereo],
    fps: usize,
) {
    let delta: Vec<_> = active
        .luma
        .iter()
        .zip(&dry.luma)
        .map(|(a, b)| a - b)
        .collect();
    let peak = delta[PEAK * fps / RATE];
    assert!(
        (26.0..70.0).contains(&peak),
        "{fps}fps: no primary visible flash at aligned peak: {peak}"
    );
    for (frame, &amount) in delta.iter().enumerate() {
        let sample = frame * RATE / fps;
        if sample == ODD_SAMPLE {
            assert!(
                amount > 26.0,
                "{fps}fps: early narrow sample event missing from its only native frame"
            );
        } else if (START..=END).contains(&sample) {
            let expected = clip_weight(sample);
            let pcm_depth = (1.0 - rms_ratio(dry_audio, active_audio, sample, 0).0) / DEPTH;
            assert!((amount/peak-expected).abs()<0.16 && (amount/peak-pcm_depth).abs()<0.17,
                "{fps}fps frame {frame} sample {sample}: flash {:.4}, audible duck {:.4}, target {expected:.4}", amount/peak,pcm_depth);
        } else {
            assert!(
                amount.abs() < 2.5,
                "{fps}fps frame {frame} sample {sample}: unexpected flash {amount}"
            );
        }
    }
    if fps == 120 {
        let expected: Vec<_> = (0..SOURCE_FRAMES).map(|id| (id, id ^ 255)).collect();
        assert_eq!(dry.ids, expected, "native dry visual IDs");
        assert_eq!(
            active.ids, expected,
            "native active visual IDs must never collapse"
        );
    }
    eprintln!("{fps}fps primary flash {:.2} luma codes at native sample {PEAK}; sample-limited narrow probe {}",peak,
        if fps==120 { "visible on native frame 109 only" } else { "falls between output frames" });
}

#[test]
fn impact_preserves_frame_clock_and_ducks_entire_stereo_mix_at_authored_samples() {
    let tools = MediaTools::discover().expect("FFmpeg/ffprobe with x264, ALAC and AAC");
    let dir = tempdir().unwrap();
    let master = dir.path().join("native visual ids plus primary tones.mp4");
    let primary = dir.path().join("primary 48k stereo.wav");
    let bed = dir.path().join("independent 48k stereo.wav");
    fixture(&tools, &master, &primary, &bed);
    let mut cut = Timeline::default();
    cut.base.width = SIZE.0 as u32;
    cut.base.height = SIZE.1 as u32;
    cut.base.fps = 120;
    cut.append_video(tools.probe(&master).unwrap()).unwrap();
    let (path, source_duration_ms) = tools.probe_audio(&bed).unwrap();
    let id = cut.fresh_id().unwrap();
    cut.audio.push(AudioClip {
        id,
        path,
        source_duration_ms,
        in_ms: 0,
        out_ms: 1_080,
        start_ms: 170,
        gain: 1.0,
        track: 0,
    });
    assert_eq!(cut.duration_ms(), 1_250);
    cut.validate().unwrap();
    let mut pulsed = cut.clone();
    pulsed
        .set_impact_pulses(vec![
            ImpactPulse {
                id: 100,
                peak_sample: PEAK as u64,
                attack_samples: 8_000,
                hold_samples: 4_000,
                decay_samples: 8_000,
                intensity: 0.8,
                flash: 0.90,
                duck: 0.70,
            },
            ImpactPulse {
                id: 101,
                peak_sample: ODD_SAMPLE as u64,
                attack_samples: 96,
                hold_samples: 48,
                decay_samples: 92,
                intensity: 1.0,
                flash: 0.85,
                duck: 0.0,
            },
        ])
        .unwrap();
    assert_eq!(pulsed.duration_ms(), cut.duration_ms());
    let saved = pulsed.clone();
    let mut previous_pcm: Option<(Vec<Stereo>, Vec<Stereo>)> = None;
    for fps in [24, 60, 120] {
        let dry = dir.path().join(format!("dry {fps}.mp4"));
        let active = dir.path().join(format!("pulse {fps}.mp4"));
        render(&tools, &cut, &dry, SIZE, fps);
        render(&tools, &pulsed, &active, SIZE, fps);
        for path in [&dry, &active] {
            assert_clock(&tools, path, SIZE, fps);
        }
        let dry_audio = pcm(&tools, &dry);
        let active_audio = pcm(&tools, &active);
        if let Some((previous_dry, previous_active)) = &previous_pcm {
            assert!(
                dry_audio == *previous_dry,
                "changing export FPS altered dry PCM"
            );
            assert!(
                active_audio == *previous_active,
                "impact duck was not independent of video FPS"
            );
        } else {
            assert_priming(&tools, &dry, &dry_audio);
        }
        check_sound(&dry_audio, &active_audio, fps);
        let dx = read_video(&tools, &dry, SIZE, fps);
        let ax = read_video(&tools, &active, SIZE, fps);
        check_picture_sound(&dx, &ax, &dry_audio, &active_audio, fps);
        if fps == 120 {
            let small = (64, 36);
            let p = dir.path().join("smaller same cadence.mp4");
            render(&tools, &pulsed, &p, small, fps);
            assert_clock(&tools, &p, small, fps);
            assert!(
                pcm(&tools, &p) == active_audio,
                "output geometry changed activated PCM"
            );
            let small_visual = read_video(&tools, &p, small, fps);
            assert_eq!(
                small_visual.ids, ax.ids,
                "smaller output changed which native frames were visible"
            );
            assert!(
                small_visual
                    .luma
                    .iter()
                    .zip(&ax.luma)
                    .all(|(a, b)| (a - b).abs() < 3.0),
                "output geometry changed flash timing/strength"
            );
        }
        previous_pcm = Some((dry_audio, active_audio));
    }
    assert_eq!(
        pulsed, saved,
        "render mutated authored event times/settings"
    );
}
