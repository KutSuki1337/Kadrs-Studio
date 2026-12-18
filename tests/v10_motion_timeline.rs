use kadrs::{
    branches::{BranchStore, RevisionId},
    model::Media,
    motion_dna::{MotionBinding, MotionProfile, MotionQuality, MotionSample},
    timeline::{Overlay, Timeline, MAX_MOTION_BINDINGS},
};
use serde_json::{json, Value};
use std::fs;

fn binding(strength: f32, quality: MotionQuality) -> MotionBinding {
    MotionBinding {
        strength,
        profile: MotionProfile {
            similarity: None,
            samples: vec![
                MotionSample {
                    at_ms: 0,
                    x: 0.0,
                    y: 0.0,
                    confidence: 1.0,
                    quality: MotionQuality::Anchor,
                },
                MotionSample {
                    at_ms: 500,
                    x: 0.25,
                    y: -0.3,
                    confidence: if quality == MotionQuality::Measured {
                        0.8
                    } else {
                        0.0
                    },
                    quality,
                },
            ],
        },
    }
}

fn timeline(root: &std::path::Path) -> Timeline {
    let mut cut = Timeline::default();
    let media = |file: &str| Media {
        path: root.join(file),
        duration_ms: 2_000,
        has_audio: false,
    };
    cut.append_video(media("V1.mp4")).unwrap();
    for index in 0..=MAX_MOTION_BINDINGS {
        cut.overlays.push(Overlay {
            id: index as u64 + 2,
            media: media("V2.mp4"),
            in_ms: 100,
            out_ms: 1_300,
            start_ms: 300,
            x: 0.4,
            y: 0.32,
            width: 0.5,
            opacity: 0.7,
        });
    }
    cut
}

#[test]
fn target_strength_cap_and_validation_fail_without_mutating_previous_edit() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cut = timeline(tmp.path());
    let dna = binding(1.0, MotionQuality::Measured);
    assert!(cut.set_motion_binding(1, Some(dna.clone())).is_err());
    assert!(cut.set_motion_binding(100, Some(dna.clone())).is_err());
    assert!(cut
        .set_motion_binding(2, Some(binding(1.0, MotionQuality::Unreliable)))
        .is_err());
    for id in 2..=(MAX_MOTION_BINDINGS as u64 + 1) {
        cut.set_motion_binding(id, Some(dna.clone())).unwrap();
    }
    let prev = cut.clone();
    assert!(cut.set_motion_binding(18, Some(dna.clone())).is_err());
    assert!(cut
        .set_motion_binding(2, Some(binding(f32::INFINITY, MotionQuality::Measured)))
        .is_err());
    assert_eq!(cut, prev);
    cut.set_motion_binding(2, Some(binding(0.0, MotionQuality::Measured)))
        .unwrap();
    assert!(!cut.motion_binding(2).unwrap().is_active());
    cut.set_motion_binding(2, None).unwrap();
    cut.set_motion_binding(18, Some(dna)).unwrap();
    cut.validate().unwrap();
}

#[test]
fn schema_v10_roundtrips_profile_and_preserves_original_v9_on_migration() {
    let tmp = tempfile::tempdir().unwrap();
    let old = tmp.path().join("old.kadrs");
    let new = tmp.path().join("new.kadrs");
    let pristine = timeline(tmp.path());
    let mut cut = pristine.clone();
    let old_bytes = serde_json::to_vec(&json!({"version": 9, "timeline": &cut})).unwrap();
    fs::write(&old, &old_bytes).unwrap();
    assert_eq!(Timeline::load(&old).unwrap(), pristine);
    cut.set_motion_binding(2, Some(binding(0.0, MotionQuality::Measured)))
        .unwrap();
    cut.save(&new).unwrap();
    let raw = fs::read(&new).unwrap();
    let mut doc: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(doc["version"], 10);
    assert_eq!(doc["timeline"]["motion_bindings"]["2"]["strength"], 0.0);
    assert_eq!(Timeline::load(&new).unwrap(), cut);
    doc["version"] = json!(9);
    fs::write(&new, serde_json::to_vec(&doc).unwrap()).unwrap();
    assert!(format!("{:#}", Timeline::load(&new).unwrap_err()).contains("version 9"));
    doc["version"] = json!(10);
    doc["timeline"]["motion_bindings"]["2"]["profile"]["samples"][1]["at_ms"] = json!(0);
    fs::write(&new, serde_json::to_vec(&doc).unwrap()).unwrap();
    assert!(format!("{:#}", Timeline::load(&new).unwrap_err()).contains("increase strictly"));
    assert_eq!(fs::read(&old).unwrap(), old_bytes);
}

#[test]
fn overlay_trim_preserves_profile_but_removal_removes_orphaned_binding() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cut = timeline(tmp.path());
    let dna = binding(1.2, MotionQuality::Measured);
    cut.set_motion_binding(2, Some(dna.clone())).unwrap();
    cut.overlays[0].in_ms = 900;
    cut.overlays[0].start_ms = 800;
    cut.repair_tracks_fx();
    cut.validate().unwrap();
    assert_eq!(cut.motion_binding(2), Some(&dna));
    cut.overlays.remove(0);
    assert!(cut.validate().is_err());
    cut.repair_tracks_fx();
    assert!(cut.motion_binding(2).is_none());
    cut.validate().unwrap();
}

#[test]
fn immutable_v9_branch_and_v10_motion_branch_coexist_and_restore() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("edit.kadrs");
    let pristine = timeline(tmp.path());
    pristine.save(&project).unwrap();
    let store = BranchStore::for_project(&project).unwrap();
    fs::create_dir(store.directory()).unwrap();
    let old = store.directory().join("revision-0001.kbranch");
    let old_bytes = serde_json::to_vec(&json!({
        "version": 1,
        "timeline_version": 9,
        "id": 1,
        "name": "Historical v9",
        "created_unix_seconds": 123,
        "duration_ms": pristine.duration_ms(),
        "timeline": &pristine,
    }))
    .unwrap();
    fs::write(&old, &old_bytes).unwrap();
    let id = RevisionId::new(1).unwrap();
    assert_eq!(store.load(id).unwrap().1, pristine);

    let project_bytes = fs::read(&project).unwrap();
    let mut edited = pristine.clone();
    let dna = binding(1.5, MotionQuality::Measured);
    edited.set_motion_binding(2, Some(dna.clone())).unwrap();
    let alternate = store.snapshot("Motion on V2", &edited).unwrap();
    let data: Value =
        serde_json::from_slice(&fs::read(store.directory().join("revision-0002.kbranch")).unwrap())
            .unwrap();
    assert_eq!(data["timeline_version"], 10);
    assert_eq!(store.list().unwrap().len(), 2);

    let restored = store.restore(id, &edited).unwrap();
    assert_eq!(restored.timeline, pristine);
    let recovery_id = restored.safety_revision.unwrap().id;
    assert_eq!(
        store.load(recovery_id).unwrap().1.motion_binding(2),
        Some(&dna)
    );
    assert_eq!(
        store.restore(alternate.id, &pristine).unwrap().timeline,
        edited
    );
    assert_eq!(fs::read(&project).unwrap(), project_bytes);
    assert_eq!(fs::read(&old).unwrap(), old_bytes);

    let future = store.directory().join("revision-0005.kbranch");
    let mut future_data = data.clone();
    future_data["id"] = json!(5);
    future_data["timeline_version"] = json!(u32::MAX);
    fs::write(&future, serde_json::to_vec(&future_data).unwrap()).unwrap();
    assert!(store.load(RevisionId::new(5).unwrap()).is_err());
    assert!(store.list().unwrap().first().unwrap().revision.is_err());

    let rig_forge = store.directory().join("revision-0007.kbranch");
    let mut invalid_rig = data.clone();
    invalid_rig["id"] = json!(7);
    invalid_rig["timeline_version"] = json!(21);
    fs::write(&rig_forge, serde_json::to_vec(&invalid_rig).unwrap()).unwrap();
    let err = store.load(RevisionId::new(7).unwrap()).unwrap_err();
    assert!(format!("{err:#}").contains("requires an imported skinning resource"));

    let forge = store.directory().join("revision-0006.kbranch");
    let mut wrong_data = data;
    wrong_data["id"] = json!(6);
    wrong_data["timeline_version"] = json!(9);
    fs::write(&forge, serde_json::to_vec(&wrong_data).unwrap()).unwrap();
    assert!(
        format!("{:#}", store.load(RevisionId::new(6).unwrap()).unwrap_err()).contains("version 9")
    );
}
