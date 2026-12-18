//! QA-only model and Portable certificate for the exact .79 Linux product.
//! No full-size Program render here. Physical fixtures for the opt-in case
//! are the independently generated sources from the companion oracle.
#![cfg(target_os = "linux")]

#[path = "support/native_portable_1440_state.rs"]
mod state;

use anyhow::{ensure, Context, Result};
use kadrs::{
    catalog_portable::{verify_portable_copy, write_portable_copy},
    media::{command, MediaTools},
    model::Media,
    native_v1::project_ms,
    precision_edit::{plan_native, Operation},
    recovery::{RecoverySource, RecoveryStore},
    three_point_source::SourceProof,
    timeline::{AudioClip, Timeline},
    track_locks::{authorize_edit, Lane},
};
use serde_json::Value;
use std::{
    env, fs,
    io::{BufReader, Read},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

#[test]
fn native_portable_model_first_slip_does_not_accumulate_clock_or_change_a1() -> Result<()> {
    // Abstract local locators only. A real selected stream is never inferred
    // from these test labels; use the ignored physical fixture job below.
    let folder = tempfile::tempdir()?;
    let mut before = Timeline::default();
    before.base.width = state::WIDTH;
    before.base.height = state::HEIGHT;
    before.base.fps = state::FPS;
    let nominal = Media {
        path: folder.path().join("Scope-only video.mp4"),
        duration_ms: 1500,
        has_audio: false,
    };
    for (i, [start, end]) in state::BASE_SOURCE.into_iter().enumerate() {
        before.append_video(nominal.clone())?;
        before.trim_video(
            i,
            project_ms(state::FPS, start)?,
            project_ms(state::FPS, end)?,
        )?;
    }
    before.audio.push(AudioClip {
        id: before.fresh_id()?,
        path: folder.path().join("Scope-only A1.wav"),
        source_duration_ms: 2_000,
        in_ms: 200,
        out_ms: 1_100,
        start_ms: 50,
        gain: 0.75,
        track: 0,
    });
    let committed = state::slip(&before)?;
    ensure!(
        committed.base.clips[0] == before.base.clips[0]
            && committed.base.clips[2] == before.base.clips[2]
            && committed.audio == before.audio
            && committed.video_spans() == before.video_spans()
    );
    let back = plan_native(&committed, state::MIDDLE_ID, Operation::Slip, -1, false)?
        .context("inverse edit")?
        .timeline;
    ensure!(back.base == before.base && back.audio == before.audio);
    let next = plan_native(&back, state::MIDDLE_ID, Operation::Slip, 1, false)?
        .context("retry exact edit")?
        .timeline;
    ensure!(next == committed);
    let mut locked = before.clone();
    locked.set_edit_lock(Lane::V1, true)?;
    let frozen = locked.clone();
    ensure!(state::slip(&locked).is_err() && locked == frozen);
    ensure!(authorize_edit(&locked, &committed).is_err());
    Ok(())
}

#[test]
#[ignore = "requires KADRS_NATIVE_1440_FIXTURES and a temporary directory with enough free space; no export"]
fn native_portable_real_cfr120_sources_move_dedupe_and_late_guards() -> Result<()> {
    let source_dir = PathBuf::from(
        env::var_os("KADRS_NATIVE_1440_FIXTURES")
            .context("set the independently generated fixture directory")?,
    );
    let sandbox_root = PathBuf::from(
        env::var_os("KADRS_NATIVE_1440_STATE_TMP").context("set writable tmpfs workspace")?,
    );
    let positive = source_dir.join("Original Native 120.mp4");
    let wrong = source_dir.join("Original Native 60.mp4");
    let audio = source_dir.join("Original A1 stereo.wav");
    let tools = MediaTools::discover()?;
    let cancel = AtomicBool::new(false);
    probe_video_fixture(&tools, &positive, 120, 180)?;
    probe_video_fixture(&tools, &wrong, 60, 60)?;
    let a = ffprobe_one(
        &tools,
        &audio,
        "a:0",
        "codec_name,sample_rate,channels,time_base,duration_ts",
    )?;
    ensure!(
        a["codec_name"] == "pcm_s16le"
            && a["sample_rate"] == "48000"
            && a["channels"] == 2
            && a["time_base"] == "1/48000"
            && a["duration_ts"] == 96_000
    );

    let test = tempfile::Builder::new()
        .prefix("native-1440-state-")
        .tempdir_in(&sandbox_root)?;
    let own = test.path();
    // Clone only our private roots. W3's shared originals remain intact.
    let video_local = own.join("Свой источник 120.mp4");
    let audio_local = own.join("Свой стерео A1.wav");
    fs::copy(&positive, &video_local)?;
    fs::copy(&audio, &audio_local)?;
    let before = state::base(&tools, &video_local, &audio_local)?;
    let saved = own.join("До Slip.kadrs");
    let anchor = before
        .save_with_recovery_anchor(&saved)?
        .context("original v10 Recovery anchor")?;
    let stable = fs::read(&saved)?;
    ensure!(version(&saved)? == 10 && Timeline::load(&saved)? == before);

    let after = state::slip(&before)?;
    let candidate = own.join("Ожидаемый model-only Slip.kadrs");
    after.save(&candidate)?;
    ensure!(version(&candidate)? == 18 && Timeline::load(&candidate)? == after);
    let mut before_wire: Value = serde_json::from_slice(&stable)?;
    let mut after_wire: Value = serde_json::from_slice(&fs::read(&candidate)?)?;
    before_wire["version"] = 18.into();
    before_wire["timeline"]["base"]["clips"][1]["in_ms"] = 508.into();
    before_wire["timeline"]["base"]["clips"][1]["out_ms"] = 908.into();
    let inserted_sidecar = after_wire["timeline"]
        .as_object_mut()
        .context("timeline object")?
        .remove("native_v1")
        .context("exact Native V1 authority")?;
    ensure!(inserted_sidecar["fps"] == 120);
    ensure!(
        inserted_sidecar["clips"][1]["source_in"] == 61
            && inserted_sidecar["clips"][1]["source_out"] == 109
    );
    ensure!(
        after_wire == before_wire,
        "More than middle trim+sidecar/version changed in serialized project"
    );

    let physical = &before.base.clips[1].media;
    let witness = SourceProof::verify(&tools, physical, state::FPS, &cancel)?;
    ensure!(witness.frame_count() == 180);
    let wrong_witness =
        SourceProof::verify(&tools, &tools.probe(&wrong)?, state::FPS, &cancel).unwrap_err();
    ensure!(
        format!("{wrong_witness:#}").contains("frame")
            || format!("{wrong_witness:#}").contains("VFR"),
        "{wrong_witness:#}"
    );
    assert!(state::base(&tools, &wrong, &audio_local).is_err());
    println!("Actual 1440p60 Native 120 source refusal: {wrong_witness:#}");

    let recovery = RecoveryStore::for_project(&saved)?;
    recovery.snapshot_anchored(&anchor, &after)?;
    let journal = recovery.review(false)?.context("actual journal entry")?;
    ensure!(
        journal.source == RecoverySource::Journal
            && journal.timeline == after
            && recovery.recheck(&journal)?
    );

    let provisional = own.join("Portable до перемещения");
    let receipt = write_portable_copy(&after, &provisional, &cancel)?;
    ensure!(
        receipt.assets == 2,
        "Three references to one source are one Portable entry"
    );
    ensure!(receipt.bytes == fs::metadata(&video_local)?.len() + fs::metadata(&audio_local)?.len());
    ensure!(version(&receipt.project_file)? == 18);
    let manifest = fs::read(&receipt.manifest_file)?;
    let before_portable = fs::read(&receipt.project_file)?;
    ensure!(write_portable_copy(&after, &provisional, &cancel).is_err());
    ensure!(
        manifest == fs::read(&receipt.manifest_file)?
            && before_portable == fs::read(&receipt.project_file)?
    );
    let m: Value = serde_json::from_slice(&manifest)?;
    let portable_wire: Value = serde_json::from_slice(&before_portable)?;
    ensure!(
        m["format"] == "kadrs.portable-directory"
            && m["version"] == 1
            && m["project"] == "Project.kadrs"
            && m["assets"].as_array().context("exact asset entries")?.len() == 2
    );
    let v_paths = (0..3)
        .map(|i| portable_wire["timeline"]["base"]["clips"][i]["media"]["path"].as_str())
        .collect::<Option<Vec<_>>>()
        .context("portable VID references")?;
    let a_path = portable_wire["timeline"]["audio"][0]["path"]
        .as_str()
        .context("portable A1 reference")?;
    ensure!(v_paths.iter().all(|p| *p == v_paths[0]) && v_paths[0] != a_path);
    for rel in [v_paths[0], a_path] {
        let row = m["assets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["path"] == rel)
            .context("listed media")?;
        ensure!(Path::new(rel).starts_with("media") && row["origin"] == "project_input");
        ensure!(row["sha256"].as_str().is_some_and(|s| s.len() == 64));
        ensure!(row["bytes"] == fs::metadata(provisional.join(rel))?.len());
    }

    let moved = own.join("Portable после переноса");
    fs::rename(&provisional, &moved)?;
    let withheld_video = own.join("Original video withheld.mp4");
    let withheld_audio = own.join("Original A1 withheld.wav");
    fs::rename(&video_local, &withheld_video)?;
    fs::rename(&audio_local, &withheld_audio)?;
    ensure!(!video_local.exists() && !audio_local.exists() && !provisional.exists());
    ensure!(
        witness.revalidate(physical).is_err(),
        "A held source at a withdrawn path cannot authorize stale Apply"
    );
    ensure!(fs::read(&saved)? == stable && Timeline::load(&saved)? == before);

    let verified = verify_portable_copy(&moved, &cancel)?;
    let reopened = Timeline::load(&verified.project_file)?;
    ensure!(
        verified.assets == 2
            && verified.bytes == receipt.bytes
            && version(&verified.project_file)? == 18
    );
    ensure!(reopened
        .base
        .clips
        .iter()
        .all(|c| c.media.path == moved.join(v_paths[0])));
    ensure!(reopened.audio[0].path == moved.join(a_path));
    same_bytes(&withheld_video, &moved.join(v_paths[0]))?;
    same_bytes(&withheld_audio, &moved.join(a_path))?;
    let mut remapped = after.clone();
    for clip in &mut remapped.base.clips {
        clip.media.path = moved.join(v_paths[0]);
    }
    remapped.audio[0].path = moved.join(a_path);
    ensure!(reopened == remapped, "Only the four path fields may change");
    let reopened_proof =
        SourceProof::verify(&tools, &reopened.base.clips[1].media, state::FPS, &cancel)?;
    ensure!(reopened_proof.frame_count() == 180);
    reopened_proof.revalidate(&reopened.base.clips[1].media)?;
    let expected_manifest = serde_json::to_string(&m)?;
    println!("Actual manifest after original withdrawal, exact moved validation and streaming bytes: {expected_manifest}");
    println!("PASS physical source gating, ID2 Slip v10→v18 / same A1, immutable original, four remapped refs to TWO byte-identical assets, Recovery/no-clobber/stale/independent relocated physical CFR proof.");
    Ok(())
}

fn version(project: &Path) -> Result<u64> {
    let value: Value = serde_json::from_slice(&fs::read(project)?)?;
    value["version"]
        .as_u64()
        .context("exact project schema tag")
}

fn ffprobe_one(tools: &MediaTools, media: &Path, select: &str, fields: &str) -> Result<Value> {
    let ffprobe = tools.ffmpeg().with_file_name("ffprobe");
    let output = command(&ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            select,
            "-show_entries",
            &format!("stream={fields}"),
            "-of",
            "json",
        ])
        .arg(media)
        .output()?;
    ensure!(
        output.status.success(),
        "Fixture FFprobe: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let v: Value = serde_json::from_slice(&output.stdout)?;
    Ok(v["streams"]
        .as_array()
        .filter(|s| s.len() == 1)
        .context("one selected stream")?[0]
        .clone())
}

fn probe_video_fixture(tools: &MediaTools, path: &Path, fps: u32, frames: u64) -> Result<()> {
    let v = ffprobe_one(
        tools, path, "v:0",
        "codec_name,width,height,pix_fmt,field_order,color_range,color_space,color_transfer,color_primaries,r_frame_rate,start_pts,nb_frames",
    )?;
    ensure!(
        v["codec_name"] == "h264"
            && v["width"] == state::WIDTH
            && v["height"] == state::HEIGHT
            && v["pix_fmt"] == "yuv420p"
            && v["field_order"] == "progressive"
            && v["start_pts"] == 0
            && v["r_frame_rate"] == format!("{fps}/1")
            && v["nb_frames"] == frames.to_string()
            && v["color_range"] == "tv"
            && v["color_space"] == "bt709"
            && (v["color_transfer"].is_null() || v["color_transfer"] == "bt709")
            && (v["color_primaries"].is_null() || v["color_primaries"] == "bt709"),
        "{v}"
    );
    // The procedural SDR fixture has real limited-range 709 matrix,
    // but an omitted TRC/primaries tag is not a certified explicit tag.
    println!("Actual physical {fps}p fixture stream: {v}");
    Ok(())
}

fn same_bytes(a: &Path, b: &Path) -> Result<()> {
    let mut len = fs::metadata(a)?.len();
    ensure!(fs::metadata(b)?.len() == len);
    let mut a = BufReader::new(fs::File::open(a)?);
    let mut b = BufReader::new(fs::File::open(b)?);
    let mut aa = [0; 64 * 1024];
    let mut bb = [0; 64 * 1024];
    while len != 0 {
        let count = len.min(aa.len() as u64) as usize;
        a.read_exact(&mut aa[..count])?;
        b.read_exact(&mut bb[..count])?;
        ensure!(aa[..count] == bb[..count], "Portable bytes changed");
        len -= count as u64;
    }
    ensure!(a.read(&mut aa[..1])? == 0 && b.read(&mut bb[..1])? == 0);
    Ok(())
}
