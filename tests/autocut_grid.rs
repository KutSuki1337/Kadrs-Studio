//! Real local audio and authored-marker tests for the AutoCut beat gate.
//! The fixture's source phase and rates are authored independently of the
//! Rhythm analyzer and are not read back from its predicted grid.

use anyhow::{ensure, Context, Result};
use kadrs::{
    autocut_grid::{
        analyze_audio_grid, confirm_project_markers, AutoCutGrid, MAX_AUTOCUT_BEATS,
        MIN_AUTOCUT_CONFIDENCE,
    },
    media::MediaTools,
    rhythm::BeatMarker,
    timeline::{AudioClip, Timeline, TrackKind},
};
use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    path::Path,
    process::Command,
    sync::atomic::AtomicBool,
};

const PROGRAM_RATE: u64 = 48_000;
const ORIGIN: u64 = 8_317;
const SOURCE_MS: u64 = 18_000;
const SOURCE_IN: u64 = 1_211;
const SOURCE_OUT: u64 = 16_350;
const START: u64 = 1_373;
const SELECT_START: u64 = 2_249;
const SELECT_END: u64 = 11_451;
const ID: u64 = 41;

#[derive(Clone, Copy)]
enum Signal {
    Rhythm(u64),
    Irregular,
    Silence,
}

fn render_signal(rate: u64, mode: Signal) -> Vec<[f32; 2]> {
    let len = (rate * SOURCE_MS / 1_000) as usize;
    let mut pcm = vec![[0.0; 2]; len];
    let write = |pcm: &mut [[f32; 2]], at: u64, amp: f64, hz: f64, pan: f64, hat| {
        let start = ((at * rate + PROGRAM_RATE / 2) / PROGRAM_RATE) as usize;
        let length = ((if hat { 36 } else { 107 }) * rate / 1_000) as usize;
        for i in 0..length.min(pcm.len().saturating_sub(start)) {
            let time = i as f64 / rate as f64;
            let turn = std::f64::consts::TAU * time;
            let env = (time * 950.0).min(1.0) * (-time * if hat { 129.0 } else { 38.0 }).exp();
            let x = if hat {
                0.60 * (turn * hz).sin() + 0.26 * (turn * (hz + 691.0)).sin()
            } else {
                let p = hz * time + (83.0 / 47.0) * (1.0 - (-time * 47.0).exp());
                0.82 * (std::f64::consts::TAU * p).sin()
                    + 0.13 * (turn * 611.0).sin()
                    + 0.055 * (turn * 1_477.0).sin()
            };
            let output = x * env * amp;
            pcm[start + i][0] += (output * (0.8 - 0.2 * pan)) as f32;
            pcm[start + i][1] += (output * (0.8 + 0.2 * pan)) as f32;
        }
    };
    match mode {
        Signal::Rhythm(bpm) => {
            let period = PROGRAM_RATE * 60 / bpm;
            let jitter_ms = [-14_i64, -8, 0, 12, 21, 0, -11, 6];
            for i in 0..(SOURCE_MS * 48 / period) {
                let score = ORIGIN + i * period;
                if ![8, 13, 24].contains(&i) {
                    let performed = score
                        .checked_add_signed(jitter_ms[i as usize % 8] * 48)
                        .unwrap();
                    write(
                        &mut pcm,
                        performed,
                        if i % 2 == 0 { 0.77 } else { 0.73 },
                        123.0 + (i % 3) as f64 * 8.0,
                        if i % 2 == 0 { -0.22 } else { 0.19 },
                        false,
                    );
                }
                if i % 3 != 1 {
                    write(&mut pcm, score + period / 2, 0.23, 3_413.0, 0.72, true);
                }
                if i % 9 == 4 {
                    write(&mut pcm, score + period / 5, 0.20, 289.0, -0.75, false);
                }
            }
            // Strong unrelated accents outside selection expose an accidental
            // analysis of the entire attachment rather than the chosen cut.
            for ms in [250, 625, 1_000, 1_375, 12_210, 12_585, 12_960, 13_335] {
                write(&mut pcm, ms * 48, 0.75, 181.0, 0.0, false);
            }
        }
        Signal::Irregular => {
            for (i, ms) in [
                83, 252, 410, 955, 1441, 1752, 2240, 2491, 2987, 3414, 3822, 4441, 4621, 4930,
                5222, 5739, 5945, 6524, 6762, 7289, 7711, 8382, 8618, 8831, 9269, 9866, 10524,
                11267, 11463, 11740, 11870, 12551, 13007, 13696, 14176,
            ]
            .into_iter()
            .enumerate()
            {
                write(
                    &mut pcm,
                    ms * 48,
                    0.67,
                    132.0 + (i % 3) as f64 * 8.0,
                    if i % 2 == 0 { -0.22 } else { 0.28 },
                    false,
                );
            }
        }
        Signal::Silence => {}
    }
    pcm
}

fn wav(path: &Path, rate: u64, mode: Signal) -> Result<()> {
    let pcm = render_signal(rate, mode);
    let len = (pcm.len() * 4) as u32;
    let rate = rate as u32;
    let mut f = BufWriter::new(File::create(path)?);
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + len).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16_u32.to_le_bytes())?;
    f.write_all(&1_u16.to_le_bytes())?;
    f.write_all(&2_u16.to_le_bytes())?;
    f.write_all(&rate.to_le_bytes())?;
    f.write_all(&(rate * 4).to_le_bytes())?;
    f.write_all(&4_u16.to_le_bytes())?;
    f.write_all(&16_u16.to_le_bytes())?;
    f.write_all(b"data")?;
    f.write_all(&len.to_le_bytes())?;
    for stereo in pcm {
        for value in stereo {
            let sample = (value.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
            f.write_all(&sample.to_le_bytes())?;
        }
    }
    f.flush()?;
    Ok(())
}

fn original(path: &Path) -> Timeline {
    let mut t = Timeline::default();
    t.audio.push(AudioClip {
        id: ID,
        path: path.to_path_buf(),
        source_duration_ms: SOURCE_MS,
        in_ms: SOURCE_IN,
        out_ms: SOURCE_OUT,
        start_ms: START,
        gain: 0.76,
        track: 1,
    });
    t
}

fn exact_markers(t: &mut Timeline) -> Result<Vec<u64>> {
    let samples = [
        2_400 * 48,
        3_000 * 48,
        3_600 * 48 + 11,
        4_200 * 48 - 17,
        4_800 * 48 + 3,
        5_400 * 48,
        6_000 * 48,
    ];
    t.set_beat_markers(
        samples
            .into_iter()
            .enumerate()
            .rev()
            .map(|(i, sample)| BeatMarker {
                id: 310 + i as u64,
                sample,
            })
            .collect(),
    )?;
    Ok(samples[1..5].to_vec())
}

#[test]
fn actual_90_96_120_bpm_wav_remaps_source_trim_to_absolute_program_samples() -> Result<()> {
    let tools = MediaTools::discover().context("real FFmpeg audio required for AutoCut")?;
    let dir = tempfile::tempdir()?;
    let stop = AtomicBool::new(false);
    for (rate, bpm) in [(44_100, 90), (48_000, 96), (96_000, 120)] {
        let file = dir.path().join(format!("{bpm} BPM at {rate} Hz.wav"));
        wav(&file, rate, Signal::Rhythm(bpm))?;
        let before_bytes = fs::read(&file)?;
        let t = original(&file);
        let before_timeline = t.clone();
        let grid = analyze_audio_grid(&tools, &t, ID, SELECT_START, SELECT_END, &stop)
            .with_context(|| format!("{bpm} BPM/{rate} Hz emitted no usable real grid"))?;
        grid.validate()?;
        assert_eq!(grid.audio_id, ID);
        let confidence = grid
            .confidence
            .context("real analysis must expose heuristic confidence")?;
        assert!((MIN_AUTOCUT_CONFIDENCE..=1.0).contains(&confidence));
        assert!(
            grid.samples.len() >= 11,
            "the usable rhythmic section was not recovered"
        );
        assert!(
            grid.samples
                .iter()
                .all(|s| (SELECT_START * 48..SELECT_END * 48).contains(s)),
            "no leading or trailing beat may leak outside the requested half-open range"
        );
        let known_period = PROGRAM_RATE * 60 / bpm;
        let program_phase = ORIGIN + (START - SOURCE_IN) * 48;
        let mut errors: Vec<_> = grid
            .samples
            .iter()
            .map(|beat| {
                let phase = (beat - program_phase) % known_period;
                phase.min(known_period - phase)
            })
            .collect();
        errors.sort_unstable();
        let p90 = errors[(errors.len() * 9).div_ceil(10) - 1];
        ensure!(
            p90 <= 26 * 48,
            "{bpm} BPM wrong timeline/sample offset; p90 error {:.3}ms",
            p90 as f64 / 48.0
        );
        let first = *grid.samples.first().unwrap();
        let last = *grid.samples.last().unwrap();
        let measured =
            (PROGRAM_RATE * 60) as f64 * (grid.samples.len() - 1) as f64 / (last - first) as f64;
        ensure!(
            (measured - bpm as f64).abs() <= 1.5,
            "expected {bpm} BPM, measured {measured:.3}"
        );
        assert_eq!(t, before_timeline);
        assert!(
            t.beat_markers.is_empty(),
            "a proposed AutoCut grid modified authored markers"
        );
        assert_eq!(fs::read(&file)?, before_bytes);
        eprintln!("{rate} Hz real WAV: {bpm} → {measured:.3} BPM, {} beats, mapped phase p90 {:.3} ms, confidence {confidence:.3}",
            grid.samples.len(), p90 as f64 / 48.0);
    }
    Ok(())
}

#[test]
fn manual_grid_preserves_exact_confirmed_markers_without_fabricating_confidence() -> Result<()> {
    let tools = MediaTools::discover()?;
    let root = tempfile::tempdir()?;
    let file = root
        .path()
        .join("real silent original for manually authored marker review.wav");
    wav(&file, 48_000, Signal::Silence)?;
    let source_before = fs::read(&file)?;
    let mut t = original(&file);
    let confirmed = exact_markers(&mut t)?;
    let before = t.clone();
    let grid = confirm_project_markers(&t, ID, 3_000, 5_400)?;
    assert_eq!(grid.audio_id, ID);
    assert_eq!(grid.samples, confirmed);
    assert_eq!(grid.confidence, None);
    assert_eq!(grid.samples[0], 3_000 * 48);
    assert!(!grid.samples.contains(&(5_400 * 48)));
    assert!(grid.samples.iter().any(|sample| sample % 48 != 0));
    assert!(
        analyze_audio_grid(&tools, &t, ID, 3_000, 5_400, &AtomicBool::new(false)).is_err(),
        "weak audio must not automatically fall back to already authored markers"
    );
    let mut not_reviewable = t.clone();
    let mut marks = not_reviewable.beat_markers.clone();
    marks.push(BeatMarker {
        id: 990,
        sample: 3_350 * 48,
    });
    not_reviewable.set_beat_markers(marks)?;
    assert!(
        confirm_project_markers(&not_reviewable, ID, 3_000, 5_400).is_err(),
        "explicit confirmation cannot silently discard a stray marker to get a period"
    );
    assert!(confirm_project_markers(&t, ID, 3_000, 4_200).is_err());
    assert_eq!(t, before);
    assert_eq!(fs::read(&file)?, source_before);
    Ok(())
}

fn make_picture(tools: &MediaTools, path: &Path, with_audio: bool) -> Result<()> {
    let mut cmd = Command::new(tools.ffmpeg());
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=gray:s=64x36:r=30:d=4",
    ]);
    if with_audio {
        cmd.args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=600:sample_rate=48000:d=4",
            "-c:a",
            "aac",
        ]);
    }
    let out = cmd
        .args(["-c:v", "libx264", "-threads:v", "1"])
        .arg(path)
        .output()?;
    ensure!(
        out.status.success(),
        "fixture: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

#[test]
fn refuses_irregular_audio_invalid_bounds_muted_detached_missing_and_incomplete_originals(
) -> Result<()> {
    let tools = MediaTools::discover()?;
    let root = tempfile::tempdir()?;
    let file = root.path().join("repeat-free percussive source.wav");
    wav(&file, 44_100, Signal::Irregular)?;
    let mut t = original(&file);
    let cancel = AtomicBool::new(false);
    exact_markers(&mut t)?;
    let before = t.clone();
    let weak = analyze_audio_grid(&tools, &t, ID, SELECT_START, SELECT_END, &cancel).unwrap_err();
    ensure!(
        format!("{weak:#}").contains("beat grid") || format!("{weak:#}").contains("confident"),
        "unexpected irregular result: {weak:#}"
    );

    for (id, from, to) in [
        (u64::MAX, 3_000, 5_400),
        (ID, START - 1, 5_400),
        (ID, 3_000, t.audio[0].end_ms() + 1),
        (ID, 4_000, 4_000),
        (ID, 2_000, 47_001),
    ] {
        assert!(confirm_project_markers(&t, id, from, to).is_err());
        assert!(analyze_audio_grid(&tools, &t, id, from, to, &cancel).is_err());
    }
    let mut muted = t.clone();
    muted.set_track_enabled(TrackKind::Audio, 1, false)?;
    assert!(confirm_project_markers(&muted, ID, 3_000, 5_400).is_err());
    assert!(analyze_audio_grid(&tools, &muted, ID, SELECT_START, SELECT_END, &cancel).is_err());
    let mut zero = t.clone();
    zero.audio[0].gain = 0.0;
    assert!(confirm_project_markers(&zero, ID, 3_000, 5_400).is_err());
    assert!(analyze_audio_grid(&tools, &zero, ID, SELECT_START, SELECT_END, &cancel).is_err());

    let mut missing = t.clone();
    missing.audio[0].path = root.path().join("original was moved away.wav");
    let manual = confirm_project_markers(&missing, ID, 3_000, 5_400).unwrap_err();
    let measured =
        analyze_audio_grid(&tools, &missing, ID, SELECT_START, SELECT_END, &cancel).unwrap_err();
    assert!(format!("{manual:#}").contains("original local audio stream"));
    assert!(format!("{measured:#}").contains("original local audio stream"));

    let silent_picture = root.path().join("real video without audio.mp4");
    make_picture(&tools, &silent_picture, false)?;
    let mut video_only = t.clone();
    video_only.audio[0].path = silent_picture;
    assert!(confirm_project_markers(&video_only, ID, 3_000, 5_400).is_err());
    assert!(
        analyze_audio_grid(&tools, &video_only, ID, SELECT_START, SELECT_END, &cancel).is_err()
    );

    let genuine = root
        .path()
        .join("genuine video with its own detachable audio.mp4");
    make_picture(&tools, &genuine, true)?;
    let mut linked = Timeline::default();
    let owner = linked.append_video(tools.probe(&genuine)?)?;
    let audio = linked.detach_source_audio(owner, 1, 1)?;
    exact_markers(&mut linked)?;
    let err = confirm_project_markers(&linked, audio, 1, 3_900).unwrap_err();
    assert!(format!("{err:#}").contains("not detached J/L"));
    assert!(analyze_audio_grid(&tools, &linked, audio, 1, 3_900, &cancel).is_err());

    let mut shortened = t.clone();
    shortened.audio[0].path = genuine;
    let err = confirm_project_markers(&shortened, ID, 3_000, 5_400).unwrap_err();
    assert!(format!("{err:#}").contains("shorter than its project trim"));
    assert!(analyze_audio_grid(&tools, &shortened, ID, SELECT_START, SELECT_END, &cancel).is_err());

    let stopped = AtomicBool::new(true);
    let err = analyze_audio_grid(&tools, &t, ID, SELECT_START, SELECT_END, &stopped).unwrap_err();
    assert!(format!("{err:#}").contains("canceled"));
    assert_eq!(t, before);
    Ok(())
}

#[test]
fn public_grid_rejects_bad_confidence_bounds_and_accumulating_drift() -> Result<()> {
    let known = AutoCutGrid {
        audio_id: ID,
        samples: vec![111_111, 135_111, 159_111, 183_111],
        confidence: None,
    };
    known.validate()?;
    for confidence in [Some(f32::NAN), Some(0.61), Some(1.01), Some(f32::INFINITY)] {
        assert!(AutoCutGrid {
            confidence,
            ..known.clone()
        }
        .validate()
        .is_err());
    }
    AutoCutGrid {
        confidence: Some(MIN_AUTOCUT_CONFIDENCE),
        ..known.clone()
    }
    .validate()?;
    for samples in [
        vec![0, 1, 2, 3],
        vec![1, 13_001, 12_000, 24_001],
        vec![1, 24_001, 24_001, 48_001, 72_001],
        vec![0, 70_000, 140_000, 210_000],
        (0..MAX_AUTOCUT_BEATS + 1)
            .map(|i| i as u64 * 12_000)
            .collect(),
        (0..47).map(|i| i * 48_000).collect(),
        (0..28).map(|i| i * 24_000 + 65 * i * i).collect(),
    ] {
        assert!(AutoCutGrid {
            samples,
            ..known.clone()
        }
        .validate()
        .is_err());
    }
    assert!(AutoCutGrid {
        audio_id: 0,
        ..known
    }
    .validate()
    .is_err());
    Ok(())
}
