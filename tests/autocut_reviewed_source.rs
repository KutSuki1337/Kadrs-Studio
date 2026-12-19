//! Real selected-stream collision and analyzed AutoCut publication regression.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Result};
use kadrs::{
    autocut::{plan_autocut, AutoCutOptions},
    autocut_grid::{
        analyze_audio_grid, analyze_audio_grid_reviewed, confirm_project_markers,
        AutoCutSourceChanged,
    },
    autocut_render::{render_autocut_preview, render_reviewed_autocut_preview},
    branches::BranchStore,
    media::MediaTools,
    rhythm::BeatMarker,
    timeline::{AudioClip, Timeline},
};
use serde_json::Value;
use std::{
    fs::{self, File, FileTimes},
    os::unix::fs::MetadataExt,
    path::Path,
    process::Command,
    sync::atomic::AtomicBool,
};

const SPS: u64 = 48_000;
const SOURCE_MS: u64 = 12_000;
const AUDIO_ID: u64 = 41;
const PROGRAM_IN: u64 = 2_000;
const PROGRAM_OUT: u64 = 11_400;
const SOURCE_IN: u64 = 1_438;
const PHASE: u64 = 8_317;
const PERIOD: u64 = SPS / 2;
const SHIFT: u64 = 6_000;

fn rhythm_wav(path: &Path, shift: u64) -> Result<()> {
    let mut pcm = vec![[0_i16; 2]; (SOURCE_MS * 48) as usize];
    for i in 0..18 {
        let at = (SOURCE_IN * 48 + PHASE + shift + i * PERIOD) as usize;
        let mut rand = 0x9ca99d41_u32;
        for (i, dst) in pcm[at..].iter_mut().take(3_900).enumerate() {
            let t = i as f64 / SPS as f64;
            rand ^= rand << 13;
            rand ^= rand >> 17;
            rand ^= rand << 5;
            let noise = f64::from(rand >> 16) / 32768.0 - 1.0;
            let voice = ((0.93 * (std::f64::consts::TAU * 88.0 * t).sin() * (-48.0 * t).exp()
                + 0.19 * noise * (-210.0 * t).exp())
                * 20_000.0)
                .round() as i16;
            *dst = [voice, -voice];
        }
    }
    let data = (pcm.len() * 4) as u32;
    let mut bytes = Vec::with_capacity(44 + data as usize);
    bytes.extend(b"RIFF");
    bytes.extend((36 + data).to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(16_u32.to_le_bytes());
    bytes.extend(1_u16.to_le_bytes());
    bytes.extend(2_u16.to_le_bytes());
    bytes.extend((SPS as u32).to_le_bytes());
    bytes.extend(((SPS * 4) as u32).to_le_bytes());
    bytes.extend(4_u16.to_le_bytes());
    bytes.extend(16_u16.to_le_bytes());
    bytes.extend(b"data");
    bytes.extend(data.to_le_bytes());
    for [left, right] in pcm {
        bytes.extend(left.to_le_bytes());
        bytes.extend(right.to_le_bytes());
    }
    fs::write(path, bytes)?;
    Ok(())
}

fn run(command: &mut Command) -> Result<Vec<u8>> {
    let result = command.output()?;
    ensure!(
        result.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(result.stdout)
}

fn mux(tools: &MediaTools, paths: [&Path; 2], path: &Path, defaults: [&str; 2]) -> Result<()> {
    run(Command::new(tools.ffmpeg())
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(paths[0])
        .arg("-i")
        .arg(paths[1])
        .args([
            "-map",
            "0:a:0",
            "-map",
            "1:a:0",
            "-c:a",
            "pcm_s16le",
            "-disposition:a:0",
            defaults[0],
            "-disposition:a:1",
            defaults[1],
        ])
        .arg(path))?;
    Ok(())
}

fn probe(tools: &MediaTools, path: &Path, args: &[&str]) -> Result<Value> {
    let ffprobe = tools.ffmpeg().with_file_name("ffprobe");
    let bytes = run(Command::new(ffprobe)
        .args(["-v", "error", "-of", "json"])
        .args(args)
        .arg(path))?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn default_stream(tools: &MediaTools, path: &Path) -> Result<u64> {
    let json = probe(
        tools,
        path,
        &[
            "-select_streams",
            "a",
            "-show_entries",
            "stream=index:stream_disposition=default",
        ],
    )?;
    let streams = json["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 2);
    let defaults: Vec<_> = streams
        .iter()
        .filter(|s| s["disposition"]["default"] == 1)
        .collect();
    assert_eq!(defaults.len(), 1);
    Ok(defaults[0]["index"].as_u64().unwrap())
}

fn pcm(tools: &MediaTools, path: &Path) -> Result<Vec<u8>> {
    run(Command::new(tools.ffmpeg())
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args([
            "-map",
            "0:a:0",
            "-c:a",
            "pcm_f32le",
            "-f",
            "f32le",
            "pipe:1",
        ]))
}

fn replace_same_metadata(old: &Path, new: &Path) -> Result<()> {
    let before = fs::metadata(old)?;
    let file = File::options().write(true).open(new)?;
    file.set_times(FileTimes::new().set_modified(before.modified()?))?;
    file.sync_all()?;
    drop(file);
    assert_eq!(fs::metadata(new)?.len(), before.len());
    fs::rename(new, old)?;
    let after = fs::metadata(old)?;
    assert_eq!(after.modified()?, before.modified()?);
    assert_ne!(after.ino(), before.ino());
    Ok(())
}

fn check_no_pending(store: &BranchStore, rows: usize) -> Result<()> {
    assert_eq!(store.list()?.len(), rows);
    assert_eq!(fs::read_dir(store.directory())?.count(), rows);
    Ok(())
}

#[test]
fn actual_default_stream_change_retires_old_autocut_and_saves_only_a_fresh_review() -> Result<()> {
    let tools = MediaTools::discover()?;
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    let a_wav = root.join("Original phase A.wav");
    let b_wav = root.join("Original phase B.wav");
    let sound = root.join("Exact original soundtrack.mov");
    let swap = root.join("Independent default stream replacement.mov");
    let video = root.join("Own physical ordinal rails.mp4");
    rhythm_wav(&a_wav, 0)?;
    rhythm_wav(&b_wav, SHIFT)?;
    mux(&tools, [&a_wav, &b_wav], &sound, ["default", "0"])?;
    mux(&tools, [&a_wav, &b_wav], &swap, ["0", "default"])?;
    assert_eq!(default_stream(&tools, &sound)?, 0);
    assert_eq!(default_stream(&tools, &swap)?, 1);
    assert_eq!(fs::metadata(&sound)?.len(), fs::metadata(&swap)?.len());
    run(Command::new(tools.ffmpeg()).args([
        "-nostdin", "-v", "error", "-filter_threads", "1", "-f", "lavfi", "-i",
        "nullsrc=s=160x96:r=24:d=10,geq=lum='42+172*mod(floor(N/pow(2,floor(X/20))),2)':cb=109:cr=153",
        "-c:v", "libx264", "-qp", "0", "-preset", "ultrafast", "-threads:v", "1", "-video_track_timescale", "120000",
    ]).arg(&video))?;
    let mut cut = Timeline::default();
    cut.base.width = 160;
    cut.base.height = 96;
    cut.base.fps = 24;
    let original = tools.probe(&video)?;
    let left = cut.append_video(original.clone())?;
    let right = cut.append_video(original)?;
    cut.trim_video(0, 0, 5_000)?;
    cut.trim_video(1, 5_000, 10_000)?;
    cut.audio.push(AudioClip {
        id: AUDIO_ID,
        path: sound.clone(),
        source_duration_ms: SOURCE_MS,
        in_ms: 811,
        out_ms: 11_500,
        start_ms: 1_373,
        gain: 0.71,
        track: 0,
    });
    let authored: Vec<_> = (0..18)
        .map(|i| PROGRAM_IN * 48 + PHASE + i * PERIOD)
        .collect();
    cut.set_beat_markers(
        authored
            .iter()
            .enumerate()
            .map(|(i, &sample)| BeatMarker {
                id: i as u64 + 500,
                sample,
            })
            .collect(),
    )?;
    let canonical = root.join("User's project.kadrs");
    cut.save(&canonical)?;
    let project_bytes = fs::read(&canonical)?;
    let store = BranchStore::for_project(&canonical)?;
    let initial = store.snapshot("User's original", &cut)?;
    let initial_file = store
        .directory()
        .join(format!("revision-{:04}.kbranch", initial.id.get()));
    let initial_bytes = fs::read(&initial_file)?;
    let no = AtomicBool::new(false);
    let measures = |tools: &MediaTools| {
        analyze_audio_grid(tools, &cut, AUDIO_ID, PROGRAM_IN, PROGRAM_OUT, &no)
    };
    let measured_a = measures(&tools)?; // deliberately warm the shared ordinary cache with index 0
    assert_eq!(measured_a.samples.len(), authored.len());
    for (&measured, &actual) in measured_a.samples.iter().zip(&authored) {
        assert!(
            measured.abs_diff(actual) <= 480,
            "measured {measured}, physical {actual}"
        );
    }
    let reviewed_a =
        analyze_audio_grid_reviewed(&tools, &cut, AUDIO_ID, PROGRAM_IN, PROGRAM_OUT, &no)?;
    assert_eq!(reviewed_a.grid(), &measured_a);
    let manual = confirm_project_markers(&cut, AUDIO_ID, PROGRAM_IN, PROGRAM_OUT)?;
    assert_eq!(manual.samples, authored);
    assert_eq!(manual.confidence, None);
    let plan = |grid| plan_autocut(&cut, grid, &[left, right], &[], AutoCutOptions::default());
    let a = plan(reviewed_a.grid())?.timeline;
    assert_ne!(a.audio[0].id, AUDIO_ID, "planner rebases stable IDs");
    let reviewed_preview_a = render_reviewed_autocut_preview(&tools, &a, &reviewed_a, &no, |_| {})?;
    let exact_legacy_a = render_autocut_preview(&tools, &a, &no, |_| {})?;
    assert_eq!(
        fs::read(&reviewed_preview_a.media.path)?,
        fs::read(&exact_legacy_a.media.path)?
    );
    drop(exact_legacy_a);
    let _before_swap = measures(&tools)?; // analyzed Preview evicted A: re-prime it before collision
    replace_same_metadata(&sound, &swap)?;
    assert_eq!(default_stream(&tools, &sound)?, 1);
    assert!(reviewed_a
        .revalidate()
        .unwrap_err()
        .downcast_ref::<AutoCutSourceChanged>()
        .is_some());
    assert!(
        render_reviewed_autocut_preview(&tools, &a, &reviewed_a, &no, |_| panic!(
            "stale before work"
        ))
        .unwrap_err()
        .downcast_ref::<AutoCutSourceChanged>()
        .is_some()
    );
    assert!(reviewed_preview_a
        .save_branch(&store, "Stale measured A", &a)
        .unwrap_err()
        .downcast_ref::<AutoCutSourceChanged>()
        .is_some());
    check_no_pending(&store, 1)?;
    drop(reviewed_preview_a);

    let reviewed_b =
        analyze_audio_grid_reviewed(&tools, &cut, AUDIO_ID, PROGRAM_IN, PROGRAM_OUT, &no)?;
    assert_eq!(
        reviewed_b.grid().samples,
        measured_a
            .samples
            .iter()
            .map(|x| x + SHIFT)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        measures(&tools)?,
        measured_a,
        "fresh measurement must not read or write the ordinary cache"
    );
    let b = plan(reviewed_b.grid())?.timeline;
    assert_eq!(b.audio[0].in_ms - a.audio[0].in_ms, SHIFT / 48);
    assert_eq!(b.duration_ms(), a.duration_ms());
    let stale_control = render_autocut_preview(&tools, &b, &no, |_| {})?;
    let old_track = pcm(&tools, &stale_control.media.path)?;
    drop(stale_control);
    let preview_b = render_reviewed_autocut_preview(&tools, &b, &reviewed_b, &no, |_| {})?;
    let decoded = pcm(&tools, &preview_b.media.path)?;
    assert_ne!(
        decoded, old_track,
        "actual Preview audio must not use the stale cached stream index"
    );
    assert!(decoded
        .chunks_exact(4)
        .any(|s| f32::from_le_bytes(s.try_into().unwrap()).abs() > 0.1));
    let new_control = render_autocut_preview(&MediaTools::discover()?, &b, &no, |_| {})?;
    assert_eq!(decoded, pcm(&tools, &new_control.media.path)?);
    assert_eq!(
        fs::read(&preview_b.media.path)?,
        fs::read(&new_control.media.path)?
    );
    drop(new_control);
    assert_eq!(
        measures(&tools)?.samples,
        reviewed_b.grid().samples,
        "successful review evicts the stale entry for the bound path"
    );
    let pts = probe(
        &tools,
        &preview_b.media.path,
        &[
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=time_base:frame=best_effort_timestamp",
        ],
    )?;
    assert_eq!(pts["streams"][0]["time_base"], "1/24");
    let ticks: Vec<_> = pts["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["best_effort_timestamp"].as_u64().unwrap())
        .collect();
    assert_eq!(ticks, (0..204).collect::<Vec<_>>());

    let mut revised = b.clone();
    revised.audio[0].gain = 0.5;
    assert!(preview_b
        .save_branch(&store, "Same paths, changed authored mix", &revised)
        .unwrap_err()
        .to_string()
        .contains("Монтаж изменился"));
    let mut alias = b.clone();
    alias.audio[0].path = root.join(".").join(sound.file_name().unwrap());
    assert_ne!(alias.audio[0].path.as_os_str(), sound.as_os_str());
    assert!(
        render_reviewed_autocut_preview(&tools, &alias, &reviewed_b, &no, |_| panic!(
            "wrong raw locator"
        ))
        .unwrap_err()
        .downcast_ref::<AutoCutSourceChanged>()
        .is_some()
    );
    let mut double = b.clone();
    double.audio.push(b.audio[0].clone());
    assert!(
        render_reviewed_autocut_preview(&tools, &double, &reviewed_b, &no, |_| panic!(
            "two soundtracks"
        ))
        .unwrap_err()
        .to_string()
        .contains("один исходный звук")
    );
    check_no_pending(&store, 1)?;

    let assessed_branch = preview_b.save_branch(&store, "Reviewed B", &b)?;
    assert_eq!(store.load(assessed_branch.id)?.1, b);
    // These are deliberate project markers, not A's retired measurement. The
    // exact authored marker plan remains available even using B's current file.
    let manual_again = confirm_project_markers(&cut, AUDIO_ID, PROGRAM_IN, PROGRAM_OUT)?;
    assert_eq!(manual_again, manual);
    let manual_draft = plan(&manual_again)?.timeline;
    assert_eq!(
        manual_draft.audio[0].in_ms,
        811 + (authored[0] + 24) / 48 - 1_373
    );
    assert_eq!(manual_draft.duration_ms(), 8_500);
    let manual_preview = render_autocut_preview(&tools, &manual_draft, &no, |_| {})?;
    let deliberate_branch =
        manual_preview.save_branch(&store, "Deliberately authored marks", &manual_draft)?;
    assert_eq!(store.load(deliberate_branch.id)?.1, manual_draft);
    check_no_pending(&store, 3)?;
    // Replace while the real compositor is returning progress, after input
    // was opened but before the candidate authority can be handed back.
    let during_render = root.join("Same bytes B with a new identity.mov");
    fs::copy(&sound, &during_render)?;
    let mut changed_during_render = false;
    let error = render_reviewed_autocut_preview(&tools, &b, &reviewed_b, &no, |progress| {
        assert!(progress < 1.0, "stale work must not report ready");
        if !changed_during_render && progress > 0.9 {
            replace_same_metadata(&sound, &during_render).unwrap();
            changed_during_render = true;
        }
    })
    .unwrap_err();
    assert!(changed_during_render && error.downcast_ref::<AutoCutSourceChanged>().is_some());
    check_no_pending(&store, 3)?;
    assert_eq!(fs::read(&initial_file)?, initial_bytes);
    assert_eq!(fs::read(&canonical)?, project_bytes);
    assert_eq!(Timeline::load(&canonical)?, cut);
    Ok(())
}
