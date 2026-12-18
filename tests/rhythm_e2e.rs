//! Real local-file rhythm proof with an original stereo synth score. The
//! metronomic ground truth comes from its score, not the analyzer output.

use std::{
    f64::consts::TAU,
    fs,
    path::Path,
    process::{Command, Output},
};

pub const BPM: f64 = 96.0;
pub const FIRST_BEAT_MS: u64 = 420;
pub const BEAT_STEP_MS: u64 = 625;
pub const STRAY_OFFBEATS_MS: [u64; 4] = [3_107, 6_889, 10_151, 12_475];
pub const SONG_MS: u64 = 15_800;
pub const AMBIENCE_MS: u64 = 7_000;
const CLIP_IN_MS: u64 = 713;
const CLIP_OUT_MS: u64 = 12_940;
const CLIP_START_MS: u64 = 273;
const SELECTION_START_MS: u64 = 157;
const SELECTION_LEN_MS: u64 = 11_800;

fn pitch(note: i32) -> f64 {
    440.0 * 2.0f64.powf((note - 69) as f64 / 12.0)
}

fn percussion_noise(index: usize, seed: u32) -> f64 {
    let n = (index as u32).wrapping_mul(0x9e3779b9).wrapping_add(seed);
    let mut x = n ^ (n >> 15);
    x = x.wrapping_mul(0x85ebca6b);
    x ^= x >> 13;
    f64::from(x) / f64::from(u32::MAX) * 2.0 - 1.0
}

fn voice(
    buffer: &mut [[f64; 2]],
    rate: u32,
    at: f64,
    duration: f64,
    pan: f64,
    mut run: impl FnMut(usize, f64) -> f64,
) {
    let from = (at * f64::from(rate)).round() as usize;
    let to = (from + (duration * f64::from(rate)).round() as usize).min(buffer.len());
    let left = ((1.0 - pan) / 2.0).sqrt();
    let right = ((1.0 + pan) / 2.0).sqrt();
    for (i, p) in buffer[from..to].iter_mut().enumerate() {
        let v = run(i, i as f64 / f64::from(rate));
        p[0] += v * left;
        p[1] += v * right;
    }
}

fn save_wav(path: &Path, rate: u32, samples: &[[f64; 2]], headroom: f64) {
    let bytes = (samples.len() * 4) as u32;
    let mut data = b"RIFF".to_vec();
    data.extend((36 + bytes).to_le_bytes());
    data.extend(b"WAVEfmt ");
    data.extend(16u32.to_le_bytes());
    data.extend(1u16.to_le_bytes());
    data.extend(2u16.to_le_bytes());
    data.extend(rate.to_le_bytes());
    data.extend((rate * 4).to_le_bytes());
    data.extend(4u16.to_le_bytes());
    data.extend(16u16.to_le_bytes());
    data.extend(b"data");
    data.extend(bytes.to_le_bytes());
    let peak = samples
        .iter()
        .flatten()
        .map(|x| x.abs())
        .fold(0.0f64, f64::max);
    let scale = headroom / peak.max(0.01);
    for (i, frame) in samples.iter().enumerate() {
        let tail = ((samples.len() - i - 1) as f64 / (0.30 * f64::from(rate))).min(1.0);
        for x in frame {
            let pcm = (x * scale * tail * f64::from(i16::MAX)).round() as i16;
            data.extend(pcm.to_le_bytes());
        }
    }
    fs::write(path, data).unwrap();
}

pub fn score_ms() -> Vec<u64> {
    (0..24).map(|i| FIRST_BEAT_MS + i * BEAT_STEP_MS).collect()
}

pub fn song(path: &Path, rate: u32) {
    let mut stereo = vec![[0.0; 2]; (u64::from(rate) * SONG_MS / 1000) as usize];
    let bass = [30, 26, 33, 28, 30, 26];
    let melody = [
        69, 73, 76, 73, 66, 69, 71, 69, 64, 69, 73, 76, 68, 71, 76, 71, 69, 73, 76, 78, 66, 69, 71,
        73,
    ];
    for (beat, time) in score_ms().into_iter().enumerate() {
        let sec = time as f64 / 1000.0;
        // A kick transient and a decay-pitched low resonator mark every beat.
        let kick_velocity = [0.83, 0.68, 0.73, 0.68][beat % 4];
        voice(&mut stereo, rate, sec, 0.29, 0.0, |i, t| {
            let attack = (t / 0.0020).min(1.0);
            let phase = TAU * (55.0 * t + 3.1 * (1.0 - (-t / 0.016).exp()));
            let click = (TAU * 255.0 * t).sin() * 0.21 * (-94.0 * t).exp()
                + percussion_noise(i, 0x174bc) * 0.15 * (-130.0 * t).exp();
            kick_velocity * attack * (phase.sin() * (-23.0 * t).exp() + click)
        });
        // Snare on two/four, and a quiet, panned half-beat hi-hat.
        if beat % 4 % 2 == 1 {
            voice(&mut stereo, rate, sec + 0.006, 0.22, 0.21, |i, t| {
                let crack = percussion_noise(i, 0x3371b) * (-26.0 * t).exp();
                0.149
                    * (t / 0.003).min(1.0)
                    * (crack + 0.61 * (TAU * 172.0 * t).sin() * (-38.0 * t).exp())
            });
        }
        let pan = if beat % 2 == 0 { -0.63 } else { 0.57 };
        voice(&mut stereo, rate, sec + 0.3125, 0.072, pan, |i, t| {
            let thin = percussion_noise(i, 0xb0a55)
                - 0.68 * percussion_noise(i.saturating_sub(1), 0xb0a55);
            0.040 * thin * (-69.0 * t).exp() * (t / 0.002).min(1.0)
        });
        let root = pitch(bass[beat / 4] + 12);
        voice(&mut stereo, rate, sec + 0.023, 0.48, -0.17, |_, t| {
            let envelope =
                (t / 0.037).min(1.0) * ((-2.5 * t).exp()) * ((0.48 - t) / 0.11).clamp(0.0, 1.0);
            0.14 * envelope
                * ((TAU * root * t).sin()
                    + 0.27 * (TAU * root * 2.0 * t).sin()
                    + 0.11 * (TAU * root * 3.0 * t).sin())
        });
        let hz = pitch(melody[beat]);
        for (lag, pan, gain) in [(0.136, -0.36, 0.091), (0.449, 0.61, 0.038)] {
            voice(&mut stereo, rate, sec + lag, 0.48, pan, |_, t| {
                let env =
                    (t / 0.024).min(1.0) * (-4.3 * t).exp() * ((0.48 - t) / 0.07).clamp(0.0, 1.0);
                let tone = (TAU * hz * t + 0.22 * (TAU * hz * 2.0 * t).sin()).sin();
                gain * env * (tone + 0.24 * (TAU * hz * 2.003 * t).sin())
            });
        }
        if beat % 4 == 0 {
            for (note, pan) in [
                (bass[beat / 4] + 36, -0.62),
                (bass[beat / 4] + 43, 0.58),
                (bass[beat / 4] + 48, 0.05),
            ] {
                let hz = pitch(note);
                voice(&mut stereo, rate, sec + 0.055, 2.38, pan, |_, t| {
                    let env = (t / 0.19).min(1.0) * ((2.38 - t) / 0.25).clamp(0.0, 1.0);
                    0.040 * env * ((TAU * hz * t).sin() + 0.36 * (TAU * hz * 1.004 * t).sin())
                });
            }
        }
    }
    for (i, at) in STRAY_OFFBEATS_MS.into_iter().enumerate() {
        let pan = if i % 2 == 0 { -0.77 } else { 0.76 };
        voice(&mut stereo, rate, at as f64 / 1000.0, 0.11, pan, |j, t| {
            0.10 * (t / 0.002).min(1.0)
                * (-43.0 * t).exp()
                * (percussion_noise(j, 0xb21ec) + 0.42 * (TAU * 371.0 * t).sin())
        });
    }
    save_wav(path, rate, &stereo, 0.86);
}

pub fn ambience(path: &Path, rate: u32) {
    // Audible sustained, non-repeating texture, no metronomic transients.
    let mut stereo = vec![[0.0; 2]; (u64::from(rate) * AMBIENCE_MS / 1000) as usize];
    for (i, frame) in stereo.iter_mut().enumerate() {
        let t = i as f64 / f64::from(rate);
        let fade_in = (t / 1.2).clamp(0.0, 1.0);
        let fade_out = ((7.0 - t) / 1.6).clamp(0.0, 1.0);
        let level = 0.23 * fade_in * fade_in * fade_out * fade_out;
        let low = (TAU * (55.0 * t + 0.13 * t * t)).sin();
        frame[0] = level
            * (low * 0.42
                + (TAU * (110.3 * t + 0.21 * t * t)).sin() * 0.37
                + (TAU * (164.6 * t + 0.061 * t * t)).sin() * 0.1);
        frame[1] = level
            * (low * 0.42
                + (TAU * (110.8 * t - 0.081 * t * t)).sin() * 0.32
                + (TAU * (165.3 * t - 0.032 * t * t)).sin() * 0.13);
    }
    save_wav(path, rate, &stereo, 0.37);
}

fn run(cmd: &mut Command) -> Output {
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("start {cmd:?}: {e}"));
    assert!(
        out.status.success(),
        "{cmd:?}: {}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

use kadrs::{
    compose::render_with_settings,
    export_settings::ExportSettings,
    media::MediaTools,
    rhythm::{analyze_rhythm, BeatMarker},
    rhythm_decode::decode_rhythm_audio,
    timeline::{AudioClip, Timeline},
};
use serde_json::Value;
use std::sync::atomic::AtomicBool;
use tempfile::tempdir;

fn stereo_rms(frames: &[[f32; 2]]) -> (f64, f64) {
    let (power, side) = frames.iter().fold((0.0, 0.0), |(sum, side), s| {
        let l = f64::from(s[0]);
        let r = f64::from(s[1]);
        (sum + l * l + r * r, side + (l - r).powi(2))
    });
    let count = frames.len() as f64;
    ((power / (2.0 * count)).sqrt(), (side / count).sqrt())
}

fn add_music(
    timeline: &mut Timeline,
    tools: &MediaTools,
    media: &Path,
    track: u8,
    gain: f32,
) -> u64 {
    let (path, source_duration_ms) = tools.probe_audio(media).unwrap();
    assert_eq!(source_duration_ms, SONG_MS);
    let id = timeline.fresh_id().unwrap();
    timeline.audio.push(AudioClip {
        id,
        path,
        source_duration_ms,
        in_ms: CLIP_IN_MS,
        out_ms: CLIP_OUT_MS,
        start_ms: CLIP_START_MS,
        gain,
        track,
    });
    id
}

fn assert_export_kind(tools: &MediaTools, path: &Path) {
    let sibling = tools
        .ffmpeg()
        .with_file_name(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    let mut ffprobe = if sibling.is_file() {
        Command::new(sibling)
    } else {
        Command::new("ffprobe")
    };
    let raw = run(ffprobe
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_entries",
            "stream=codec_name,width,height,nb_frames,duration,r_frame_rate,sample_rate,channels",
            "-of",
            "json",
        ])
        .arg(path));
    let p: Value = serde_json::from_slice(&raw.stdout).unwrap();
    let v = &p["streams"][0];
    let a = &p["streams"][1];
    let eqnum = |v: &Value, wanted: f64| {
        let n = v
            .as_f64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            .unwrap();
        assert!((n - wanted).abs() < 0.000002, "expected {wanted}, got {n}");
    };
    assert_eq!(v["codec_name"], "h264");
    assert_eq!(v["width"], 160);
    assert_eq!(v["height"], 90);
    assert_eq!(v["r_frame_rate"], "24/1");
    assert_eq!(a["codec_name"], "aac");
    assert_eq!(a["channels"], 2);
    eqnum(&v["nb_frames"], 300.0);
    eqnum(&v["duration"], 12.5);
    eqnum(&a["duration"], 12.5);
    eqnum(&a["sample_rate"], 48_000.0);
}

#[test]
fn local_stereo_music_maps_tentative_guides_and_acceptance_is_export_inert() {
    let tools = MediaTools::discover().expect("FFmpeg/ffprobe with h264/AAC");
    let dir = tempdir().unwrap();
    let w441 = dir.path().join("night signal 44.1 kHz.wav");
    let w480 = dir.path().join("night signal 48 kHz.wav");
    let still = dir.path().join("steady ambient controls.wav");
    let video = dir.path().join("moving visual reference.mp4");
    song(&w441, 44_100);
    song(&w480, 48_000);
    ambience(&still, 48_000);
    run(Command::new(tools.ffmpeg())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x90:r=24:d=12.5",
            "-an",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "15",
            "-threads:v",
            "2",
        ])
        .arg(&video));

    let mut cut = Timeline::default();
    cut.base.width = 160;
    cut.base.height = 90;
    cut.base.fps = 24;
    cut.append_video(tools.probe(&video).unwrap()).unwrap();
    let id44 = add_music(&mut cut, &tools, &w441, 0, 0.68);
    // The alternate sample-rate encoding is a selectable local clip, but
    // remains muted in the comparator video rather than doubling the song.
    let id48 = add_music(&mut cut, &tools, &w480, 1, 0.0);
    assert_eq!(cut.duration_ms(), 12_500);
    cut.validate().unwrap();
    let authored = cut.clone();

    let source_start = CLIP_IN_MS + SELECTION_START_MS;
    let source_end = source_start + SELECTION_LEN_MS;
    let expected: Vec<_> = score_ms()
        .into_iter()
        .filter(|t| (source_start..source_end).contains(t))
        .map(|t| (t - CLIP_IN_MS + CLIP_START_MS) * 48)
        .collect();
    let ghost: Vec<_> = STRAY_OFFBEATS_MS
        .into_iter()
        .filter(|t| (source_start..source_end).contains(t))
        .map(|t| (t - CLIP_IN_MS + CLIP_START_MS) * 48)
        .collect();
    assert!(expected.len() >= 18 && ghost.len() == 4);
    let cancel = AtomicBool::new(false);
    let mut placements: Vec<Vec<u64>> = Vec::new();
    for (rate, id, path) in [(44_100, id44, &w441), (48_000, id48, &w480)] {
        let frames = decode_rhythm_audio(&tools, path, source_start, source_end, &cancel).unwrap();
        assert_eq!(frames.len(), (SELECTION_LEN_MS * 48) as usize);
        let (rms, side) = stereo_rms(&frames);
        assert!(
            rms > 0.045 && side > 0.003,
            "stereo decode became silent/mono: {rms:.4}/{side:.4}"
        );
        let analysis = analyze_rhythm(&frames, &cancel).unwrap();
        let grid = analysis.grid.unwrap_or_else(|| {
            panic!(
                "{rate}Hz: no guide on deliberately metronomic score, {} onsets",
                analysis.onsets.len()
            )
        });
        assert!(
            (grid.bpm - BPM).abs() < 1.25,
            "{rate}Hz: BPM estimate {}, expected {BPM}",
            grid.bpm
        );
        assert!((0.0..=1.0).contains(&grid.confidence));
        assert!(
            grid.beats.iter().all(|&n| n < SELECTION_LEN_MS * 48),
            "{rate}Hz guide leaked outside source selection"
        );
        let project_samples: Vec<_> = grid
            .beats
            .iter()
            .map(|&n| {
                let at = cut.map_rhythm_sample(id, SELECTION_START_MS, n).unwrap();
                assert_eq!(
                    at,
                    (CLIP_START_MS + SELECTION_START_MS) * 48 + n,
                    "mapping counted source trim twice or rounded samples"
                );
                at
            })
            .collect();
        assert!(project_samples.windows(2).all(|pair| pair[0] < pair[1]));
        let nearest_error =
            |n: u64, pool: &[u64]| pool.iter().map(|p| p.abs_diff(n)).min().unwrap_or(u64::MAX);
        let mut errors: Vec<_> = expected
            .iter()
            .map(|&n| nearest_error(n, &project_samples))
            .collect();
        errors.sort_unstable();
        let known_matches = errors.iter().filter(|&&e| e <= 2_400).count();
        let unknown = project_samples
            .iter()
            .filter(|&&n| nearest_error(n, &expected) > 2_400)
            .count();
        let stray_targets = ghost
            .iter()
            .filter(|&&n| nearest_error(n, &project_samples) <= 1_440)
            .count();
        eprintln!(
            "{rate} Hz local decode: {:.3} BPM, confidence {:.3}, known beat matches {known_matches}/{}, {} output beats (false {unknown}), median {:.2} ms, offbeat captures {stray_targets}; RMS {:.3}/{:.3}",
            grid.bpm,grid.confidence,expected.len(),project_samples.len(),errors[errors.len()/2] as f64/48.0,rms,side);
        assert!(known_matches*5>=expected.len()*4 && unknown<=2 && stray_targets==0,
            "{rate}Hz inferred guide misses known authored positions: {errors:?} / {project_samples:?}");
        placements.push(project_samples);
    }
    let unmatched = placements[0]
        .iter()
        .filter(|&&n| placements[1].iter().all(|m| m.abs_diff(n) > 960))
        .count();
    assert!(
        unmatched <= 1,
        "44.1k/48k placement diverged: {placements:?}"
    );
    assert!(cut
        .map_rhythm_sample(id44, 0, (CLIP_OUT_MS - CLIP_IN_MS) * 48)
        .is_err());
    assert!(cut
        .map_rhythm_sample(999_999, SELECTION_START_MS, 0)
        .is_err());
    let control = decode_rhythm_audio(&tools, &still, 219, 6_734, &cancel).unwrap();
    assert!(
        stereo_rms(&control).0 > 0.055,
        "control is audible, not an empty decode"
    );
    let control_analysis = analyze_rhythm(&control, &cancel).unwrap();
    assert!(
        control_analysis.grid.is_none(),
        "nonrhythmic ambient texture produced a confident guide: {:?}",
        control_analysis.grid
    );

    // Background analysis has not created a single persisted marker.
    assert_eq!(cut, authored);
    assert!(cut.beat_markers.is_empty());
    let before = dir.path().join("before accepting guides.mp4");
    let after = dir.path().join("after explicitly accepting guides.mp4");
    let settings = ExportSettings::from_timeline(&cut);
    render_with_settings(&tools, &cut, &before, &settings, |_| {}).unwrap();
    assert_export_kind(&tools, &before);
    let chosen: Vec<_> = placements[0]
        .iter()
        .copied()
        .enumerate()
        .map(|(i, sample)| BeatMarker {
            id: 100 + i as u64,
            sample,
        })
        .collect();
    cut.set_beat_markers(chosen.clone()).unwrap();
    let snap = (chosen[4].sample + 24) / 48;
    assert_eq!(cut.nearest_beat_ms(snap + 19, 25), Some(snap));
    assert_eq!(cut.nearest_beat_ms(snap + 19, 18), None);
    assert_eq!(cut.duration_ms(), authored.duration_ms());
    let project = dir.path().join("guide accepted.kadrs");
    cut.save(&project).unwrap();
    let reopened = Timeline::load(&project).unwrap();
    assert_eq!(reopened, cut);
    assert_eq!(reopened.beat_markers, chosen);
    assert_eq!(reopened.base, authored.base);
    assert_eq!(reopened.audio, authored.audio);
    render_with_settings(&tools, &reopened, &after, &settings, |_| {}).unwrap();
    let bytes = fs::read(&before).unwrap();
    assert!(
        bytes == fs::read(&after).unwrap(),
        "accepting timeline-only guides changed actual MP4"
    );
    eprintln!("Explicitly accepted {} guides and reopened them; before/after real 24fps H.264 + 48k stereo AAC were byte-identical ({} bytes).",chosen.len(),bytes.len());
}
