//! Event markers are immutable authoring time metadata. This suite exercises
//! real named project, branch, autosave and portable file paths, not codecs.
use anyhow::{Context, Result};
use kadrs::{
    branches::BranchStore,
    branches_compare::{MergeKey, MergePlan, MergeStatus},
    catalog_portable::{verify_portable_copy, write_portable_copy},
    cue_draft::SourceSeal,
    event_markers::{EventMarker, MAX_EVENT_MARKERS},
    killfeed_source::Stamp,
    model::Media,
    recovery::{RecoveryAnchor, RecoverySource, RecoveryStore},
    timeline::{Overlay, Timeline, TrackKind, TrackMatte, TrackMatteMode},
};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

fn marker(frame: u64, fps: u32, ordinal: u32) -> EventMarker {
    EventMarker {
        frame,
        fps,
        source: SourceSeal {
            bytes: 42_345,
            sha256: "6f".repeat(32),
        },
        stamp: Stamp {
            ordinal,
            pts: i64::from(ordinal) * (120_000 / i64::from(fps)),
            num: 1,
            den: 120_000,
        },
    }
}

fn file_asset(dir: &Path, name: &str) -> Result<Media> {
    let path = dir.join(name);
    fs::write(&path, format!("storage-only typed fixture for {name}"))?;
    Ok(Media {
        path,
        duration_ms: 2_000,
        has_audio: false,
    })
}

const MATTE: TrackMatte = TrackMatte {
    target_id: 20,
    donor_id: 21,
    mode: TrackMatteMode::LumaInverted,
    strength_per_mille: 487,
};

fn cut(dir: &Path, matte: bool) -> Result<Timeline> {
    let mut t = Timeline::default();
    t.base.fps = 60;
    t.append_video(file_asset(dir, "original v1.mp4")?)?;
    if matte {
        let v3 = t.add_track(TrackKind::Video, "V3".into())?;
        for (i, id) in [MATTE.target_id, MATTE.donor_id].into_iter().enumerate() {
            t.overlays.push(Overlay {
                id,
                media: file_asset(dir, &format!("overlay {i}.mp4"))?,
                in_ms: 100 * (i as u64 + 1),
                out_ms: 1_300 + 100 * (i as u64 + 1),
                start_ms: 300,
                x: 0.33,
                y: 0.6,
                width: 0.4,
                opacity: 0.8,
            });
        }
        t.set_overlay_track(MATTE.donor_id, v3)?;
        t.set_track_matte(Some(MATTE))?;
    }
    t.validate()?;
    Ok(t)
}

fn wire(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn keep(folder: &Path, ext: &str) -> Result<Vec<(PathBuf, Vec<u8>)>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(folder)? {
        let e = entry?;
        let path = e.path();
        if path.extension().and_then(|v| v.to_str()) == Some(ext) {
            out.push((path.clone(), fs::read(path)?));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

#[test]
fn exact_cross_rate_insert_remove_transaction_and_dormant_authored_time() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut t = cut(dir.path(), false)?;
    let mark_start = marker(0, 60, 30);
    let mark_near = marker(119, 120, 21);
    let mark_one = marker(24, 24, 7);
    let mark_later = marker(121, 120, 22);
    let baseline = t.clone();
    t.insert_event_markers(&[
        mark_later.clone(),
        mark_one.clone(),
        mark_near.clone(),
        mark_start.clone(),
    ])?;
    assert_eq!(
        t.event_markers(),
        &[
            mark_start.clone(),
            mark_near.clone(),
            mark_one,
            mark_later.clone()
        ]
    );
    assert_eq!(t.duration_ms(), baseline.duration_ms());
    assert_eq!(t.video_spans(), baseline.video_spans());
    assert_eq!(t.beat_markers, baseline.beat_markers);
    assert_eq!(t.impact_pulses, baseline.impact_pulses);
    let fixed = t.clone();

    let mut fake = marker(3, 30, 1);
    fake.stamp.pts += 1;
    for batch in [
        Vec::new(),
        vec![marker(1, 24, 0), marker(60, 60, 99)], // later entry aliases existing 24/24.
        vec![marker(7, 24, 2), marker(35, 120, 33)], // aliases inside this batch.
        vec![marker(10, 30, 7), fake],              // second row stale by exactly one PTS tick.
        vec![marker(5, 25, 3)],                     // unsupported clock.
        vec![marker(u64::MAX, 120, 0)],
    ] {
        assert!(t.insert_event_markers(&batch).is_err());
        assert_eq!(t, fixed, "batch must not partially publish");
    }
    assert!(t.remove_event_marker(55, 60).is_err());
    assert_eq!(t, fixed);
    t.remove_event_marker(30, 30)?; // alias of 24/24.
    assert_eq!(t.event_markers(), &[mark_start, mark_near, mark_later]);
    let remaining = t.event_markers.clone();
    t.base.fps = 30;
    t.remove_video(0)?;
    assert_eq!(t.duration_ms(), 0);
    t.validate()?;
    assert_eq!(t.event_markers(), &remaining);
    Ok(())
}

#[test]
fn bounded_model_and_typed_wire_reject_explicit_strays_and_preserve_v33_track_matte() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let path = root.join("ordinary.kadrs");
    let mut t = cut(root, true)?;
    let mut v10 = t.clone();
    v10.set_track_matte(None)?;
    v10.save(&path)?;
    let old_v10 = fs::read(&path)?;
    assert_eq!(wire(&path)?["version"], 10);
    assert!(wire(&path)?["timeline"].get("event_markers").is_none());
    v10.insert_event_markers(&[marker(54, 60, 24)])?;
    v10.remove_event_marker(54, 60)?;
    v10.save(&path)?;
    assert_eq!(fs::read(&path)?, old_v10);

    t.save(&path)?;
    let old_v33 = fs::read(&path)?;
    assert_eq!(wire(&path)?["version"], 33);
    assert!(wire(&path)?["timeline"].get("event_markers").is_none());
    let all = (0..MAX_EVENT_MARKERS)
        .rev()
        .map(|i| marker(i as u64, 120, i as u32))
        .collect::<Vec<_>>();
    t.insert_event_markers(&all)?;
    assert_eq!(t.event_markers().len(), MAX_EVENT_MARKERS);
    let full = t.clone();
    assert!(t.insert_event_markers(&[marker(700, 120, 0)]).is_err());
    assert_eq!(t, full);
    t.save(&path)?;
    assert_eq!(Timeline::load(&path)?, full);
    assert_eq!(wire(&path)?["version"], 34);
    assert_ne!(fs::read(&path)?, old_v33);
    Ok(())
}

#[test]
fn named_wire_version_and_older_bytes_are_exact_across_marker_reset() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let path = root.join("correct.kadrs");
    let malformed = root.join("untrusted.kadrs");
    let mut t = cut(root, true)?;
    t.save(&path)?;
    let old = fs::read(&path)?;
    let v33 = wire(&path)?;
    assert_eq!(v33["version"], 33);
    assert!(v33["timeline"].get("event_markers").is_none());
    let a = marker(55, 60, 22);
    let b = marker(111, 120, 45);
    t.insert_event_markers(&[b.clone(), a.clone()])?;
    let anchor = t
        .save_with_recovery_anchor(&path)?
        .context("missing anchor")?;
    let encoded = fs::read(&path)?;
    assert_eq!(RecoveryAnchor::from_bytes(&encoded)?, anchor);
    assert_eq!(
        Timeline::load_with_recovery_anchor(&path)?,
        (t.clone(), Some(anchor))
    );
    let v34 = wire(&path)?;
    let list = v34["timeline"]["event_markers"].clone();
    assert_eq!(v34["version"], 34);
    assert_eq!(
        v34["timeline"]["track_matte"],
        v33["timeline"]["track_matte"]
    );
    assert_eq!(v34["timeline"]["event_markers"][0]["frame"], 55);
    assert_eq!(v34["timeline"]["event_markers"][1]["fps"], 120);
    assert_eq!(v34["timeline"]["event_markers"][0]["stamp"]["pts"], 44_000);
    assert!(v34["timeline"]["event_markers"][0].get("label").is_none());
    let reject = |value: &Value| -> Result<()> {
        let bytes = serde_json::to_vec(value)?;
        fs::write(&malformed, &bytes)?;
        assert!(Timeline::load(&malformed).is_err(), "{value}");
        assert!(Timeline::load_with_recovery_anchor(&malformed).is_err());
        assert_eq!(fs::read(&malformed)?, bytes);
        Ok(())
    };
    for version in [10, 33, 35] {
        let mut wrong = v34.clone();
        wrong["version"] = json!(version);
        reject(&wrong)?;
    }
    let mut absent = v34.clone();
    absent["timeline"]
        .as_object_mut()
        .unwrap()
        .remove("event_markers");
    reject(&absent)?;
    for invalid in [
        Value::Null,
        json!([]),
        json!({}),
        json!([list[1], list[0]]),
        json!([list[0], marker(110, 120, 44)]),
        json!((0..=MAX_EVENT_MARKERS)
            .map(|i| marker(i as u64, 120, i as u32))
            .collect::<Vec<_>>()),
    ] {
        let mut wrong = v34.clone();
        wrong["timeline"]["event_markers"] = invalid;
        reject(&wrong)?;
    }
    for (pointer, value) in [
        (
            "/timeline/event_markers/0",
            json!([55, 60, list[0]["source"], list[0]["stamp"]]),
        ),
        (
            "/timeline/event_markers/0/source",
            json!([42_345, "6f".repeat(32)]),
        ),
        (
            "/timeline/event_markers/0/stamp",
            json!([22, 44_000, 1, 120_000]),
        ),
        (
            "/timeline/event_markers/0/source/sha256",
            json!("FF".repeat(32)),
        ),
        ("/timeline/event_markers/0/fps", json!(0)),
        ("/timeline/event_markers/0/stamp/pts", json!(44_001)),
    ] {
        let mut wrong = v34.clone();
        *wrong.pointer_mut(pointer).unwrap() = value;
        reject(&wrong)?;
    }
    for field in ["path", "video_id", "note", "score"] {
        let mut wrong = v34.clone();
        wrong["timeline"]["event_markers"][0][field] = json!("not a schema field");
        reject(&wrong)?;
    }
    let mut wrong = v34.clone();
    wrong["timeline"]["event_markers"][0]["source"]["path"] = json!("outside.mp4");
    reject(&wrong)?;
    let mut wrong = v34.clone();
    wrong["event_markers"] = list.clone();
    reject(&wrong)?;
    let mut wrong = v34.clone();
    wrong["project"] = json!({"event_markers":list});
    reject(&wrong)?;
    let mut wrong = v34.clone();
    wrong["timeline"]["base"]["event_markers"] = list.clone();
    reject(&wrong)?;
    let mut v1 = json!({"version":1,"project":t.base});
    assert!(v1.get("event_markers").is_none());
    v1["project"]["event_markers"] = list;
    reject(&v1)?;

    let encoded = String::from_utf8(encoded)?;
    for (unique, duplicate) in [
        ("\"frame\": 55", "\"frame\": 55,\"frame\": 55"),
        ("\"ordinal\": 22", "\"ordinal\": 22,\"ordinal\": 22"),
        ("\"bytes\": 42345", "\"bytes\": 42345,\"bytes\": 42345"),
    ] {
        assert!(encoded.contains(unique), "{unique}");
        fs::write(&malformed, encoded.replacen(unique, duplicate, 1))?;
        assert!(Timeline::load(&malformed).is_err());
    }

    t.remove_event_marker(a.frame, a.fps)?;
    t.remove_event_marker(b.frame, b.fps)?;
    t.save(&path)?;
    assert_eq!(fs::read(&path)?, old);
    assert_eq!(wire(&path)?["version"], 33);
    Ok(())
}

fn rechecksum(entry: &mut Value) -> Result<()> {
    let mut exact = b"kadrs.timeline.autosave.v2\0".to_vec();
    exact.extend_from_slice(&entry["generation"].as_u64().unwrap().to_le_bytes());
    exact.extend_from_slice(&entry["base"]["bytes"].as_u64().unwrap().to_le_bytes());
    exact.extend_from_slice(entry["base"]["sha256"].as_str().unwrap().as_bytes());
    exact.extend_from_slice(&(entry["timeline_version"].as_u64().unwrap() as u32).to_le_bytes());
    for name in ["project", "timeline"] {
        let value = entry[name].as_str().unwrap();
        exact.extend_from_slice(&(value.len() as u64).to_le_bytes());
        exact.extend_from_slice(value.as_bytes());
    }
    entry["checksum"] =
        serde_json::to_value(RecoveryAnchor::from_bytes(&exact)?)?["sha256"].clone();
    Ok(())
}

#[test]
fn actual_v34_branches_recovery_and_moved_portable_keep_static_markers_without_companion(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let path = root.join("basis.kadrs");
    let base = cut(root, true)?;
    let anchor = base
        .save_with_recovery_anchor(&path)?
        .context("missing saved anchor")?;
    let main_bytes = fs::read(&path)?;

    let mut prior = base.clone();
    let a = marker(30, 60, 20);
    prior.insert_event_markers(&[a.clone()])?;
    let mut next = prior.clone();
    let b = marker(59, 60, 43);
    next.insert_event_markers(&[b.clone()])?;
    next.base.clips[0].volume = 0.5;
    let branches = BranchStore::for_project(&path)?;
    let root_rev = branches.snapshot("Basis", &base)?;
    let new_rev = branches.snapshot("Proved observations", &next)?;
    assert_eq!(branches.load(root_rev.id)?.1, base);
    assert_eq!(branches.load(new_rev.id)?.1, next);
    let branch_wire = keep(branches.directory(), "kbranch")?;
    assert_eq!(branch_wire.len(), 2);
    assert!(branch_wire
        .iter()
        .any(|(_, b)| { serde_json::from_slice::<Value>(b).unwrap()["timeline_version"] == 34 }));
    let plan = MergePlan::compare(Some(&base), &prior, &next)?;
    let unsupported = plan
        .rows()
        .iter()
        .find(|r| r.key == MergeKey::Other)
        .context("no observation group")?;
    assert_eq!(unsupported.status, MergeStatus::Unsupported);
    assert!(unsupported
        .note
        .as_deref()
        .unwrap_or("")
        .contains("метки наблюдений"));
    assert!(plan.apply(&prior, &[MergeKey::Other]).is_err());
    let merged = plan.apply(&prior, &[MergeKey::ClipVolume(next.base.clips[0].id)])?;
    assert_eq!(merged.base.clips[0].volume, 0.5);
    assert_eq!(merged.event_markers(), &[a.clone()]);

    let recovery = RecoveryStore::for_project(&path)?;
    recovery.snapshot_anchored(&anchor, &prior)?;
    recovery.snapshot_anchored(&anchor, &next)?;
    let latest = recovery.review(false)?.context("missing v34 journal")?;
    assert_eq!(latest.timeline, next);
    assert_eq!(latest.source, RecoverySource::Journal);
    assert!(recovery.recheck(&latest)?);
    let slots = keep(&root.join("basis.kadrs.autosave"), "json")?;
    let (fresh, mut journal) = slots
        .iter()
        .filter_map(|(p, bytes)| {
            serde_json::from_slice::<Value>(bytes)
                .ok()
                .map(|value| (p, value))
        })
        .find(|(_, value)| value["generation"].as_u64() == Some(latest.generation))
        .context("missing exact newest record")?;
    assert_eq!(journal["timeline_version"], 34);
    let mut nested: Value = serde_json::from_str(journal["timeline"].as_str().unwrap())?;
    nested["event_markers"][0]["clip_id"] = json!(next.base.clips[0].id);
    journal["timeline"] = json!(serde_json::to_string(&nested)?);
    rechecksum(&mut journal)?;
    let forged = serde_json::to_vec(&journal)?;
    fs::write(fresh, &forged)?;
    let fallback = recovery
        .review(false)?
        .context("typed forged journal needs prior fallback")?;
    assert_eq!(fallback.source, RecoverySource::Prior);
    assert_eq!(fallback.timeline, prior);
    assert!(recovery.recheck(&fallback)?);
    assert!(!recovery.recheck(&latest)?);
    assert_eq!(fs::read(fresh)?, forged);
    assert_eq!(fs::read(&path)?, main_bytes);

    let cancel = AtomicBool::new(false);
    let portable = root.join("portable-input");
    let receipt = write_portable_copy(&next, &portable, &cancel)?;
    assert_eq!(receipt.assets, 3);
    assert_eq!(verify_portable_copy(&portable, &cancel)?, receipt);
    let renamed = root.join("portable-after-move");
    fs::rename(&portable, &renamed)?;
    let receipt = verify_portable_copy(&renamed, &cancel)?;
    let loaded = Timeline::load(&receipt.project_file)?;
    assert_eq!(wire(&receipt.project_file)?["version"], 34);
    assert_eq!(loaded.event_markers(), &[a, b]);
    assert_eq!(loaded.track_matte, Some(MATTE));
    assert_ne!(
        loaded.base.clips[0].media.path,
        next.base.clips[0].media.path
    );
    assert!(fs::read_dir(&renamed)?.all(|e| e
        .unwrap()
        .path()
        .extension()
        .and_then(|n| n.to_str())
        != Some("kevents")));
    assert_eq!(keep(branches.directory(), "kbranch")?, branch_wire);
    assert_eq!(fs::read(&path)?, main_bytes);
    Ok(())
}
