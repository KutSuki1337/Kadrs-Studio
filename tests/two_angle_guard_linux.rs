//! Test exact guarded authoring, separately from the multi-rate physical export
//! suite. Actual 24p camera files are tiny and never part of the checkout.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    grade::ColorGrade,
    media::{command, MediaTools},
    model::{Clip, Media},
    native_v1::{NativeClip, NativeSpan, NativeV1},
    three_point::{OverwriteOutcome, OverwritePlan},
    three_point_source::SourceProof,
    timeline::{AudioClip, Timeline, TrackKind},
    track_locks::Lane,
};
use serde_json::Value;
use std::{
    fs::{self, File, FileTimes},
    os::unix::fs::MetadataExt,
    path::Path,
    process::Command,
    sync::atomic::AtomicBool,
};

const FPS: u32 = 24;
const A: u64 = 40;
const MASTER: u64 = 99;
const ANGLE: (u64, u64, u64, u64) = (29, 41, 20, 26);

fn setup(media: &Media) -> Result<Timeline> {
    let mut cut = Timeline::default();
    (cut.base.width, cut.base.height, cut.base.fps) = (96, 64, FPS);
    cut.base.clips.push(Clip {
        id: A,
        media: media.clone(),
        in_ms: 0,
        out_ms: media.duration_ms,
        volume: 0.0,
        blur_frames: 0,
    });
    let precise = NativeV1 {
        fps: FPS,
        clips: vec![NativeClip {
            id: A,
            gap: 6,
            source_in: 9,
            source_out: 42,
        }],
    };
    precise.apply_projection(&mut cut)?;
    cut.native_v1 = Some(precise);
    cut.audio.push(AudioClip {
        id: MASTER,
        path: media.path.clone(),
        source_duration_ms: media.duration_ms,
        in_ms: 175,
        out_ms: 1_650,
        start_ms: 50,
        gain: 0.73,
        track: 0,
    });
    cut.set_edit_lock(Lane::Audio(0), true)?;
    cut.validate()?;
    Ok(cut)
}

fn plan(cut: &Timeline, other: &Media) -> Result<OverwritePlan> {
    let (pa, sb, b_in, b_out) = ANGLE;
    OverwritePlan::new_angle(cut, A, other, pa, sb, b_in, b_out)
}

fn assert_no_plan(cut: &Timeline, other: &Media, reason: &str) -> Result<()> {
    let snapshot = serde_json::to_vec(cut)?;
    assert!(
        plan(cut, other).is_err(),
        "unexpected authorization: {reason}"
    );
    assert_eq!(
        serde_json::to_vec(cut)?,
        snapshot,
        "{reason}: authored state"
    );
    Ok(())
}

#[test]
fn signed_ordinal_mapping_and_exclusive_bounds_keep_the_protected_audio_contract() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let a = Media {
        path: temp.path().join("Camera A.mov"),
        duration_ms: 2_000,
        has_audio: true,
    };
    let b = Media {
        path: temp.path().join("Camera B.mov"),
        duration_ms: 1_959, // The physical variant has 47 pictures at 24/1.
        has_audio: true,
    };
    let cut = setup(&a)?;
    let snapshot = serde_json::to_vec(&cut)?;
    let reviewed = plan(&cut, &b)?;
    assert_eq!(reviewed.target_range(), 6..39);
    assert_eq!(reviewed.source_range(), 20..26);
    assert_eq!(reviewed.program_range(), 8..14); // 29 + [20,26) - 41
    assert_eq!(reviewed.fps(), FPS);
    assert_eq!(reviewed.target_media(), &a);
    assert_eq!(reviewed.incoming_media(), &b);
    // Both anchors are real ordinals but neither is in its selected switch
    // window. In particular PA-SB is negative; don't subtract it unsigned.
    assert!(!reviewed.program_range().contains(&ANGLE.0));
    assert!(!reviewed.source_range().contains(&ANGLE.1));
    let eof = OverwritePlan::new_angle(&cut, A, &b, 31, 46, 44, 47)?;
    assert_eq!(eof.source_range(), 44..47);
    assert_eq!(eof.program_range(), 29..32);

    for (reason, pa, sb, b_in, b_out) in [
        ("negative Program start, not a u64 wrap", 7, 40, 20, 26),
        ("mapped IN exactly at A begin", 27, 41, 20, 26),
        ("mapped OUT exactly at A end", 30, 21, 24, 30),
        ("mapped range before A, no clipping", 26, 41, 20, 26),
        ("mapped range after A, no clipping", 38, 1, 21, 26),
        ("PA outside A although the mapped range fits", 5, 6, 12, 18),
        (
            "PA at exclusive A OUT although mapped range fits",
            39,
            43,
            12,
            18,
        ),
        (
            "B anchor at physical EOF despite ceil ms duration",
            35,
            47,
            20,
            26,
        ),
        ("B OUT beyond physical EOF", 31, 46, 44, 48),
        ("empty Source edit", 29, 41, 20, 20),
        ("reversed Source edit", 29, 41, 26, 20),
        ("unrepresentable Program clock", u64::MAX, 41, 20, 26),
        ("unrepresentable Source clock", 29, u64::MAX, 20, 26),
        ("unrepresentable Source window", 29, 41, 20, u64::MAX),
    ] {
        assert!(
            OverwritePlan::new_angle(&cut, A, &b, pa, sb, b_in, b_out).is_err(),
            "{reason}"
        );
    }
    assert!(OverwritePlan::new_angle(&cut, MASTER, &b, 29, 41, 20, 26).is_err());
    assert_no_plan(&cut, &a, "incoming is the exact same path")?;
    let not_local = Media {
        path: "not-an-import.mov".into(),
        ..b.clone()
    };
    assert_no_plan(&cut, &not_local, "only a local absolute incoming locator")?;
    assert_eq!(serde_json::to_vec(&cut)?, snapshot);

    let mut exact_cover = cut.clone();
    exact_cover.audio[0].start_ms = 333;
    exact_cover.audio[0].in_ms = 80;
    exact_cover.audio[0].out_ms = 331;
    // 333 <= 8/24s, and 584 >= 14/24s. Neither boundary of
    // the true Program edit is itself an integral millisecond.
    assert_eq!(plan(&exact_cover, &b)?.program_range(), 8..14);
    let mut late = exact_cover.clone();
    late.audio[0].start_ms = 334;
    assert_no_plan(&late, &b, "A1 starts after Program #8 by 2/3 ms")?;
    let mut short = exact_cover;
    short.audio[0].out_ms = 330;
    assert_no_plan(&short, &b, "A1 ends before Program #14 by 1/3 ms")?;

    for why in [
        "unlocked A1",
        "muted A1 track",
        "silent A1 clip",
        "A2 is not A1",
        "foreign audio path",
        "equivalent Path but different raw spelling",
        "source A still audible on V1",
        "embedded A not present",
        "ordinary V1 not opted into Native",
        "locked V1",
        "sync-locked A1",
        "another audio clip",
        "authored target grade",
    ] {
        let mut denied = cut.clone();
        match why {
            "unlocked A1" => denied.set_edit_lock(Lane::Audio(0), false)?,
            "muted A1 track" => denied.set_track_enabled(TrackKind::Audio, 0, false)?,
            "silent A1 clip" => denied.audio[0].gain = 0.0,
            "A2 is not A1" => denied.audio[0].track = 1,
            "foreign audio path" => denied.audio[0].path = b.path.clone(),
            "equivalent Path but different raw spelling" => {
                let alias = temp.path().join("./Camera A.mov");
                assert_eq!(alias, a.path);
                assert_ne!(alias.as_os_str(), a.path.as_os_str());
                denied.audio[0].path = alias;
            }
            "source A still audible on V1" => denied.base.clips[0].volume = 0.01,
            "embedded A not present" => denied.base.clips[0].media.has_audio = false,
            "ordinary V1 not opted into Native" => denied.native_v1 = None,
            "locked V1" => denied.set_edit_lock(Lane::V1, true)?,
            "sync-locked A1" => denied.set_sync_lock(0, true)?,
            "another audio clip" => denied.audio.push(AudioClip {
                id: MASTER + 1,
                track: 1,
                ..denied.audio[0].clone()
            }),
            "authored target grade" => {
                denied.color_grades.insert(
                    A,
                    ColorGrade {
                        contrast: 1.15,
                        ..Default::default()
                    },
                );
            }
            _ => unreachable!(),
        }
        denied
            .validate()
            .with_context(|| format!("negative case must itself be a valid project: {why}"))?;
        assert_no_plan(&denied, &b, why)?;
    }
    Ok(())
}

fn checked(command: &mut Command) -> Result<Vec<u8>> {
    let o = command
        .output()
        .with_context(|| format!("launch {command:?}"))?;
    ensure!(
        o.status.success(),
        "run {command:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    Ok(o.stdout)
}

fn movie(
    tools: &MediaTools,
    into: &Path,
    fps: u32,
    frames: u32,
    tone: u32,
    jitter: bool,
) -> Result<Media> {
    let pattern = if tone == 431 { "testsrc2" } else { "smptebars" };
    let timing = if jitter {
        // Keep first, last and total nominal cadence, but physically disturb
        // ordinal #15 by a quarter frame; no encoder repeat/interpolation.
        "setsar=1,settb=1/24000,setpts=N*1000+250*eq(N\\,15)"
    } else {
        "setsar=1,settb=1/24000"
    };
    let source_seconds = f64::from(frames) / f64::from(fps);
    checked(
        command(tools.ffmpeg())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-filter_threads",
                "1",
                "-f",
                "lavfi",
                "-i",
                &format!("{pattern}=s=96x64:r={fps}:d={source_seconds:.9}"),
                "-f",
                "lavfi",
                "-i",
                &format!(
                    "aevalsrc=0.22*sin(2*PI*{tone}*t)|0.1*sin(2*PI*{}*t):s=48000:d=2:c=stereo",
                    tone + 137
                ),
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-frames:v",
                &frames.to_string(),
                "-vf",
                timing,
                "-fps_mode",
                "passthrough",
                "-enc_time_base",
                "1:24000",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-qp",
                "0",
                "-pix_fmt",
                "yuv420p",
                "-threads:v",
                "1",
                "-bf",
                "0",
                "-video_track_timescale",
                "24000",
                "-c:a",
                "pcm_s16le",
            ])
            .arg(into),
    )?;
    tools.probe(into)
}

fn physical_pts(
    tools: &MediaTools,
    media: &Media,
    fps: u32,
    length: usize,
    jitter: bool,
) -> Result<()> {
    let sibling = tools.ffmpeg().with_file_name("ffprobe");
    let probe = if sibling.is_file() {
        sibling.as_path()
    } else {
        Path::new("ffprobe")
    };
    let output: Value = serde_json::from_slice(&checked(
        command(probe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_frames",
                "-show_streams",
                "-show_entries",
                "stream=time_base,r_frame_rate,avg_frame_rate:frame=pts",
                "-of",
                "json",
            ])
            .arg(&media.path),
    )?)?;
    assert_eq!(output["streams"][0]["time_base"], "1/24000");
    let observed = output["frames"].as_array().context("decoded video PTS")?;
    assert_eq!(observed.len(), length);
    for (n, frame) in observed.iter().enumerate() {
        let expected = n as u64 * 24_000 / u64::from(fps) + if jitter && n == 15 { 250 } else { 0 };
        assert_eq!(
            frame["pts"].as_u64(),
            Some(expected),
            "physical video picture {n}"
        );
    }
    Ok(())
}

fn pcm_prefix(tools: &MediaTools, media: &Media) -> Result<Vec<u8>> {
    let pcm = checked(
        command(tools.ffmpeg())
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(&media.path)
            .args([
                "-map",
                "0:a:0",
                "-t",
                "0.1",
                "-ac",
                "2",
                "-ar",
                "48000",
                "-c:a",
                "pcm_s16le",
                "-f",
                "s16le",
                "pipe:1",
            ]),
    )?;
    assert!(pcm.len() == 4_800 * 4 && pcm.iter().any(|&v| v != 0));
    Ok(pcm)
}

fn substitute_same_bytes(path: &Path) -> Result<()> {
    let original = fs::metadata(path)?;
    let retired = path.with_extension("withheld-original");
    fs::rename(path, &retired)?;
    fs::copy(&retired, path)?;
    File::open(path)?.set_times(FileTimes::new().set_modified(original.modified()?))?;
    let active = fs::metadata(path)?;
    assert_ne!(active.ino(), original.ino());
    assert_eq!(active.len(), original.len());
    assert_eq!(active.modified()?, original.modified()?);
    assert_eq!(fs::read(path)?, fs::read(&retired)?);
    Ok(())
}

fn must_not_apply(
    p: &OverwritePlan,
    cut: &Timeline,
    incoming: &SourceProof,
    target: &SourceProof,
    case: &str,
) -> Result<()> {
    let mut run = cut.clone();
    let before = serde_json::to_vec(&run)?;
    assert!(p.apply(&mut run, incoming, target).is_err(), "{case}");
    assert_eq!(
        serde_json::to_vec(&run)?,
        before,
        "{case}: partial mutation"
    );
    Ok(())
}

#[test]
fn real_sound_picture_witnesses_are_fenced_before_the_only_angle_commit() -> Result<()> {
    let tools = MediaTools::discover().context("FFmpeg/ffprobe for native two-angle guard")?;
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let cancel = AtomicBool::new(false);
    let a = movie(&tools, &dir.join("Camera A.mov"), 24, 48, 431, false)?;
    let b = movie(
        &tools,
        &dir.join("Camera B fractional EOF.mov"),
        24,
        47,
        1_183,
        false,
    )?;
    assert_eq!((a.duration_ms, b.duration_ms), (2_000, 1_959));
    assert!(a.has_audio && b.has_audio);
    assert_ne!(pcm_prefix(&tools, &a)?, pcm_prefix(&tools, &b)?);
    physical_pts(&tools, &a, 24, 48, false)?;
    physical_pts(&tools, &b, 24, 47, false)?;
    let before = setup(&a)?;
    let project = dir.join("actual native.kadrs");
    before.save(&project)?;
    let original_project = fs::read(&project)?;
    assert_eq!(Timeline::load(&project)?, before);
    let p = plan(&before, &b)?;
    let proof_a = SourceProof::verify(&tools, &a, 24, &cancel)?;
    let proof_b = SourceProof::verify(&tools, &b, 24, &cancel)?;
    assert_eq!(proof_a.frame_count(), 48);
    assert_eq!(proof_b.frame_count(), 47);
    let source_anchor = proof_b.read_frame(&tools, 41, &cancel)?;
    assert_eq!(source_anchor.ordinal, 41);
    assert_eq!(
        source_anchor.pts * i64::from(source_anchor.tb_num) * 24,
        41 * i64::from(source_anchor.tb_den)
    );
    assert_eq!((source_anchor.width, source_anchor.height), (96, 64));
    assert!(proof_b.read_frame(&tools, 47, &cancel).is_err());

    let mut changed = before.clone();
    changed.audio[0].gain = 0.74; // Still a valid protected master when freshly checked.
    assert!(plan(&changed, &b).is_ok());
    must_not_apply(
        &p,
        &changed,
        &proof_b,
        &proof_a,
        "stale after authored audio change",
    )?;
    must_not_apply(
        &p,
        &before,
        &proof_a,
        &proof_b,
        "surreptitiously swapped original receipts",
    )?;
    let mut locked = before.clone();
    locked.set_edit_lock(Lane::V1, true)?;
    must_not_apply(
        &p,
        &locked,
        &proof_b,
        &proof_a,
        "V1 locked after creating Review",
    )?;
    let mut no_lock = before.clone();
    no_lock.set_edit_lock(Lane::Audio(0), false)?;
    must_not_apply(
        &p,
        &no_lock,
        &proof_b,
        &proof_a,
        "A1 unlocked after creating Review",
    )?;

    // Actual old Overwrite on the same Native project still uses the
    // ordinary replacement's unity volume; angle has deliberately separate
    // math/authorization and never plays B's independent embedded sound.
    let mut old = before.clone();
    let ordinary = OverwritePlan::new(&before, A, &b, 20, 26, 8)?;
    let expected = OverwriteOutcome {
        left_id: A,
        replacement_id: MASTER + 1,
        right_id: MASTER + 2,
    };
    assert_eq!(ordinary.apply(&mut old, &proof_b, &proof_a)?, expected);
    assert_eq!(old.base.clips[1].volume, 1.0);

    let mut committed = before.clone();
    assert_eq!(p.apply(&mut committed, &proof_b, &proof_a)?, expected);
    assert_eq!(committed.audio, before.audio);
    assert_eq!(committed.audio_tracks, before.audio_tracks);
    assert_eq!(committed.track_locks, before.track_locks);
    assert_eq!(committed.duration_ms(), before.duration_ms());
    assert!(committed.detached_audio.is_empty());
    assert_eq!(
        committed.native_v1.as_ref().unwrap().spans()?,
        [
            NativeSpan {
                id: A,
                start: 6,
                end: 8,
                source_in: 9,
                source_out: 11
            },
            NativeSpan {
                id: MASTER + 1,
                start: 8,
                end: 14,
                source_in: 20,
                source_out: 26
            },
            NativeSpan {
                id: MASTER + 2,
                start: 14,
                end: 39,
                source_in: 17,
                source_out: 42
            },
        ]
    );
    assert_eq!(committed.base.clips[0].media, a);
    assert_eq!(committed.base.clips[1].media, b);
    assert_eq!(committed.base.clips[2].media, a);
    assert!(committed.base.clips.iter().all(|clip| clip.volume == 0.0));
    must_not_apply(
        &p,
        &committed,
        &proof_b,
        &proof_a,
        "old Review cannot apply twice",
    )?;
    assert_eq!(
        fs::read(&project)?,
        original_project,
        "Review/Apply is not Save"
    );
    assert_eq!(Timeline::load(&project)?, before);

    let mut eof_commit = before.clone();
    let eof = OverwritePlan::new_angle(&before, A, &b, 31, 46, 44, 47)?;
    assert_eq!(eof.apply(&mut eof_commit, &proof_b, &proof_a)?, expected);
    assert_eq!(
        eof_commit.native_v1.as_ref().unwrap().spans()?[1].source_out,
        47
    );

    let malformed = Media {
        path: dir.join("unreadable media body.mov"),
        ..b.clone()
    };
    fs::write(
        &malformed.path,
        b"This small text fixture is not a video.\n",
    )?;
    assert!(SourceProof::verify(&tools, &malformed, 24, &cancel).is_err());
    if let Ok(only_syntax) = plan(&before, &malformed) {
        must_not_apply(
            &only_syntax,
            &before,
            &proof_b,
            &proof_a,
            "known B receipt cannot authorize a malformed path",
        )?;
    }
    let wrong_rate = movie(&tools, &dir.join("Real 30p.mov"), 30, 48, 559, false)?;
    physical_pts(&tools, &wrong_rate, 30, 48, false)?;
    assert!(SourceProof::verify(&tools, &wrong_rate, 24, &cancel).is_err());
    let vfr = movie(
        &tools,
        &dir.join("One real VFR jitter.mov"),
        24,
        48,
        661,
        true,
    )?;
    physical_pts(&tools, &vfr, 24, 48, true)?;
    assert!(SourceProof::verify(&tools, &vfr, 24, &cancel).is_err());

    substitute_same_bytes(&b.path)?;
    must_not_apply(
        &p,
        &before,
        &proof_b,
        &proof_a,
        "B replaced by identical bytes and mtime",
    )?;
    let new_b = SourceProof::verify(&tools, &b, 24, &cancel)?;
    substitute_same_bytes(&a.path)?;
    must_not_apply(
        &p,
        &before,
        &new_b,
        &proof_a,
        "A/A1 original replaced by identical bytes and mtime",
    )?;

    let alias = dir.join("Other name of the same A original.mov");
    fs::hard_link(&a.path, &alias)?;
    let alias = tools.probe(&alias)?;
    let fresh_a = SourceProof::verify(&tools, &a, 24, &cancel)?;
    let same_a = SourceProof::verify(&tools, &alias, 24, &cancel)?;
    assert!(same_a.same_file(&fresh_a)?);
    if let Ok(looks_distinct) = plan(&before, &alias) {
        must_not_apply(
            &looks_distinct,
            &before,
            &same_a,
            &fresh_a,
            "different spelling cannot authorize a hardlink to A",
        )?;
    }
    assert_eq!(fs::read(&project)?, original_project);
    Ok(())
}
