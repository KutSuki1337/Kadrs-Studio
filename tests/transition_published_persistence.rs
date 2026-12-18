use anyhow::Result;
use kadrs::{
    branches::BranchStore,
    branches_compare::{MergeKey, MergePlan, MergeStatus},
    catalog_portable::{verify_portable_copy, write_portable_copy},
    foundation::graph::{NodeId, PublishedField, PublishedParameter, TransitionPreset},
    model::Media,
    recovery::RecoveryStore,
    timeline::{Timeline, TransitionKind},
    track_locks::Lane,
};
use serde_json::Value;
use std::{fs, path::Path, sync::atomic::AtomicBool};

const EDGE: NodeId = NodeId(5);
const FEATHER: PublishedField = PublishedField::RevealFeather;

fn fixture(dir: &Path) -> Result<(Timeline, u64)> {
    let mut t = Timeline::default();
    t.base.fps = 60;
    t.base.width = 640;
    t.base.height = 360;
    let mut left = 0;
    for (i, name) in ["слева clip.mp4", "справа clip.mp4", "дальний clip.mp4"]
        .into_iter()
        .enumerate()
    {
        let path = dir.join(name);
        fs::write(&path, format!("standalone source sentinel {i}\n"))?;
        let id = t.append_video(Media {
            path,
            has_audio: true,
            duration_ms: 2_000,
        })?;
        if i == 0 {
            left = id;
        }
        t.trim_video(i, 200, 1_600)?;
    }
    t.set_gap_before(left, 132)?;
    t.set_transition_graph(left, 496, TransitionPreset::sweep())?;
    t.validate()?;
    Ok((t, left))
}
fn publish(mut p: TransitionPreset) -> Result<TransitionPreset> {
    p.publish_parameter(PublishedParameter {
        node: EDGE,
        field: FEATHER,
        label: "Мягкость края".into(),
    })?;
    Ok(p)
}
fn read(p: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(p)?)?)
}

#[test]
fn nested_preset_v2_alone_enables_project_v31_and_unpublish_keeps_real_value() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (mut t, id) = fixture(home.path())?;
    let project = home.path().join("Чистый проект.kadrs");
    t.save(&project)?;
    let old = fs::read(&project)?;
    assert_eq!(read(&project)?["version"], 14);
    let old_graph = t.transition_graph(id).unwrap().clone();
    let old_spans = t.video_spans();
    let old_edges = t.transitions.clone();
    let variant = publish(old_graph.clone())?;
    assert_eq!(variant.graph, old_graph.graph);
    assert_eq!(variant.version, 2);
    t.set_transition_graph(id, 496, variant)?;
    t.save(&project)?;
    let new = read(&project)?;
    assert_eq!(new["version"], 31);
    assert_eq!(t.video_spans(), old_spans);
    assert_eq!(t.transitions, old_edges);
    assert_eq!(Timeline::load(&project)?, t);
    let mut revised = t.transition_graph(id).unwrap().clone();
    revised.set_published_value(EDGE, FEATHER, 0.23)?;
    t.set_transition_graph(id, 496, revised.clone())?;
    assert_eq!(
        t.transition_graph(id)
            .unwrap()
            .published_value(EDGE, FEATHER),
        Some(0.23)
    );
    assert_eq!(t.video_spans(), old_spans);
    let mut lock = t.clone();
    lock.set_edit_lock(Lane::V1, true)?;
    let exact = lock.clone();
    revised.set_published_value(EDGE, FEATHER, 0.1)?;
    assert!(lock.set_transition_graph(id, 496, revised).is_err());
    assert_eq!(lock, exact);
    let mut unpublish = t.transition_graph(id).unwrap().clone();
    let value = unpublish.graph.clone();
    unpublish.unpublish_parameter(EDGE, FEATHER)?;
    assert_eq!(unpublish.graph, value);
    assert_eq!(unpublish.version, 1);
    assert_ne!(unpublish.graph, old_graph.graph);
    t.set_transition_graph(id, 496, unpublish)?;
    t.save(&project)?;
    assert_eq!(read(&project)?["version"], 14);
    assert_ne!(fs::read(&project)?, old);
    t.set_transition_graph(id, 496, old_graph)?;
    t.save(&project)?;
    assert_eq!(fs::read(&project)?, old);
    Ok(())
}

#[test]
fn mismatched_project_schema_and_failed_graph_apply_are_strict_no_ops() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (mut t, id) = fixture(home.path())?;
    let bad = home.path().join("invalid.kadrs");
    let flat = home.path().join("Legacy.KADRS");
    t.save(&flat)?;
    let orig = read(&flat)?;
    let variant = publish(t.transition_graph(id).unwrap().clone())?;
    t.set_transition_graph(id, 496, variant.clone())?;
    let path = home.path().join("Published.kadrs");
    t.save(&path)?;
    let doc = read(&path)?;
    for legacy in [14, 28, 29, 30] {
        let mut older = doc.clone();
        older["version"] = legacy.into();
        fs::write(&bad, serde_json::to_vec(&older)?)?;
        let err = format!("{:#}", Timeline::load(&bad).unwrap_err());
        assert!(
            err.contains("require timeline version 31"),
            "{legacy}: {err}"
        );
    }
    let mut unsupported = orig;
    unsupported["version"] = 31.into();
    fs::write(&bad, serde_json::to_vec(&unsupported)?)?;
    assert!(format!("{:#}", Timeline::load(&bad).unwrap_err())
        .contains("requires published Transition Lab"));
    let mut wrong = variant;
    wrong.published[0].node = NodeId(1);
    let before = t.clone();
    assert!(t.set_transition_graph(id, 496, wrong).is_err());
    assert_eq!(t, before);
    assert_eq!(t.transitions[0].kind, TransitionKind::Graph);
    Ok(())
}

#[test]
fn preset_metadata_visible_while_roundtrip_branches_recovery_and_real_portable_keep_alias(
) -> Result<()> {
    let home = tempfile::tempdir()?;
    let (old, id) = fixture(home.path())?;
    let p = home.path().join("Branches.kadrs");
    old.save(&p)?;
    let sealed = fs::read(&p)?;
    let store = BranchStore::for_project(&p)?;
    let baseline = store.snapshot("До публикации ручки", &old)?;
    let mut stage = old.clone();
    let variant = publish(old.transition_graph(id).unwrap().clone())?;
    stage.set_transition_graph(id, 496, variant.clone())?;
    let named = store.snapshot("Опубликован край", &stage)?;
    let path = home.path().join("My edge.ktransition");
    variant.save_new(&path)?;
    assert_eq!(TransitionPreset::load(&path)?, variant);
    assert!(variant.save_new(&path).is_err());
    assert_eq!(store.load(named.id)?.1, stage);
    assert_eq!(store.restore(named.id, &old)?.timeline, stage);
    assert!(store
        .snapshot_child("Нельзя выдать за обычные правки V1", &stage, baseline.id)
        .is_err());
    let plan = MergePlan::compare(Some(&old), &old, &stage)?;
    let row = plan
        .rows()
        .iter()
        .find(|r| r.key == MergeKey::Transition(id))
        .unwrap();
    assert_eq!(row.status, MergeStatus::Incoming);
    assert_ne!(row.incoming, row.current);
    assert!(row.incoming.contains("ручек: 1"));
    assert!(row
        .note
        .as_ref()
        .is_some_and(|n| n.contains("опубликованные ручки")));
    // Existing legacy explicit selective workflow can transfer the complete
    // valid Graph payload; confirmed sibling mode above stays read-only.
    assert_eq!(plan.apply(&old, &[MergeKey::Transition(id)])?, stage);
    let db = RecoveryStore::for_project(&p)?;
    db.snapshot(&stage)?;
    assert_eq!(db.load()?.unwrap(), stage);
    let cancel = AtomicBool::new(false);
    let portable = home.path().join("Portable view");
    let entry = write_portable_copy(&stage, &portable, &cancel)?;
    assert_eq!(verify_portable_copy(&portable, &cancel)?, entry);
    let moved = home.path().join("Moved view");
    fs::rename(&portable, &moved)?;
    for clip in &old.base.clips {
        fs::remove_file(&clip.media.path)?;
    }
    let entry = verify_portable_copy(&moved, &cancel)?;
    let reopened = Timeline::load(&entry.project_file)?;
    assert_eq!(reopened.transition_graph(id), Some(&variant));
    assert_eq!(reopened.video_spans(), old.video_spans());
    assert!(reopened
        .base
        .clips
        .iter()
        .all(|clip| clip.media.path.starts_with(&moved)));
    assert_eq!(fs::read(&p)?, sealed);
    Ok(())
}
