//! Public save, branch and autosave APIs retain the exact non-destructive edit.
use kadrs::{
    branches::BranchStore,
    branches_compare::{MergeKey, MergePlan, MergeStatus},
    model::Media,
    recovery::RecoveryStore,
    timeline::Timeline,
};
use serde_json::Value;
use std::{fs, path::Path};

fn fixture(dir: &Path) -> (Timeline, u64) {
    let mut t = Timeline::default();
    t.base.fps = 120;
    for (name, duration_ms) in [("same original.mkv", 4100), ("other original.mkv", 3300)] {
        t.append_video(Media {
            path: dir.join(name),
            duration_ms,
            has_audio: true,
        })
        .unwrap();
    }
    let id = t.base.clips[0].id;
    t.base.clips[0].in_ms = 1133;
    t.base.clips[0].out_ms = 3037;
    t.validate().unwrap();
    (t, id)
}

#[test]
fn branch_restore_and_autosave_keep_link_and_j_l_edit_without_copying_media() {
    let d = tempfile::tempdir().unwrap();
    let (main, video_id) = fixture(d.path());
    let original = main.base.clips[0].media.path.clone();
    let other = main.base.clips[1].media.path.clone();
    // Metadata identity only here; real original streams are independently
    // decoded in linked_audio_clock_e2e.
    fs::write(&original, b"original bytes").unwrap();
    fs::write(&other, b"other bytes").unwrap();
    let project = d.path().join("Night.kadrs");
    main.save(&project).unwrap();
    let branches = BranchStore::for_project(&project).unwrap();
    let original_revision = branches.snapshot("V1 original", &main).unwrap();
    let mut edited = main.clone();
    let audio_id = edited.detach_source_audio(video_id, 2, 0).unwrap();
    edited
        .update_detached_audio(audio_id, 1133, 3357, 0, 0.75)
        .unwrap();
    let split_revision = branches.snapshot("V1 audio L", &edited).unwrap();
    assert_eq!(branches.load(split_revision.id).unwrap().1, edited);
    let restored = branches.restore(original_revision.id, &edited).unwrap();
    assert_eq!(restored.timeline, main);
    assert_eq!(
        branches
            .load(restored.safety_revision.unwrap().id)
            .unwrap()
            .1,
        edited
    );
    let recovering = RecoveryStore::for_project(&project).unwrap();
    recovering.snapshot(&edited).unwrap();
    assert_eq!(recovering.load().unwrap(), Some(edited.clone()));
    assert_eq!(Timeline::load(&project).unwrap(), main);
    edited.save(&project).unwrap();
    assert_eq!(Timeline::load(&project).unwrap(), edited);
    assert_eq!(recovering.load().unwrap(), None);
    let saved: Value = serde_json::from_slice(&fs::read(&project).unwrap()).unwrap();
    assert_eq!(saved["version"], 15);
    for entry in fs::read_dir(branches.directory()).unwrap() {
        let entry = entry.unwrap();
        assert_eq!(entry.path().extension().unwrap(), "kbranch");
    }
    assert_eq!(fs::read(&original).unwrap(), b"original bytes");
    assert_eq!(fs::read(&other).unwrap(), b"other bytes");
    assert_eq!(
        fs::read_dir(d.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|f| f.path().extension().is_some_and(|ext| ext == "mkv"))
            .count(),
        2,
    );
}

#[test]
fn selective_merge_only_transfers_a_gain_for_the_same_unchanged_live_binding() {
    let d = tempfile::tempdir().unwrap();
    let (legacy, video_id) = fixture(d.path());
    let mut base = legacy.clone();
    let id = base.detach_source_audio(video_id, 1, 0).unwrap();
    let mut incoming = base.clone();
    incoming
        .update_detached_audio(id, 1133, 3037, 0, 0.3)
        .unwrap();
    let compare = MergePlan::compare(Some(&base), &base, &incoming).unwrap();
    let key = MergeKey::AudioGain(id);
    assert_eq!(compare.rows()[0].status, MergeStatus::Incoming);
    assert_eq!(compare.apply(&base, &[key]).unwrap(), incoming);

    incoming.detached_audio.get_mut(&id).unwrap().stream_index = 2;
    let compare = MergePlan::compare(Some(&base), &base, &incoming).unwrap();
    assert_eq!(
        compare.rows().iter().find(|r| r.key == key).unwrap().status,
        MergeStatus::Unsupported
    );
    assert!(compare
        .rows()
        .iter()
        .any(|r| r.key == MergeKey::Other && r.status == MergeStatus::Unsupported));
    assert!(compare.apply(&base, &[key]).is_err());
    let incompatible = MergePlan::compare(Some(&legacy), &legacy, &incoming).unwrap();
    assert!(incompatible
        .rows()
        .iter()
        .any(|r| r.key == MergeKey::TimelineStructure));
    assert!(incompatible.apply(&legacy, &[key]).is_err());

    let mut moved = base.clone();
    moved
        .update_detached_audio(id, 1183, 3037, 50, 0.8)
        .unwrap();
    let compare = MergePlan::compare(Some(&base), &base, &moved).unwrap();
    assert!(compare.apply(&base, &[key]).is_err());
}
