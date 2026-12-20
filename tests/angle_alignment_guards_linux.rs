//! Independent v63 authoring/authority checks with two genuine CFR originals.
//! Render/Portable and additional rates are covered by the separate oracle.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    angle_alignment::{clear, source_for_anchor, AlignPlan, AlignReview},
    catalog_assets::sha256_hex,
    media::{command, MediaTools},
    model::{Clip, Media},
    motion_dna::{
        MotionBinding, MotionProfile, MotionQuality, MotionSample, MotionSimilarity,
        MotionSourceClock, SimilaritySample,
    },
    native_v1::{NativeClip, NativeV1},
    three_point::OverwritePlan,
    three_point_source::SourceProof,
    timeline::{AudioClip, Overlay, Timeline, TrackKind},
    track_locks::Lane,
};
use serde_json::{json, Value};
use std::{
    fs::{self, File, FileTimes, OpenOptions},
    io::{Seek, SeekFrom, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    process::Command,
    sync::atomic::AtomicBool,
};

const FPS: u32 = 24;
const LEFT: u64 = 10;
const A1: u64 = 90;
const MIDDLE: u64 = 91;
const RIGHT: u64 = 92;
static RUN: AtomicBool = AtomicBool::new(false);
static CANCEL: AtomicBool = AtomicBool::new(true);

fn checked(c: &mut Command) -> Result<Vec<u8>> {
    let output = c.output().with_context(|| format!("run {c:?}"))?;
    ensure!(
        output.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn original(tools: &MediaTools, dst: &Path, is_b: bool) -> Result<Media> {
    let transform = if is_b { "hflip,setsar=1" } else { "setsar=1" };
    let (left, right) = if is_b { (997, 1213) } else { (419, 557) };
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
                "testsrc2=s=96x64:r=24:d=2",
                "-f",
                "lavfi",
                "-i",
                &format!(
                    "aevalsrc=0.25*sin(2*PI*{left}*t)|0.1*sin(2*PI*{right}*t):s=48000:d=2:c=stereo"
                ),
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-vf",
                transform,
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-qp",
                "0",
                "-bf",
                "0",
                "-threads:v",
                "1",
                "-pix_fmt",
                "yuv420p",
                "-video_track_timescale",
                "24000",
                "-c:a",
                "pcm_s16le",
            ])
            .arg(dst),
    )?;
    if is_b {
        // Legal QuickTime free space. Later vary exactly one padding byte
        // without changing a decoded frame, stream selection, or duration.
        let mut f = OpenOptions::new().append(true).open(dst)?;
        f.write_all(b"\0\0\0\x10freeguard-v1")?;
    }
    let media = tools.probe(dst)?;
    assert!(media.has_audio);
    assert_eq!(media.duration_ms, 2_000);
    Ok(media)
}

fn v19_triplet(tools: &MediaTools, a: &Media, b: &Media) -> Result<Timeline> {
    let mut cut = Timeline::default();
    (cut.base.width, cut.base.height, cut.base.fps) = (96, 64, FPS);
    cut.base.clips.push(Clip {
        id: LEFT,
        media: a.clone(),
        in_ms: 0,
        out_ms: a.duration_ms,
        volume: 0.0,
        blur_frames: 0,
    });
    let precise = NativeV1 {
        fps: FPS,
        clips: vec![NativeClip {
            id: LEFT,
            gap: 0,
            source_in: 6,
            source_out: 42,
        }],
    };
    precise.apply_projection(&mut cut)?;
    cut.native_v1 = Some(precise);
    cut.audio.push(AudioClip {
        id: A1,
        path: a.path.clone(),
        source_duration_ms: a.duration_ms,
        in_ms: 200,
        out_ms: 1_600,
        start_ms: 0,
        gain: 0.61,
        track: 0,
    });
    cut.set_edit_lock(Lane::Audio(0), true)?;
    cut.validate()?;

    let older = OverwritePlan::new_angle(&cut, LEFT, b, 23, 30, 18, 24)?;
    assert_eq!(older.program_range(), 11..17); // 23 + [18,24) - 30
    let proof_a = SourceProof::verify(tools, a, FPS, &RUN)?;
    let proof_b = SourceProof::verify(tools, b, FPS, &RUN)?;
    assert_eq!((proof_a.frame_count(), proof_b.frame_count()), (48, 48));
    let outcome = older.apply(&mut cut, &proof_b, &proof_a)?;
    assert_eq!(
        (outcome.left_id, outcome.replacement_id, outcome.right_id),
        (LEFT, MIDDLE, RIGHT)
    );
    assert!(
        cut.angle_alignment().is_none(),
        "#29 Switch must still be unbound"
    );
    Ok(cut)
}

fn save(cut: &Timeline, path: &Path) -> Result<(Vec<u8>, Value)> {
    cut.save(path)?;
    let bytes = fs::read(path)?;
    let wire = serde_json::from_slice(&bytes)?;
    Ok((bytes, wire))
}

fn reject_wire(path: &Path, candidate: &Value, why: &str) -> Result<()> {
    reject_raw(path, &serde_json::to_string(candidate)?, why)
}

fn reject_raw(path: &Path, candidate: &str, why: &str) -> Result<()> {
    fs::write(path, candidate)?;
    assert!(Timeline::load(path).is_err(), "forged v63 accepted: {why}");
    assert_eq!(
        fs::read(path)?,
        candidate.as_bytes(),
        "load must not repair or write"
    );
    Ok(())
}

fn pace_v62(a: &Media, b: &Media) -> Result<Timeline> {
    // Genuine independent old schema, not a v19 file relabelled to 62.
    let mut cut = Timeline::default();
    (cut.base.width, cut.base.height, cut.base.fps) = (96, 64, FPS);
    cut.append_video(a.clone())?;
    let id = cut.fresh_id()?;
    cut.overlays.push(Overlay {
        id,
        media: b.clone(),
        in_ms: 0,
        out_ms: 750,
        start_ms: 250,
        x: 0.25,
        y: 0.25,
        width: 0.4,
        opacity: 1.0,
    });
    let profile = MotionProfile {
        samples: [
            (0, 0.0, MotionQuality::Anchor, 1.0),
            (100, 0.13, MotionQuality::Measured, 0.82),
            (666, 0.22, MotionQuality::Measured, 0.75),
        ]
        .into_iter()
        .map(|(at_ms, x, quality, confidence)| MotionSample {
            at_ms,
            x,
            y: x * 0.5,
            confidence,
            quality,
        })
        .collect(),
        similarity: Some(MotionSimilarity {
            samples: [(0.0, 0.0), (0.1, -8.0), (0.2, 14.0)]
                .into_iter()
                .map(|(log2_zoom, roll_deg)| SimilaritySample {
                    log2_zoom,
                    roll_deg,
                })
                .collect(),
            translation_enabled: true,
            zoom_enabled: true,
            roll_enabled: true,
            source_clock: Some(MotionSourceClock {
                time_base_num: 1,
                time_base_den: 100_000,
                first_pts: 317,
                ticks: vec![0, 9_970, 66_613],
            }),
        }),
    };
    cut.set_motion_binding_with_pacing(
        id,
        Some(MotionBinding {
            profile,
            strength: 1.0,
        }),
        true,
    )?;
    Ok(cut)
}

fn bad_wire_matrix(dir: &Path, wire: &Value, legacy: &Value, a: &Media, b: &Media) -> Result<()> {
    let record = &wire["timeline"]["angle_alignment"];
    let bad = dir.join("Bad bound project.kadrs");
    for (name, value) in [
        ("null record", Value::Null),
        ("empty record", json!({})),
        ("boolean record", json!(false)),
        ("oversized scalar", json!(u64::MAX)),
    ] {
        let mut v = wire.clone();
        v["timeline"]["angle_alignment"] = value;
        reject_wire(&bad, &v, name)?;
    }
    let mut positional = wire.clone();
    let mut values = Vec::new();
    for key in [
        "left_id",
        "middle_id",
        "right_id",
        "a1_id",
        "fps",
        "program_in",
        "program_out",
        "program_anchor",
        "a_source_anchor",
        "b_source_anchor",
        "a_fingerprint",
        "b_fingerprint",
    ] {
        values.push(record[key].clone());
    }
    positional["timeline"]["angle_alignment"] = Value::Array(values);
    reject_wire(&bad, &positional, "otherwise complete positional object")?;

    for (field, invalid) in [
        ("left_id", json!(MIDDLE)),
        ("middle_id", json!(RIGHT)),
        ("right_id", json!(LEFT)),
        ("a1_id", json!(0)),
        ("fps", json!(30)),
        ("program_in", json!(12)),
        ("program_out", json!(18)),
        ("program_anchor", json!(11)), // A anchor at B's included IN.
        ("a_source_anchor", json!(29)),
        ("b_source_anchor", json!(48)),
        ("b_fingerprint", json!({"bytes":0,"sha256":"0".repeat(64)})),
        (
            "a_fingerprint",
            json!({"bytes":268_435_457,"sha256":"0".repeat(64)}),
        ),
        (
            "a_fingerprint",
            json!({"bytes":512,"sha256":"F".repeat(64)}),
        ),
        ("a_fingerprint", json!({"bytes":512,"sha256":"012345"})),
        (
            "a_fingerprint",
            json!({"bytes":512,"sha256":"0".repeat(64),"path":"outside.mov"}),
        ),
    ] {
        let mut v = wire.clone();
        v["timeline"]["angle_alignment"][field] = invalid;
        reject_wire(&bad, &v, field)?;
    }
    let mut unknown = wire.clone();
    unknown["timeline"]["angle_alignment"]["source_path"] = json!("foreign.mov");
    reject_wire(&bad, &unknown, "extra path inside typed record")?;
    let mut missing = wire.clone();
    missing["timeline"]["angle_alignment"]
        .as_object_mut()
        .unwrap()
        .remove("b_fingerprint");
    reject_wire(&bad, &missing, "missing B identity")?;
    missing = wire.clone();
    missing["timeline"]
        .as_object_mut()
        .unwrap()
        .remove("angle_alignment");
    reject_wire(&bad, &missing, "v63 needs a real binding")?;

    for version in [1, 10, 14, 18, 19, 62, 64] {
        let mut v = wire.clone();
        v["version"] = json!(version);
        reject_wire(&bad, &v, "retagged carrier")?;
    }
    for carrier in [wire, legacy] {
        for site in ["root", "base", "old project"] {
            let mut v = carrier.clone();
            match site {
                "root" => v["angle_alignment"] = Value::Null,
                "base" => v["timeline"]["base"]["angle_alignment"] = record.clone(),
                "old project" => v["project"] = json!({"angle_alignment":record}),
                _ => unreachable!(),
            }
            reject_wire(&bad, &v, site)?;
        }
    }
    let mut old_flat = json!({"version":1,"project": {"width":96,"height":64,"fps":24,"clips":[]}});
    fs::write(&bad, serde_json::to_vec(&old_flat)?)?;
    assert!(Timeline::load(&bad)?.angle_alignment().is_none());
    old_flat["project"]["angle_alignment"] = Value::Null;
    reject_wire(&bad, &old_flat, "old standalone Project field")?;

    let flat = serde_json::to_string(wire)?;
    let record = serde_json::to_string(record)?;
    let old_text = format!("\"angle_alignment\":{record}");
    let duplicated = flat.replacen(&old_text, &format!("{old_text},{old_text}"), 1);
    assert_ne!(duplicated, flat);
    reject_raw(&bad, &duplicated, "two complete AngleBinding keys")?;
    let duplicate_inside = record.replacen('{', "{\"fps\":24,", 1);
    let duplicated = flat.replacen(
        &old_text,
        &format!("\"angle_alignment\":{duplicate_inside}"),
        1,
    );
    assert_ne!(duplicated, flat);
    reject_raw(&bad, &duplicated, "duplicate named field in record")?;

    let modern_legacy = dir.join("Existing source pace.kadrs");
    let paced = pace_v62(a, b)?;
    let (raw62, mut wire62) = save(&paced, &modern_legacy)?;
    assert_eq!(wire62["version"], 62);
    let fresh = Timeline::load(&modern_legacy)?;
    assert_eq!(fresh, paced);
    assert!(fresh.angle_alignment().is_none());
    assert_eq!(save(&fresh, &modern_legacy)?.0, raw62);
    wire62["timeline"]["angle_alignment"] = wire["timeline"]["angle_alignment"].clone();
    reject_wire(
        &bad,
        &wire62,
        "genuine prior v62 with an injected new binding",
    )?;
    assert_eq!(fs::read(&modern_legacy)?, raw62);
    Ok(())
}

fn review_must_not_apply(review: &AlignReview, live: &Timeline, reason: &str) -> Result<()> {
    let mut live = live.clone();
    let before = serde_json::to_vec(&live)?;
    assert!(review.apply(&mut live).is_err(), "{reason}");
    assert_eq!(
        serde_json::to_vec(&live)?,
        before,
        "{reason}: partial mutation"
    );
    Ok(())
}

fn replace_identical_at_locator(path: &Path) -> Result<()> {
    let before = fs::metadata(path)?;
    let retired = path.with_extension("withheld-original");
    fs::rename(path, &retired)?;
    fs::copy(&retired, path)?;
    File::open(path)?.set_times(FileTimes::new().set_modified(before.modified()?))?;
    let after = fs::metadata(path)?;
    assert_ne!(before.ino(), after.ino());
    assert_eq!(before.len(), after.len());
    assert_eq!(before.modified()?, after.modified()?);
    assert_eq!(fs::read(path)?, fs::read(retired)?);
    Ok(())
}

#[test]
fn persisted_scope_and_original_authority_survive_no_implicit_repair_or_write() -> Result<()> {
    let tools = MediaTools::discover().context("FFmpeg/ffprobe for native alignment guard")?;
    let root = tempfile::tempdir()?;
    let dir = root.path();
    let a = original(&tools, &dir.join("Protected original A.mov"), false)?;
    let b = original(&tools, &dir.join("Other original B.mov"), true)?;
    let cut = v19_triplet(&tools, &a, &b)?;
    let old_spans = cut.native_v1.as_ref().unwrap().spans()?;
    assert_eq!(
        (
            old_spans[0].end,
            old_spans[1].start,
            old_spans[1].end,
            old_spans[2].start
        ),
        (11, 11, 17, 17)
    );

    let old_path = dir.join("Before adopting v19.kadrs");
    let (raw19, legacy) = save(&cut, &old_path)?;
    assert_eq!(legacy["version"], 19);
    assert!(legacy["timeline"].get("angle_alignment").is_none());
    let cut = Timeline::load(&old_path)?;
    assert!(cut.angle_alignment().is_none());
    assert_eq!(save(&cut, &old_path)?.0, raw19);
    assert_eq!(source_for_anchor(&cut, MIDDLE, 10)?, &a);
    assert_eq!(source_for_anchor(&cut, MIDDLE, 17)?, &a);
    for inside_b_or_outside_program in [11, 12, 16, 36, u64::MAX] {
        assert!(source_for_anchor(&cut, MIDDLE, inside_b_or_outside_program).is_err());
        assert!(AlignPlan::new(&cut, MIDDLE, inside_b_or_outside_program, 30).is_err());
    }
    for (middle, pa, sb) in [
        (LEFT, 22, 31),
        (RIGHT, 22, 31),
        (MIDDLE, 30, 0),  // signed negative B_IN
        (MIDDLE, 3, 39),  // both anchors valid but B_OUT past exact EOF
        (MIDDLE, 34, 48), // B anchor is EOF although resulting mapped window fits
    ] {
        assert!(AlignPlan::new(&cut, middle, pa, sb).is_err());
    }

    for role in [
        "different A paths",
        "same A and B",
        "broken A continuity",
        "B now audible",
        "unlocked A1",
        "disabled A1",
        "different raw A1 path",
        "short A1",
    ] {
        let mut incompatible = cut.clone();
        match role {
            "different A paths" => incompatible.base.clips[2].media = b.clone(),
            "same A and B" => incompatible.base.clips[1].media = a.clone(),
            "broken A continuity" => {
                let mut native = incompatible.native_v1.take().unwrap();
                native.clips[2].source_in += 1;
                native.clips[2].source_out += 1;
                native.apply_projection(&mut incompatible)?;
                incompatible.native_v1 = Some(native);
            }
            "B now audible" => incompatible.base.clips[1].volume = 0.2,
            "unlocked A1" => incompatible.set_edit_lock(Lane::Audio(0), false)?,
            "disabled A1" => incompatible.set_track_enabled(TrackKind::Audio, 0, false)?,
            "different raw A1 path" => {
                incompatible.audio[0].path = dir.join(".").join(a.path.file_name().unwrap());
                assert_eq!(incompatible.audio[0].path, a.path);
                assert_ne!(incompatible.audio[0].path.as_os_str(), a.path.as_os_str());
            }
            "short A1" => incompatible.audio[0].out_ms = 908, // Program OUT 17/24 s > 708ms.
            _ => unreachable!(),
        }
        incompatible
            .validate()
            .with_context(|| format!("bad test premise: {role}"))?;
        let snapshot = serde_json::to_vec(&incompatible)?;
        assert!(
            AlignPlan::new(&incompatible, MIDDLE, 22, 31).is_err(),
            "{role}"
        );
        assert_eq!(serde_json::to_vec(&incompatible)?, snapshot);
    }

    let plan = AlignPlan::new(&cut, MIDDLE, 22, 31)?;
    assert_eq!(plan.program_range(), 11..17);
    assert_eq!(plan.old_source_range(), 18..24);
    assert_eq!(plan.source_range(), 20..26); // 31 + [11,17) - 22
    assert_eq!(plan.a_media(), &a);
    assert_eq!(plan.b_media(), &b);
    assert_eq!(plan.target_id(), MIDDLE);
    assert!(plan.verify(&tools, &CANCEL).is_err());
    let review = plan.verify(&tools, &RUN)?;
    assert_eq!(review.plan().source_range(), 20..26);
    assert!(review.read_frame(&tools, 20, &CANCEL).is_err());
    let shown = review.read_frame(&tools, 20, &RUN)?;
    assert_eq!((shown.ordinal, shown.width, shown.height), (20, 96, 64));
    assert_eq!(
        shown.pts * i64::from(shown.tb_num) * 24,
        20 * i64::from(shown.tb_den)
    );
    let mut edited = cut.clone();
    edited.audio[0].gain = 0.62;
    assert!(AlignPlan::new(&edited, MIDDLE, 22, 31).is_ok());
    review_must_not_apply(
        &review,
        &edited,
        "old review after another valid authored edit",
    )?;
    let mut v1_lock = cut.clone();
    v1_lock.set_edit_lock(Lane::V1, true)?;
    review_must_not_apply(
        &review,
        &v1_lock,
        "Review must not bypass a newly locked V1",
    )?;

    let mut bound = cut.clone();
    review.apply(&mut bound)?;
    assert_eq!(bound.audio, cut.audio);
    assert_eq!(bound.audio_tracks, cut.audio_tracks);
    assert_eq!(bound.track_locks, cut.track_locks);
    assert_eq!(bound.duration_ms(), cut.duration_ms());
    assert_eq!(bound.base.clips[0], cut.base.clips[0]);
    assert_eq!(bound.base.clips[2], cut.base.clips[2]);
    assert!(bound.base.clips.iter().all(|c| c.volume == 0.0));
    let after = bound.native_v1.as_ref().unwrap().spans()?;
    assert_eq!((after[0], after[2]), (old_spans[0], old_spans[2]));
    assert_eq!(
        (
            after[1].start,
            after[1].end,
            after[1].source_in,
            after[1].source_out
        ),
        (11, 17, 20, 26)
    );
    let project = dir.join("Bound v63.kadrs");
    let (saved, wire) = save(&bound, &project)?;
    assert_eq!(wire["version"], 63);
    assert!(wire.get("angle_alignment").is_none());
    let record = &wire["timeline"]["angle_alignment"];
    for (field, want) in [
        ("left_id", LEFT),
        ("middle_id", MIDDLE),
        ("right_id", RIGHT),
        ("a1_id", A1),
        ("fps", u64::from(FPS)),
        ("program_in", 11),
        ("program_out", 17),
        ("program_anchor", 22),
        ("a_source_anchor", 28),
        ("b_source_anchor", 31),
    ] {
        assert_eq!(record[field], json!(want), "stored physical field {field}");
    }
    assert_eq!(record.as_object().unwrap().len(), 12);
    for (field, path) in [("a_fingerprint", &a.path), ("b_fingerprint", &b.path)] {
        let bytes = fs::read(path)?;
        assert_eq!(
            record[field],
            json!({"bytes":bytes.len(),"sha256":sha256_hex(&bytes)})
        );
        assert!(!record
            .to_string()
            .contains(path.to_str().context("test path")?));
    }
    bad_wire_matrix(dir, &wire, &legacy, &a, &b)?;
    assert_eq!(fs::read(&old_path)?, raw19);
    let bound = Timeline::load(&project)?;
    assert_eq!(save(&bound, &project)?.0, saved);
    assert!(bound.angle_alignment().is_some());

    let mut protected = bound.clone();
    let exact = serde_json::to_vec(&protected)?;
    assert!(protected.set_edit_lock(Lane::Audio(0), false).is_err());
    assert_eq!(serde_json::to_vec(&protected)?, exact);
    assert!(protected
        .set_track_enabled(TrackKind::Audio, 0, false)
        .is_err());
    assert_eq!(serde_json::to_vec(&protected)?, exact);
    for id in [0, 1] {
        assert!(protected.set_sync_lock(id, true).is_err());
        assert_eq!(serde_json::to_vec(&protected)?, exact);
    }
    protected.set_edit_lock(Lane::V1, true)?;
    let v1_locked = serde_json::to_vec(&protected)?;
    assert!(AlignPlan::new(&protected, MIDDLE, 7, 13).is_err());
    assert!(clear(&mut protected, MIDDLE).is_err());
    assert_eq!(serde_json::to_vec(&protected)?, v1_locked);
    protected.set_edit_lock(Lane::V1, false)?;
    assert_eq!(serde_json::to_vec(&protected)?, exact);

    let same_plan = AlignPlan::new(&bound, MIDDLE, 22, 31)?;
    let mut no_op = bound.clone();
    same_plan.verify(&tools, &RUN)?.apply(&mut no_op)?;
    assert_eq!(serde_json::to_vec(&no_op)?, serde_json::to_vec(&bound)?);

    let next = AlignPlan::new(&bound, MIDDLE, 7, 13)?;
    assert_eq!(next.old_source_range(), 20..26);
    assert_eq!(next.source_range(), 17..23);
    let held = next.verify(&tools, &RUN)?;
    replace_identical_at_locator(&b.path)?;
    assert!(held.revalidate().is_err());
    review_must_not_apply(
        &held,
        &bound,
        "same bytes/size/mtime replacement retires the already-open B witness",
    )?;
    // The persistent fingerprint, unlike a pending review, can authenticate
    // the same bytes from a freshly opened real file.
    let fresh = next.verify(&tools, &RUN)?;
    replace_identical_at_locator(&a.path)?;
    assert!(fresh.revalidate().is_err());
    review_must_not_apply(
        &fresh,
        &bound,
        "same bytes/size/mtime replacement retires the held A and master witness",
    )?;
    let now = next.verify(&tools, &RUN)?;
    now.revalidate()?;
    let mut freshly_checked = bound.clone();
    now.apply(&mut freshly_checked)?;
    let fresh_spans = freshly_checked.native_v1.as_ref().unwrap().spans()?;
    assert_eq!(
        (fresh_spans[1].source_in, fresh_spans[1].source_out),
        (17, 23)
    );
    assert_eq!(freshly_checked.audio, bound.audio);
    assert_eq!(fs::read(&project)?, saved);

    let before = fs::metadata(&b.path)?;
    let original_b = fs::read(&b.path)?;
    assert!(original_b.ends_with(b"freeguard-v1"));
    let mut file = OpenOptions::new().write(true).open(&b.path)?;
    file.seek(SeekFrom::End(-1))?;
    file.write_all(b"2")?;
    file.set_times(FileTimes::new().set_modified(before.modified()?))?;
    drop(file);
    let changed = fs::metadata(&b.path)?;
    assert_eq!(
        (changed.ino(), changed.len(), changed.modified()?),
        (before.ino(), before.len(), before.modified()?)
    );
    assert_ne!(fs::read(&b.path)?, original_b);

    // Changed padded bytes still have the same valid, independently
    // decoded picture/PTS at the exact ordinal; only the persisted full
    // file identity should refuse the re-alignment.
    let proof_b = SourceProof::verify(&tools, &b, FPS, &RUN)?;
    let std_frame = proof_b.read_frame(&tools, 20, &RUN)?;
    assert_eq!(
        (
            std_frame.ordinal,
            std_frame.pts,
            std_frame.tb_num,
            std_frame.tb_den
        ),
        (20, shown.pts, shown.tb_num, shown.tb_den)
    );
    assert_eq!(std_frame.rgb, shown.rgb);
    let reopened = Timeline::load(&project)?;
    let refused = AlignPlan::new(&reopened, MIDDLE, 7, 13)?.verify(&tools, &RUN);
    let message = format!(
        "{:#}",
        refused
            .err()
            .context("new bytes incorrectly accepted by persisted binding")?
    );
    assert!(message.contains("отпечатк"), "{message}");
    assert_eq!(fs::read(&project)?, saved);

    // Opening/forgetting these authored bytes need not touch missing media.
    for original in [&a.path, &b.path] {
        fs::rename(original, original.with_extension("offline"))?;
        assert!(!original.exists());
    }
    let mut offline = Timeline::load(&project)?;
    assert!(offline.angle_alignment().is_some());
    assert!(AlignPlan::new(&offline, MIDDLE, 7, 13)?
        .verify(&tools, &RUN)
        .is_err());
    let before_forget = serde_json::to_vec(&offline)?;
    assert!(clear(&mut offline, LEFT).is_err());
    assert_eq!(serde_json::to_vec(&offline)?, before_forget);
    assert!(clear(&mut offline, MIDDLE)?);
    assert!(!clear(&mut offline, MIDDLE)?);
    let mut only_expected = serde_json::to_value(&reopened)?;
    only_expected
        .as_object_mut()
        .unwrap()
        .remove("angle_alignment");
    assert_eq!(serde_json::to_value(&offline)?, only_expected);
    let cleared = dir.join("Forgotten v19.kadrs");
    assert_eq!(save(&offline, &cleared)?.1["version"], 19);
    assert_eq!(Timeline::load(&cleared)?, offline);
    assert_eq!(fs::read(&project)?, saved);
    Ok(())
}
