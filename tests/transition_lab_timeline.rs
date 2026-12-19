//! Transition Lab model, clock and persistence tests (no FFmpeg required).
use kadrs::{
    branches::BranchStore,
    foundation::graph::{GraphEase, GraphNodeKind, PortRef, TransitionGraph, TransitionPreset},
    impact::{ImpactPreset, ImpactPulse},
    model::Media,
    projection_settings::{ProjectionDirection, ProjectionEase, TransitionProjection},
    retime::Retime,
    rhythm::BeatMarker,
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    timeline::{Timeline, Transition, TransitionKind, MAX_TRANSITION_GRAPHS},
};
use serde_json::{json, Value};
use std::{fs, path::Path};

fn fixture(dir: &Path, n: usize) -> (Timeline, Vec<u64>) {
    let mut timeline = Timeline::default();
    (timeline.base.width, timeline.base.height, timeline.base.fps) = (320, 180, 29);
    let ids = (0..n)
        .map(|i| {
            let path = dir.join(format!("Клип #{i}.mkv"));
            // Valid source references for save/branch tests, not decoded.
            fs::write(&path, b"placeholder").unwrap();
            timeline
                .append_video(Media {
                    path,
                    duration_ms: 1_000,
                    has_audio: i % 2 == 0,
                })
                .unwrap()
        })
        .collect();
    (timeline, ids)
}

fn candidate() -> TransitionPreset {
    TransitionPreset {
        version: 1,
        name: "Редактируемый A+B".to_owned(),
        graph: TransitionGraph::crossfade(GraphEase::Smooth),
        published: Vec::new(),
        animation: None,
        outgoing_hold: None,
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn typed_install_durations_and_other_kinds_are_atomic_and_keep_seam_clock() {
    let dir = tempfile::tempdir().unwrap();
    let (mut t, ids) = fixture(dir.path(), 3);
    let left = ids[0];
    let previous = t.clone();
    assert!(t
        .set_transition(left, Some((TransitionKind::Graph, 300)))
        .is_err());
    assert_eq!(t, previous);
    let preset = candidate();
    t.set_transition_graph(left, 300, preset.clone()).unwrap();
    assert_eq!(t.transition_graph(left), Some(&preset));
    assert!(!TransitionKind::Graph.is_projective());
    let mut flat = previous;
    flat.set_transition(left, Some((TransitionKind::Dissolve, 300)))
        .unwrap();
    assert_eq!(t.video_spans(), flat.video_spans());
    assert_eq!(t.duration_ms(), 2_700);
    assert_eq!(t.duration_ms(), flat.duration_ms());
    assert_eq!(t.video_spans()[1].start_ms, 700);
    t.set_transition(left, Some((TransitionKind::Graph, 440)))
        .unwrap();
    assert_eq!(t.transition_graph(left), Some(&preset));
    let saved = t.clone();
    let mut one_sided = preset.clone();
    let a = one_sided
        .graph
        .nodes
        .iter()
        .find(|node| matches!(node.kind, GraphNodeKind::SourceA))
        .unwrap()
        .id;
    one_sided.graph.output = PortRef::rgba(a);
    assert!(t.set_transition_graph(left, 300, one_sided).is_err());
    assert_eq!(t, saved);
    assert!(t.set_transition_graph(left, 999, preset.clone()).is_err());
    assert!(t
        .set_transition(left, Some((TransitionKind::Graph, 1)))
        .is_err());
    assert_eq!(t, saved);

    let projection = TransitionProjection {
        direction: ProjectionDirection::Right,
        ease: ProjectionEase::Linear,
        strength: 90,
    };
    t.set_transition_with_projection(
        left,
        Some((TransitionKind::PerspectiveFlip, 400, projection)),
    )
    .unwrap();
    assert!(t.transition_graphs.is_empty());
    assert_eq!(t.transition_projection(left), projection);
    t.set_transition_graph(left, 400, preset).unwrap();
    assert!(t.transition_projections.is_empty());
    t.set_transition(left, None).unwrap();
    assert!(t.transitions.is_empty() && t.transition_graphs.is_empty());
    t.validate().unwrap();
}

#[test]
fn split_retime_resize_gap_and_reorder_apply_same_lifecycle_to_graph_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let (mut t, ids) = fixture(dir.path(), 3);
    let preset = candidate();
    t.set_transition_graph(ids[0], 350, preset.clone()).unwrap();
    let duration = t.duration_ms();
    let split = t.split_video(0, 320).unwrap();
    assert_eq!(t.duration_ms(), duration);
    assert_eq!(t.transition_graph(ids[0]), None);
    assert_eq!(t.transition_graph(split), Some(&preset));
    assert_eq!(t.video_spans()[2].start_ms, 650);
    let old = t.clone();
    assert!(t.set_gap_before(ids[1], 70).is_err());
    assert!(t.move_primary(ids[1], 800).is_err());
    assert_eq!(t, old);
    t.base.width = 640;
    t.base.height = 360;
    t.base.fps = 60;
    t.repair_transitions();
    assert_eq!(t.transition_graph(split), Some(&preset));
    t.set_primary_retime(split, Retime::Forward { speed: 4.0 })
        .unwrap();
    assert_eq!(t.transitions[0].duration_ms, 170 - t.min_transition_ms());
    assert_eq!(t.transition_graph(split), Some(&preset));
    let mut deleted = t.clone();
    deleted.base.remove(2).unwrap(); // remove B, leaving a different following clip
    deleted.repair_transitions();
    assert_eq!(deleted.transition_graph(split), Some(&preset));
    assert_eq!(deleted.base.clips[2].id, ids[2]);
    deleted.base.remove(1).unwrap(); // remove the left owner of the graph
    deleted.repair_transitions();
    assert!(deleted.transitions.is_empty() && deleted.transition_graphs.is_empty());
    deleted.validate().unwrap();

    t.base.move_clip(1, 3).unwrap();
    t.repair_transitions();
    assert!(t.transitions.is_empty());
    assert!(t.transition_graphs.is_empty());
    t.validate().unwrap();
}

#[test]
fn overflow_rollbacks_restore_removed_or_moved_graph_payload_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let (mut t, ids) = fixture(dir.path(), 2);
    t.set_transition_graph(ids[0], 250, candidate()).unwrap();
    // Valid only while the existing overlap is preserved. Splitting far into
    // the left clip tentatively moves the seam to a 1 ms tail that cannot
    // host Graph; removing it would overflow the total project clock.
    t.set_gap_before(ids[0], u64::MAX - 1_800).unwrap();
    t.validate().unwrap();
    assert_eq!(t.duration_ms(), u64::MAX - 50);
    let snapshot = t.clone();
    assert!(t.split_video(0, 999).is_err());
    assert_eq!(t, snapshot);
    assert!(t
        .set_primary_retime(ids[0], Retime::Forward { speed: 0.5 })
        .is_err());
    assert_eq!(t, snapshot);
    assert!(t.set_transition(ids[0], None).is_err());
    assert_eq!(t, snapshot);
    t.validate().unwrap();
}

#[test]
fn graph_schema_v14_round_trips_and_revisions_restore_exact_timeline() {
    let dir = tempfile::tempdir().unwrap();
    let (mut t, ids) = fixture(dir.path(), 2);
    let legacy = dir.path().join("vanilla.kadrs");
    t.save(&legacy).unwrap();
    let json = read_json(&legacy);
    assert_eq!(json["version"], 10);
    assert!(json["timeline"].get("transition_graphs").is_none());
    assert_eq!(Timeline::load(&legacy).unwrap(), t);
    t.set_impact_pulses(vec![ImpactPulse::from_preset(
        1,
        48_000,
        ImpactPreset::default(),
    )
    .unwrap()])
        .unwrap();
    let v11 = dir.path().join("impact-only.kadrs");
    t.save(&v11).unwrap();
    assert_eq!(read_json(&v11)["version"], 11);
    assert_eq!(Timeline::load(&v11).unwrap(), t);
    t.set_beat_markers(vec![BeatMarker {
        id: 1,
        sample: 73_001,
    }])
    .unwrap();
    let v12 = dir.path().join("rhythm.kadrs");
    t.save(&v12).unwrap();
    assert_eq!(read_json(&v12)["version"], 12);
    assert_eq!(Timeline::load(&v12).unwrap(), t);
    let brush = TemporalStroke {
        id: 1,
        start_ms: 10,
        end_ms: 80,
        mode: TemporalMode::Freeze { anchor_ms: 90 },
        points: vec![BrushPoint { x: 0.4, y: 0.5 }],
        radius: 0.2,
        feather: 0.5,
        strength: 1.0,
    };
    t.set_temporal_strokes(ids[0], vec![brush]).unwrap();
    let v13 = dir.path().join("brush-only.kadrs");
    t.save(&v13).unwrap();
    assert_eq!(read_json(&v13)["version"], 13);
    assert_eq!(Timeline::load(&v13).unwrap(), t);
    let previous = t.clone();
    t.set_transition_graph(ids[0], 333, candidate()).unwrap();
    let path = dir.path().join("Кадры # v14.kadrs");
    t.save(&path).unwrap();
    let bytes = fs::read(&path).unwrap();
    let document = read_json(&path);
    assert_eq!(document["version"], 14);
    assert_eq!(document["timeline"]["transitions"][0]["kind"], "Graph");
    assert_eq!(
        document["timeline"]["transition_graphs"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(Timeline::load(&path).unwrap(), t);
    let store = BranchStore::for_project(&path).unwrap();
    let revision = store.snapshot("Граф и кисть", &t).unwrap();
    let (_, branch) = store.load(revision.id).unwrap();
    assert_eq!(branch, t);
    let restored = store.restore(revision.id, &previous).unwrap();
    assert_eq!(restored.timeline, t);
    let (_, backup) = store.load(restored.safety_revision.unwrap().id).unwrap();
    assert_eq!(backup, previous);
    assert_eq!(fs::read(&path).unwrap(), bytes);
    let mut removed = t.clone();
    removed.set_transition(ids[0], None).unwrap();
    let removed_path = dir.path().join("graph-removed.kadrs");
    removed.save(&removed_path).unwrap();
    assert_eq!(read_json(&removed_path)["version"], 13);
    assert_eq!(removed, previous);
}

#[test]
fn malformed_graph_documents_are_not_silently_normalized() {
    let dir = tempfile::tempdir().unwrap();
    let (mut t, ids) = fixture(dir.path(), 2);
    let preset = candidate();
    t.set_transition_graph(ids[0], 300, preset.clone()).unwrap();
    let path = dir.path().join("strict.kadrs");
    t.save(&path).unwrap();
    let good = fs::read_to_string(&path).unwrap();
    let good_doc = read_json(&path);
    assert_eq!(good_doc["version"], 14);
    for version in 10..=13 {
        let mut bad = good_doc.clone();
        bad["version"] = json!(version);
        fs::write(&path, serde_json::to_vec(&bad).unwrap()).unwrap();
        assert!(format!("{:#}", Timeline::load(&path).unwrap_err()).contains("Transition Lab"));
        bad["timeline"]
            .as_object_mut()
            .unwrap()
            .remove("transition_graphs");
        fs::write(&path, serde_json::to_vec(&bad).unwrap()).unwrap();
        assert!(format!("{:#}", Timeline::load(&path).unwrap_err()).contains("Transition Lab"));
    }
    let mut orphan = good_doc.clone();
    orphan["timeline"]["transitions"][0]["kind"] = json!("Dissolve");
    fs::write(&path, serde_json::to_vec(&orphan).unwrap()).unwrap();
    assert!(format!("{:#}", Timeline::load(&path).unwrap_err()).contains("no Graph seam"));
    let mut missing = good_doc.clone();
    missing["timeline"]
        .as_object_mut()
        .unwrap()
        .remove("transition_graphs");
    fs::write(&path, serde_json::to_vec(&missing).unwrap()).unwrap();
    assert!(format!("{:#}", Timeline::load(&path).unwrap_err())
        .contains("has no Transition Lab preset"));
    let dup = format!(
        "\"transition_graphs\": {{\n \"{}\": {},",
        ids[0],
        serde_json::to_string(&preset).unwrap()
    );
    let duplicate = good.replacen("\"transition_graphs\": {", &dup, 1);
    assert_ne!(duplicate, good);
    fs::write(&path, &duplicate).unwrap();
    assert!(format!("{:#}", Timeline::load(&path).unwrap_err())
        .contains("Repeated Transition Lab seam"));
    let named_once = format!("\"name\": {}", serde_json::to_string(&preset.name).unwrap());
    let named_twice = format!("\"name\": \"discarded\", {named_once}");
    let duplicate_field = good.replacen(&named_once, &named_twice, 1);
    assert_ne!(duplicate_field, good);
    fs::write(&path, &duplicate_field).unwrap();
    assert!(format!("{:#}", Timeline::load(&path).unwrap_err()).contains("duplicate field"));
}

#[test]
fn graph_count_is_bounded_and_raw_missing_payloads_cannot_become_live() {
    let dir = tempfile::tempdir().unwrap();
    let (mut t, ids) = fixture(dir.path(), MAX_TRANSITION_GRAPHS + 2);
    let preset = candidate();
    for &id in &ids[..MAX_TRANSITION_GRAPHS] {
        t.set_transition_graph(id, 120, preset.clone()).unwrap();
    }
    let before = t.clone();
    assert!(t
        .set_transition_graph(ids[MAX_TRANSITION_GRAPHS], 120, preset.clone())
        .is_err());
    assert_eq!(t, before);
    t.set_transition_graph(ids[0], 150, preset.clone()).unwrap();
    assert_eq!(t.transition_graphs.len(), MAX_TRANSITION_GRAPHS);
    t.validate().unwrap();
    let mut malformed = t.clone();
    malformed.transition_graphs.remove(&ids[0]);
    assert!(malformed.validate().is_err());
    assert!(malformed
        .set_transition(ids[0], Some((TransitionKind::Graph, 240)))
        .is_err());
    let (mut raw, ids) = fixture(dir.path(), 2);
    raw.transition_graphs.insert(ids[0], preset);
    assert!(raw.transition_graph(ids[0]).is_none());
    assert!(raw.validate().is_err());
    assert!(raw
        .set_transition(ids[0], Some((TransitionKind::Graph, 240)))
        .is_err());
    raw.transitions.push(Transition {
        after_id: ids[1],
        kind: TransitionKind::Graph,
        duration_ms: 250,
    });
    raw.repair_transitions();
    assert!(raw.transitions.is_empty());
    assert!(raw.transition_graphs.is_empty());
}
