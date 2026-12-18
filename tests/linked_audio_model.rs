use anyhow::Result;
use kadrs::branches::BranchStore;
use kadrs::linked_audio::{MAX_DETACHED_AUDIO_LINKS, MAX_DETACHED_AUDIO_MS};
use kadrs::model::Media;
use kadrs::recovery::RecoveryStore;
use kadrs::retime::Retime;
use kadrs::speed_curve::{CurveEase, SpeedCurve, SpeedKey};
use kadrs::timeline::{AudioClip, Timeline, TrackKind, TransitionKind};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

fn fixture(dir: &Path) -> Result<(Timeline, [u64; 3])> {
    let mut cut = Timeline::default();
    let mut ids = [0; 3];
    for (index, id) in ids.iter_mut().enumerate() {
        let path = dir.join(format!("Исходник #{index}.mp4"));
        fs::write(&path, format!("model fixture {index}"))?;
        *id = cut.append_video(Media {
            path,
            duration_ms: 2_000,
            has_audio: true,
        })?;
    }
    cut.trim_video(0, 0, 1_000)?;
    cut.trim_video(1, 400, 1_400)?;
    cut.trim_video(2, 0, 1_000)?;
    cut.set_gap_before(ids[0], 200)?;
    cut.base.clips[1].volume = 0.62;
    cut.validate()?;
    Ok((cut, ids))
}

fn independent(cut: &mut Timeline, track: u8, start_ms: u64, duration_ms: u64) -> Result<u64> {
    let id = cut.fresh_id()?;
    cut.audio.push(AudioClip {
        id,
        path: cut.base.clips[0].media.path.with_file_name("other.wav"),
        source_duration_ms: duration_ms,
        in_ms: 0,
        out_ms: duration_ms,
        start_ms,
        gain: 0.5,
        track,
    });
    Ok(id)
}

fn rejects_unchanged(cut: &mut Timeline, edit: impl FnOnce(&mut Timeline) -> Result<()>) {
    let before = cut.clone();
    assert!(edit(cut).is_err());
    assert_eq!(*cut, before);
}

#[test]
fn detach_and_restore_are_exact_model_transactions() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut cut, [_, linked, _]) = fixture(dir.path())?;
    independent(&mut cut, 0, 500, 300)?;
    independent(&mut cut, 0, 2_500, 300)?;
    let original = cut.clone();
    let exact_source = fs::read(&cut.base.clips[1].media.path)?;
    let id = cut.detach_source_audio(linked, 3, 0)?;
    let link = cut.detached_audio[&id];
    assert_eq!(cut.linked_audio_for_video(linked), Some(id));
    assert_eq!(
        (
            link.video_id,
            link.stream_index,
            link.anchor_start_ms,
            link.anchor_end_ms
        ),
        (linked, 3, 1_200, 2_200)
    );
    let audio = cut.audio.last().unwrap();
    assert_eq!(audio.id, id);
    assert_eq!(audio.path, cut.base.clips[1].media.path);
    assert_eq!(audio.source_duration_ms, 2_000);
    assert_eq!(
        (audio.in_ms, audio.out_ms, audio.start_ms),
        (400, 1_400, 1_200)
    );
    assert_eq!(audio.gain, 0.62);
    assert_eq!(cut.base, original.base);
    assert_eq!(cut.video_spans(), original.video_spans());
    assert_eq!(cut.duration_ms(), original.duration_ms());

    // Both source handles outside the picture trim, with J and L extensions.
    cut.update_detached_audio(id, 100, 1_700, 900, 0.35)?;
    assert_eq!(cut.audio.last().unwrap().end_ms(), 2_500); // half-open touch
                                                           // An intentional slip/offset is not confused with an automatic sync edit.
    cut.update_detached_audio(id, 200, 1_500, 950, 0.8)?;
    assert_eq!(cut.audio.last().unwrap().start_ms, 950);
    // Muting the destination later is legal and does not restore original audio.
    cut.set_track_enabled(TrackKind::Audio, 0, false)?;
    cut.validate()?;
    assert_eq!(cut.linked_audio_for_video(linked), Some(id));
    cut.set_track_enabled(TrackKind::Audio, 0, true)?;

    cut.restore_source_audio(id)?;
    assert_eq!(cut, original);
    assert_eq!(fs::read(&cut.base.clips[1].media.path)?, exact_source);
    rejects_unchanged(&mut cut, |t| t.restore_source_audio(id));
    Ok(())
}

#[test]
fn same_lane_clash_and_bad_handles_fail_without_partial_changes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut cut, [_, linked, _]) = fixture(dir.path())?;
    independent(&mut cut, 0, 1_100, 300)?;
    rejects_unchanged(&mut cut, |t| {
        t.detach_source_audio(linked, 1, 0).map(|_| ())
    });
    rejects_unchanged(&mut cut, |t| {
        t.detach_source_audio(linked, 1, 99).map(|_| ())
    });
    cut.set_track_enabled(TrackKind::Audio, 1, false)?;
    rejects_unchanged(&mut cut, |t| {
        t.detach_source_audio(linked, 1, 1).map(|_| ())
    });
    cut.set_track_enabled(TrackKind::Audio, 1, true)?;
    rejects_unchanged(&mut cut, |t| {
        t.detach_source_audio(linked, u32::MAX, 1).map(|_| ())
    });
    let id = cut.detach_source_audio(linked, 1, 1)?;
    rejects_unchanged(&mut cut, |t| {
        t.detach_source_audio(linked, 1, 1).map(|_| ())
    });
    independent(&mut cut, 1, 2_300, 300)?;
    independent(&mut cut, 1, 800, 200)?;
    cut.validate()?;
    cut.update_detached_audio(id, 200, 1_500, 1_000, 1.0)?; // both boundaries touch

    for (i, o, start, gain) in [
        (200, 1_500, 999, 1.0),
        (200, 1_501, 1_000, 1.0),
        (200, 200, 1_000, 1.0),
        (200, 2_001, 1_000, 1.0),
        (200, 1_000, 2_500, 1.0),
        (200, 1_000, u64::MAX, 1.0),
        (200, 1_000, 1_000, f32::NAN),
    ] {
        rejects_unchanged(&mut cut, |t| t.update_detached_audio(id, i, o, start, gain));
    }
    // A longer independent track does not widen the first-stage V1 bound.
    independent(&mut cut, 0, 5_000, 1_000)?;
    rejects_unchanged(&mut cut, |t| {
        t.update_detached_audio(id, 200, 1_000, 3_900, 1.0)
    });
    Ok(())
}

#[test]
fn source_picture_and_ripple_guards_include_same_length_trim() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut cut, [first, linked, last]) = fixture(dir.path())?;
    let id = cut.detach_source_audio(linked, 1, 0)?;
    // Equal-duration trim is still a different source picture range.
    rejects_unchanged(&mut cut, |t| t.trim_video(1, 500, 1_500));
    rejects_unchanged(&mut cut, |t| t.split_video(1, 900).map(|_| ()));
    rejects_unchanged(&mut cut, |t| t.remove_video(1));
    rejects_unchanged(&mut cut, |t| t.reorder_video(1, 2));
    rejects_unchanged(&mut cut, |t| t.reorder_video(0, 2));
    rejects_unchanged(&mut cut, |t| t.remove_video(0));
    rejects_unchanged(&mut cut, |t| t.trim_video(0, 0, 999));
    rejects_unchanged(&mut cut, |t| t.set_gap_before(first, 201));
    rejects_unchanged(&mut cut, |t| t.set_gap_before(linked, 1));
    rejects_unchanged(&mut cut, |t| t.move_primary(linked, 1_201));
    rejects_unchanged(&mut cut, |t| {
        t.set_primary_retime(linked, Retime::Reverse { speed: 1.0 })
    });
    rejects_unchanged(&mut cut, |t| {
        t.set_primary_retime(first, Retime::Forward { speed: 0.5 })
    });
    let curve = SpeedCurve {
        keys: vec![
            SpeedKey {
                source_ms: 0,
                speed: 0.6,
                ease: CurveEase::Linear,
            },
            SpeedKey {
                source_ms: 1_000,
                speed: 1.4,
                ease: CurveEase::Hold,
            },
        ],
    };
    rejects_unchanged(&mut cut, |t| t.set_speed_curve(linked, Some(curve.clone())));
    rejects_unchanged(&mut cut, |t| t.set_speed_curve(first, Some(curve)));
    for side in [first, linked] {
        assert_eq!(cut.max_transition_ms(side), None);
        rejects_unchanged(&mut cut, |t| {
            t.set_transition(side, Some((TransitionKind::Dissolve, 150)))
        });
    }

    // Valid unaffected edits remain legal, including split of an earlier clip.
    cut.trim_video(1, 400, 1_400)?;
    cut.split_video(0, 500)?;
    cut.set_gap_before(last, 50)?;
    rejects_unchanged(&mut cut, |t| t.move_primary(linked, 1_201));
    cut.move_primary(last, 2_300)?;
    cut.append_video(Media {
        path: dir.path().join("another.mp4"),
        duration_ms: 500,
        has_audio: false,
    })?;
    cut.update_detached_audio(id, 400, 1_800, 1_300, 1.0)?;
    cut.validate()?;
    cut.restore_source_audio(id)?;
    let index = cut.base.clips.iter().position(|v| v.id == linked).unwrap();
    cut.trim_video(index, 500, 1_500)?;
    cut.set_primary_retime(linked, Retime::Reverse { speed: 1.0 })?;
    Ok(())
}

#[test]
fn nonstandard_sources_stale_or_forged_records_are_refused() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut cut, [first, linked, _]) = fixture(dir.path())?;
    cut.set_transition(first, Some((TransitionKind::Dissolve, 150)))?;
    rejects_unchanged(&mut cut, |t| {
        t.detach_source_audio(linked, 1, 0).map(|_| ())
    });
    cut.set_transition(first, None)?;
    cut.set_primary_retime(linked, Retime::Forward { speed: 0.5 })?;
    rejects_unchanged(&mut cut, |t| {
        t.detach_source_audio(linked, 1, 0).map(|_| ())
    });
    cut.set_primary_retime(linked, Retime::default())?;
    cut.base.clips[1].media.has_audio = false;
    rejects_unchanged(&mut cut, |t| {
        t.detach_source_audio(linked, 1, 0).map(|_| ())
    });
    cut.base.clips[1].media.has_audio = true;
    let id = cut.detach_source_audio(linked, 1, 0)?;

    let edits: [fn(&mut Timeline, u64); 6] = [
        |t: &mut Timeline, id| {
            t.detached_audio.get_mut(&id).unwrap().anchor_end_ms += 1;
        },
        |t: &mut Timeline, id| {
            t.detached_audio.get_mut(&id).unwrap().video_id = 65535;
        },
        |t: &mut Timeline, _| {
            t.audio.last_mut().unwrap().source_duration_ms += 1;
        },
        |t: &mut Timeline, _| {
            t.audio.last_mut().unwrap().path = t.base.clips[0].media.path.clone();
        },
        |t: &mut Timeline, _| {
            t.audio.last_mut().unwrap().track = 222;
        },
        |t: &mut Timeline, _| {
            t.audio.clear();
        },
    ];
    for edit in edits {
        let mut bad = cut.clone();
        edit(&mut bad, id);
        assert!(bad.validate().is_err());
    }
    Ok(())
}

#[test]
fn link_capacity_and_absolute_time_are_bounded() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut cut = Timeline::default();
    let mut ids = Vec::new();
    let media = Media {
        path: dir.path().join("clip.mp4"),
        duration_ms: 100,
        has_audio: true,
    };
    for _ in 0..=MAX_DETACHED_AUDIO_LINKS {
        ids.push(cut.append_video(media.clone())?);
    }
    for &id in &ids[..MAX_DETACHED_AUDIO_LINKS] {
        cut.detach_source_audio(id, 1, 0)?;
    }
    assert_eq!(cut.detached_audio.len(), MAX_DETACHED_AUDIO_LINKS);
    rejects_unchanged(&mut cut, |t| {
        t.detach_source_audio(*ids.last().unwrap(), 1, 0)
            .map(|_| ())
    });
    let too_many = Value::Object(
        (1..=MAX_DETACHED_AUDIO_LINKS + 1)
            .map(|i| {
                (
                    i.to_string(),
                    json!({
                        "video_id": i, "stream_index": 1, "anchor_start_ms": 0, "anchor_end_ms": 100
                    }),
                )
            })
            .collect(),
    );
    let mut raw = serde_json::to_value(&cut)?;
    raw["detached_audio"] = too_many;
    assert!(serde_json::from_value::<Timeline>(raw).is_err());

    let mut long = Timeline::default();
    let id = long.append_video(media)?;
    long.set_gap_before(id, MAX_DETACHED_AUDIO_MS - 100)?;
    let lane = long.detach_source_audio(id, 1, 0)?;
    assert_eq!(long.audio.last().unwrap().end_ms(), MAX_DETACHED_AUDIO_MS);
    rejects_unchanged(&mut long, |t| {
        t.update_detached_audio(lane, 0, 100, MAX_DETACHED_AUDIO_MS - 99, 1.0)
    });
    long.restore_source_audio(lane)?;
    long.set_gap_before(id, MAX_DETACHED_AUDIO_MS)?;
    rejects_unchanged(&mut long, |t| t.detach_source_audio(id, 1, 0).map(|_| ()));
    Ok(())
}

#[test]
fn project_branches_and_recovery_persist_links_without_legacy_upgrade() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (old, [_, linked, _]) = fixture(dir.path())?;
    let path = dir.path().join("main.kadrs");
    old.save(&path)?;
    let baseline = fs::read(&path)?;
    let doc: Value = serde_json::from_slice(&baseline)?;
    assert_eq!(doc["version"], 10);
    assert!(doc["timeline"].get("detached_audio").is_none());
    assert_eq!(Timeline::load(&path)?, old);

    let mut cut = old.clone();
    let id = cut.detach_source_audio(linked, 5, 0)?;
    cut.update_detached_audio(id, 180, 1_500, 980, 0.47)?;

    let branches = BranchStore::for_project(&path)?;
    let revision = branches.snapshot("J/L #1", &cut)?;
    assert_eq!(branches.load(revision.id)?.1, cut);
    let recovery = RecoveryStore::for_project(&path)?;
    recovery.snapshot(&cut)?;
    assert_eq!(recovery.load()?.unwrap(), cut);
    assert_eq!(fs::read(&path)?, baseline);

    cut.save(&path)?;
    let doc: Value = serde_json::from_slice(&fs::read(&path)?)?;
    assert_eq!(doc["version"], 15);
    assert_eq!(
        doc["timeline"]["detached_audio"][id.to_string()]["stream_index"],
        5
    );
    assert_eq!(Timeline::load(&path)?, cut);
    cut.restore_source_audio(id)?;
    cut.save(&path)?;
    assert_eq!(fs::read(&path)?, baseline);
    Ok(())
}

#[test]
fn malformed_link_documents_never_fall_back_to_ordinary_audio() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut cut, [_, linked, _]) = fixture(dir.path())?;
    let id = cut.detach_source_audio(linked, 1, 0)?;
    let path = dir.path().join("model.kadrs");
    cut.save(&path)?;
    let good = fs::read_to_string(&path)?;
    let doc: Value = serde_json::from_str(&good)?;
    let key = id.to_string();

    for version in 2..15 {
        let mut bad = doc.clone();
        bad["version"] = json!(version);
        fs::write(&path, serde_json::to_vec(&bad)?)?;
        assert!(format!("{:#}", Timeline::load(&path).unwrap_err()).contains("Detached audio"));
    }
    let raw = format!(
        r#""detached_audio": {{ "{key}": {},"#,
        doc["timeline"]["detached_audio"][&key]
    );
    let dup = good.replacen(r#""detached_audio": {"#, &raw, 1);
    assert_ne!(dup, good);
    fs::write(&path, &dup)?;
    assert!(format!("{:#}", Timeline::load(&path).unwrap_err()).contains("Repeated detached audio"));
    let alias = raw.replace(&format!(r#""{key}":"#), &format!(r#""0{key}":"#));
    fs::write(&path, good.replacen(r#""detached_audio": {"#, &alias, 1))?;
    assert!(Timeline::load(&path).is_err());
    let dup = good.replacen(
        r#""stream_index": 1"#,
        r#""stream_index": 2, "stream_index": 1"#,
        1,
    );
    assert_ne!(dup, good);
    fs::write(&path, &dup)?;
    assert!(format!("{:#}", Timeline::load(&path).unwrap_err()).contains("duplicate field"));
    let unsafe_field = good.replacen(
        r#""stream_index": 1"#,
        r#""stream_index": 1, "input_path": "ignored""#,
        1,
    );
    assert_ne!(unsafe_field, good);
    fs::write(&path, &unsafe_field)?;
    assert!(format!("{:#}", Timeline::load(&path).unwrap_err()).contains("unknown field"));
    let mut missing = doc;
    missing["timeline"]
        .as_object_mut()
        .unwrap()
        .remove("detached_audio");
    fs::write(&path, serde_json::to_vec(&missing)?)?;
    assert!(format!("{:#}", Timeline::load(&path).unwrap_err()).contains("requires detached audio"));
    Ok(())
}
