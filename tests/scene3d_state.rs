//! Public branch/autosave and merge integration for true scenes.
use kadrs::{
    branches::BranchStore,
    branches_compare::{MergeKey, MergePlan, MergeStatus},
    model::Media,
    recovery::RecoveryStore,
    timeline::Timeline,
};
use serde_json::Value;
use std::fs;

#[test]
fn branch_and_autosave_keep_live_scene_identity_and_trim_without_media_copies() {
    let dir = tempfile::tempdir().unwrap();
    let mut cut = Timeline::default();
    let path = dir.path().join("Existing Cut.kadrs");
    let original = dir.path().join("original footage.mp4");
    fs::write(&original, b"unchanged original bytes").unwrap();
    cut.append_video(Media {
        path: original.clone(),
        duration_ms: 8_000,
        has_audio: true,
    })
    .unwrap();
    cut.save(&path).unwrap();
    let disk_before = fs::read(&path).unwrap();
    let store = BranchStore::for_project(&path).unwrap();
    let legacy = store.snapshot("Original", &cut).unwrap();
    let legacy_cut = cut.clone();

    let id = cut.new_scene_3d("Night geometry".into()).unwrap();
    let first = cut.add_scene_clip(id, 1_000, 0, 1_500).unwrap();
    let second = cut.add_scene_clip(id, 5_000, 300, 1_800).unwrap();
    assert_ne!(first, second);
    let initial_scene = store.snapshot("Initial 3D", &cut).unwrap();
    let saved_placements = cut.scene_clips.clone();
    assert_eq!(cut.duration_ms(), 8_000);
    let before_rerender = cut.clone();
    let mut changed = cut.scenes3d.get(&id).unwrap().clone();
    changed.camera.position[0] += 1.0;
    cut.update_scene_3d(id, changed).unwrap();
    assert!(cut.scenes3d[&id].revision > before_rerender.scenes3d[&id].revision);
    assert_eq!(cut.scene_clips, saved_placements);
    assert_eq!(cut.base, legacy_cut.base);
    let edited = store.snapshot("Scene revision two", &cut).unwrap();
    assert_eq!(store.load(edited.id).unwrap().1, cut);
    assert_eq!(store.load(initial_scene.id).unwrap().1, before_rerender);

    let restoring = store.restore(legacy.id, &cut).unwrap();
    assert_eq!(restoring.timeline, legacy_cut);
    assert_eq!(
        store.load(restoring.safety_revision.unwrap().id).unwrap().1,
        cut
    );
    let recovery = RecoveryStore::for_project(&path).unwrap();
    recovery.snapshot(&cut).unwrap();
    assert_eq!(recovery.load().unwrap(), Some(cut.clone()));
    assert_eq!(fs::read(&path).unwrap(), disk_before);
    assert_eq!(Timeline::load(&path).unwrap(), legacy_cut);
    cut.save(&path).unwrap();
    let bytes = fs::read(&path).unwrap();
    let serialized: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(serialized["version"], 16);
    assert_eq!(Timeline::load(&path).unwrap(), cut);
    assert_eq!(recovery.load().unwrap(), None);
    assert_eq!(fs::read(&original).unwrap(), b"unchanged original bytes");
    assert_eq!(
        fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|f| f.path().extension().is_some_and(|ext| ext == "mp4"))
            .count(),
        1,
    );
}

#[test]
fn selective_merge_only_adopts_unrelated_changes_not_scene_graph_or_placement() {
    let dir = tempfile::tempdir().unwrap();
    let mut base = Timeline::default();
    let clip = base
        .append_video(Media {
            path: dir.path().join("original.mp4"),
            duration_ms: 6_000,
            has_audio: true,
        })
        .unwrap();
    let id = base.new_scene_3d("Independent scene".into()).unwrap();
    let placed = base.add_scene_clip(id, 1_000, 0, 1_000).unwrap();
    let mut incoming = base.clone();
    let mut changed = incoming.scenes3d[&id].clone();
    changed.light.intensity = 0.21;
    incoming.update_scene_3d(id, changed).unwrap();
    incoming.edit_scene_clip(placed, 1_400, 50, 1_050).unwrap();
    incoming.base.clips[0].volume = 0.70;
    let plan = MergePlan::compare(Some(&base), &base, &incoming).unwrap();
    for key in [MergeKey::Other, MergeKey::TimelineStructure] {
        assert_eq!(
            plan.rows()
                .iter()
                .find(|row| row.key == key)
                .unwrap()
                .status,
            MergeStatus::Unsupported,
        );
        assert!(plan.apply(&base, &[key]).is_err());
    }
    let amended = plan.apply(&base, &[MergeKey::ClipVolume(clip)]).unwrap();
    assert_eq!(amended.scenes3d, base.scenes3d);
    assert_eq!(amended.scene_clips, base.scene_clips);
    assert_eq!(amended.base.clips[0].volume, 0.70);
}
