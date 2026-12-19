//! Real stock decoder -> original AutoCut, apart from authored marker authority.
//! All source PCM and reference sample positions are created in this test.

use anyhow::{ensure, Context, Result};
use kadrs::{
    autocut_grid::{analyze_audio_grid, confirm_project_markers},
    impact::ImpactPulse,
    impact_v2::{
        plan_impact_from_beats, read_impact_preset_fx, write_impact_preset_fx_new,
        ImpactBeatRequest, ImpactPresetFx,
    },
    media::MediaTools,
    rhythm::{analyze_rhythm, BeatMarker},
    rhythm_decode::decode_rhythm_audio,
    timeline::{AudioClip, Timeline},
};
use std::{fs, path::Path, sync::atomic::AtomicBool};

const SPS: u64 = 48_000;
const SOURCE_MS: u64 = 12_000;
const AUDIO_TRIM_IN: u64 = 811;
const AUDIO_TRIM_OUT: u64 = 11_500;
const AUDIO_START: u64 = 1_373;
const AUDIO_ID: u64 = 41;
const PROGRAM_IN: u64 = 2_000;
const PROGRAM_OUT: u64 = PROGRAM_IN + 9_400;
const SOURCE_IN: u64 = AUDIO_TRIM_IN + (PROGRAM_IN - AUDIO_START);
const SOURCE_OUT: u64 = SOURCE_IN + (PROGRAM_OUT - PROGRAM_IN);
const PHASE: u64 = 8_317;
const PERIOD: u64 = SPS / 2;
const MISSING: [u64; 2] = [7, 8];

fn rhythm_wav(path: &Path, gap: bool) -> Result<Vec<[i16; 2]>> {
    let mut pcm = vec![[0_i16; 2]; (SOURCE_MS * 48) as usize];
    let mut strike = |sample: u64| {
        let mut rand = 0x9ca99d41_u32;
        for (i, dst) in pcm[sample as usize..].iter_mut().take(3_900).enumerate() {
            let t = i as f64 / SPS as f64;
            rand ^= rand << 13;
            rand ^= rand >> 17;
            rand ^= rand << 5;
            let noise = f64::from(rand >> 16) / 32768.0 - 1.0;
            let oscillation = (std::f64::consts::TAU * 88.0 * t).sin();
            let voice = ((0.93 * oscillation * (-48.0 * t).exp()
                + 0.19 * noise * (-210.0 * t).exp())
                * 20_000.0)
                .round() as i16;
            *dst = [voice, -voice];
        }
    };
    for i in 0..18 {
        if !gap || !MISSING.contains(&i) {
            strike(SOURCE_IN * 48 + PHASE + i * PERIOD);
        }
    }
    // Strong transients before and after the chosen range: a consumer must
    // decode the selection, not the entire attachment or the entire clip.
    for time in [950, 1_219, 10_967, 11_287] {
        strike(time * 48);
    }
    let size = (pcm.len() * 4) as u32;
    let mut bytes = Vec::with_capacity(44 + size as usize);
    bytes.extend(b"RIFF");
    bytes.extend((36 + size).to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(16_u32.to_le_bytes());
    bytes.extend(1_u16.to_le_bytes());
    bytes.extend(2_u16.to_le_bytes());
    bytes.extend((SPS as u32).to_le_bytes());
    bytes.extend(((SPS * 4) as u32).to_le_bytes());
    bytes.extend(4_u16.to_le_bytes());
    bytes.extend(16_u16.to_le_bytes());
    bytes.extend(b"data");
    bytes.extend(size.to_le_bytes());
    for [left, right] in &pcm {
        bytes.extend(left.to_le_bytes());
        bytes.extend(right.to_le_bytes());
    }
    fs::write(path, bytes)?;
    Ok(pcm)
}

fn timeline(path: &Path) -> Timeline {
    let mut t = Timeline::default();
    t.audio.push(AudioClip {
        id: AUDIO_ID,
        path: path.to_owned(),
        source_duration_ms: SOURCE_MS,
        in_ms: AUDIO_TRIM_IN,
        out_ms: AUDIO_TRIM_OUT,
        start_ms: AUDIO_START,
        gain: 0.71,
        track: 0,
    });
    t
}

#[test]
fn actual_silent_break_refuses_only_unreviewed_autocut_and_retains_authored_marker_authority(
) -> Result<()> {
    let root = tempfile::tempdir()?;
    let tools = MediaTools::discover()?;
    let wav = root.path().join("Own interrupted stereo score.wav");
    let pcm = rhythm_wav(&wav, true)?;
    let before_wav = fs::read(&wav)?;
    let run = AtomicBool::new(false);
    let start = PROGRAM_IN * 48;
    let end = PROGRAM_OUT * 48;
    let decoded = decode_rhythm_audio(&tools, &wav, SOURCE_IN, SOURCE_OUT, &run)?;
    let selected = &pcm[(SOURCE_IN * 48) as usize..(SOURCE_OUT * 48) as usize];
    assert_eq!(decoded.len(), selected.len());
    assert!(
        decoded.iter().zip(selected).all(|(f, i)| {
            f.iter()
                .zip(i)
                .all(|(&f, &i)| f.to_bits() == (f32::from(i) / 32768.0).to_bits())
        }),
        "real PCM trim differs from the original sample address"
    );
    let diagnosis = analyze_rhythm(&decoded, &run)?;
    let gap = diagnosis
        .silent_gap
        .context("two authored missing attacks must withhold the legacy fit")?;
    assert!(diagnosis.grid.is_none() && diagnosis.onsets.len() >= 16);
    let expected = MISSING.map(|i| PHASE + i * PERIOD);
    for (fitted, expected) in [gap.first_missing_sample, gap.second_missing_sample]
        .into_iter()
        .zip(expected)
    {
        ensure!(
            fitted.abs_diff(expected) <= 480,
            "gap {fitted} should be near {expected}"
        );
    }
    assert!(selected
        [(expected[0] - PERIOD / 5 - 480) as usize..(expected[1] + PERIOD / 5 + 481) as usize]
        .iter()
        .all(|&x| x == [0, 0]));

    let mut t = timeline(&wav);
    let authored: Vec<u64> = (4..13).map(|i| start + PHASE + i * PERIOD + 17).collect();
    let markers = [start - 1]
        .into_iter()
        .chain(authored.iter().copied())
        .chain([end]);
    t.set_beat_markers(
        markers
            .enumerate()
            .map(|(i, sample)| BeatMarker {
                id: 700 + i as u64,
                sample,
            })
            .collect(),
    )?;
    for (fitted, score) in [gap.first_missing_sample, gap.second_missing_sample]
        .into_iter()
        .zip(expected)
    {
        assert_eq!(
            t.map_rhythm_sample(AUDIO_ID, PROGRAM_IN - AUDIO_START, fitted)?,
            start + fitted
        );
        assert_eq!(selected[(score + 17) as usize], [0, 0]);
        assert!(authored.contains(&(start + score + 17)));
    }
    let preset = ImpactPresetFx::default();
    let preset_path = root.path().join("Existing editable shape.kimpact");
    write_impact_preset_fx_new(&preset_path, &preset)?;
    let preset_bytes = fs::read(&preset_path)?;
    let existing = ImpactPulse::from_preset(63, start - 24_000, preset.shape)?;
    t.set_impact_pulses(vec![existing])?;
    let path = root.path().join("Existing ordinary project.kadrs");
    t.save(&path)?;
    let saved = fs::read(&path)?;
    let original = t.clone();
    let explicit = confirm_project_markers(&t, AUDIO_ID, PROGRAM_IN, PROGRAM_OUT)?;
    assert_eq!(explicit.samples, authored);
    assert_eq!(explicit.confidence, None);
    let request = ImpactBeatRequest {
        start_sample: start,
        end_sample: end,
        stride: 1,
        preset,
    };
    let impact_before = plan_impact_from_beats(&t, request)?;
    assert_eq!(impact_before.picked_peaks, authored);

    let error =
        analyze_audio_grid(&tools, &t, AUDIO_ID, PROGRAM_IN, PROGRAM_OUT, &run).unwrap_err();
    assert_eq!(error.to_string(), "Почти цифровая тишина на двух ожидаемых долях подряд. Сетка не создана. Выберите более короткий участок или подтвердите метки проекта.");
    let bad_range =
        analyze_audio_grid(&tools, &t, AUDIO_ID, AUDIO_START - 1, PROGRAM_OUT, &run).unwrap_err();
    assert!(bad_range
        .to_string()
        .contains("fully inside the chosen original audio item"));
    let stopped = AtomicBool::new(true);
    let canceled =
        analyze_audio_grid(&tools, &t, AUDIO_ID, PROGRAM_IN, PROGRAM_OUT, &stopped).unwrap_err();
    assert_eq!(canceled.to_string(), "AutoCut audio analysis canceled");
    // Whole short silent region: no earlier accepted legacy winner, so
    // this is the unchanged generic no-grid case, not the new diagnosis.
    let quiet_start = PROGRAM_IN + 3600;
    let ordinary =
        analyze_audio_grid(&tools, &t, AUDIO_ID, quiet_start, quiet_start + 650, &run).unwrap_err();
    assert_eq!(ordinary.to_string(), "Rhythm found no stable beat grid here; review existing project markers or pick other audio");

    assert_eq!(
        confirm_project_markers(&t, AUDIO_ID, PROGRAM_IN, PROGRAM_OUT)?,
        explicit
    );
    let after_refusal = plan_impact_from_beats(&t, request)?;
    assert_eq!(after_refusal.picked_peaks, impact_before.picked_peaks);
    assert_eq!(
        after_refusal.preview_timeline(&t)?,
        impact_before.preview_timeline(&t)?
    );
    let mut applied = t.clone();
    assert_eq!(impact_before.apply(&mut applied)?, authored.len());
    assert_eq!(applied.beat_markers, original.beat_markers);
    assert_eq!(applied.impact_pulses[0], existing);
    assert_eq!(
        &applied.impact_pulses[1..]
            .iter()
            .map(|p| p.peak_sample)
            .collect::<Vec<_>>(),
        &authored
    );
    assert_eq!(applied.duration_ms(), original.duration_ms());
    assert_eq!(applied.audio, original.audio);
    assert_eq!(t, original);
    assert_eq!(Timeline::load(&path)?, original);
    assert_eq!(fs::read(&path)?, saved);
    assert_eq!(fs::read(&wav)?, before_wav);
    assert_eq!(fs::read(&preset_path)?, preset_bytes);
    assert_eq!(read_impact_preset_fx(&preset_path)?, preset);
    eprintln!("actual trim {SOURCE_IN}…{SOURCE_OUT} ms -> Program {PROGRAM_IN}…{PROGRAM_OUT} ms; withheld {} and {} relative 48 kHz frames; {} confirmed peaks remained exact",gap.first_missing_sample,gap.second_missing_sample,authored.len());
    Ok(())
}

#[test]
fn ordinary_complete_score_still_maps_exact_decoded_grid_after_trim_and_placement() -> Result<()> {
    let root = tempfile::tempdir()?;
    let tools = MediaTools::discover()?;
    let wav = root.path().join("Own complete stereo score.wav");
    rhythm_wav(&wav, false)?;
    let t = timeline(&wav);
    let run = AtomicBool::new(false);
    let frames = decode_rhythm_audio(&tools, &wav, SOURCE_IN, SOURCE_OUT, &run)?;
    let direct = analyze_rhythm(&frames, &run)?;
    assert!(direct.silent_gap.is_none());
    let direct = direct
        .grid
        .context("the complete authentic score must still fit")?;
    let placed = analyze_audio_grid(&tools, &t, AUDIO_ID, PROGRAM_IN, PROGRAM_OUT, &run)?;
    assert_eq!(
        placed.samples,
        direct
            .beats
            .iter()
            .map(|&s| PROGRAM_IN * 48 + s)
            .collect::<Vec<_>>()
    );
    assert_eq!(placed.confidence, Some(direct.confidence));
    assert_eq!(placed.samples.len(), 18);
    for (i, &got) in placed.samples.iter().enumerate() {
        assert!(got.abs_diff(PROGRAM_IN * 48 + PHASE + i as u64 * PERIOD) <= 480);
    }
    assert!(t.beat_markers.is_empty() && t.impact_pulses.is_empty());
    Ok(())
}
