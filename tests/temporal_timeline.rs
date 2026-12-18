use kadrs::{
    branches::BranchStore,
    model::Media,
    retime::Retime,
    rhythm::BeatMarker,
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    timeline::Timeline,
};
use serde_json::{json, Value};
use std::fs;

fn stroke(id: u64) -> TemporalStroke {
    TemporalStroke {
        id,
        start_ms: 900,
        end_ms: 1300,
        mode: TemporalMode::Freeze { anchor_ms: 1700 },
        points: vec![
            BrushPoint { x: 0.4, y: 0.37 },
            BrushPoint { x: 0.69, y: 0.53 },
        ],
        radius: 0.09,
        feather: 0.5,
        strength: 1.0,
    }
}

fn base(dir: &std::path::Path) -> (Timeline, u64) {
    // Metadata-only test; the real FFmpeg tests use a valid encoded fixture.
    let path = dir.join("source.mov");
    fs::write(&path, "test placeholder not decoded").unwrap();
    let mut t = Timeline::default();
    let id = t
        .append_video(Media {
            path,
            duration_ms: 2_500,
            has_audio: false,
        })
        .unwrap();
    t.base.clips[0].in_ms = 500;
    t.base.clips[0].out_ms = 2000;
    (t, id)
}

#[test]
fn absolute_strokes_follow_source_trim_and_split_without_rewriting_donors() {
    let dir = tempfile::tempdir().unwrap();
    let (mut t, left_id) = base(dir.path());
    let original = stroke(1);
    t.set_temporal_strokes(left_id, vec![original.clone()])
        .unwrap();
    let before = t.duration_ms();
    let right_id = t.split_video(0, 1130).unwrap();
    assert_eq!(t.duration_ms(), before);
    assert_eq!(t.temporal_strokes_for(left_id), [original.clone()]);
    assert_eq!(t.temporal_strokes_for(right_id), [original.clone()]);
    let a = original.trimmed_local(500, 1130).unwrap();
    assert_eq!((a.start_ms, a.end_ms), (400, 630));
    assert_eq!(a.mode, TemporalMode::Freeze { anchor_ms: 629 });
    let b = original.trimmed_local(1130, 2000).unwrap();
    assert_eq!((b.start_ms, b.end_ms), (0, 170));
    assert_eq!(b.mode, TemporalMode::Freeze { anchor_ms: 570 });
    t.set_primary_retime(right_id, Retime::Forward { speed: 2.0 })
        .unwrap();
    assert!(!t.temporal_enabled(right_id));
    assert!(t.temporal_enabled(left_id));
    assert_eq!(t.temporal_strokes_for(right_id), [original.clone()]);
    t.base.remove(1).unwrap();
    t.repair_tracks_fx();
    assert!(t.temporal_strokes_for(right_id).is_empty());
    assert_eq!(t.temporal_strokes_for(left_id), [original]);
    t.validate().unwrap();
}

#[test]
fn only_brush_uses_v13_and_snapshots_keep_post_rhythm_geometry() {
    let dir = tempfile::tempdir().unwrap();
    let (mut t, id) = base(dir.path());
    t.set_beat_markers(vec![BeatMarker {
        id: 1,
        sample: 30_000,
    }])
    .unwrap();
    let path = dir.path().join("old rhythm.kadrs");
    let new = dir.path().join("new brush.kadrs");
    t.save(&path).unwrap();
    let plain = fs::read(&path).unwrap();
    let mut baseline: Value = serde_json::from_slice(&plain).unwrap();
    assert_eq!(baseline["version"], 12);
    assert!(baseline["timeline"].get("temporal_strokes").is_none());
    let old = t.clone();
    let valid = stroke(4);
    t.set_temporal_strokes(id, vec![valid.clone()]).unwrap();
    let broken = TemporalStroke {
        radius: f32::NAN,
        ..valid
    };
    assert!(t.set_temporal_strokes(id, vec![broken]).is_err());
    assert_eq!(t.temporal_strokes_for(id), [stroke(4)]);
    assert!(t.set_temporal_strokes(5000, vec![stroke(4)]).is_err());
    t.save(&new).unwrap();
    assert_eq!(Timeline::load(&new).unwrap(), t);
    baseline = serde_json::from_slice(&fs::read(&new).unwrap()).unwrap();
    assert_eq!(baseline["version"], 13);
    baseline["version"] = json!(12);
    fs::write(&new, serde_json::to_vec(&baseline).unwrap()).unwrap();
    assert!(format!("{:#}", Timeline::load(&new).unwrap_err()).contains("Temporal Brush"));

    let store = BranchStore::for_project(&path).unwrap();
    let revision = store.snapshot("Есть кисть", &t).unwrap();
    let restored = store.restore(revision.id, &old).unwrap();
    assert_eq!(restored.timeline, t);
    assert_eq!(
        store.load(restored.safety_revision.unwrap().id).unwrap().1,
        old
    );
    assert_eq!(fs::read(&path).unwrap(), plain);
}
