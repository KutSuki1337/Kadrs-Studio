use kadrs::{
    branches::BranchStore,
    rhythm::BeatMarker,
    timeline::{AudioClip, Timeline, Title},
};
use serde_json::{json, Value};
use std::fs;

fn cut() -> Timeline {
    let mut t = Timeline::default();
    t.titles.push(Title {
        id: 1,
        text: "Rhythm metadata only".into(),
        start_ms: 0,
        end_ms: 2_500,
        x: 0.1,
        y: 0.2,
        size: 0.1,
        color: [238, 230, 220],
    });
    t
}

#[test]
fn trim_offset_shift_and_snap_use_the_exact_authored_clock() {
    let mut t = cut();
    t.audio.push(AudioClip {
        id: 2,
        path: "Not decoded in this arithmetic test.wav".into(),
        source_duration_ms: 3_900,
        in_ms: 713,
        out_ms: 2_713,
        start_ms: 273,
        gain: 1.0,
        track: 1,
    });
    assert_eq!(t.map_rhythm_sample(2, 114, 41_999).unwrap(), 60_575);
    assert_eq!(t.map_rhythm_sample(2, 0, 0).unwrap(), 13_104);
    assert_eq!(t.map_rhythm_sample(2, 1_999, 47).unwrap(), 109_103);
    assert!(t.map_rhythm_sample(2, 1_999, 48).is_err());
    assert!(t.map_rhythm_sample(2, u64::MAX, 1).is_err());
    assert!(t.map_rhythm_sample(7, 0, 0).is_err());
    let duration = t.duration_ms();
    t.set_beat_markers(vec![
        BeatMarker {
            id: 2,
            sample: 200_000,
        },
        BeatMarker {
            id: 1,
            sample: 60_575,
        },
    ])
    .unwrap();
    // Exactly 60,575 is stored; only edits that use the legacy EDL's
    // integer milliseconds snap to 1262 ms. The out-of-canvas guide stays.
    assert_eq!(t.beat_markers[0].sample, 60_575);
    assert_eq!(t.nearest_beat_ms(1_251, 15), Some(1_262));
    assert_eq!(t.nearest_beat_ms(1_251, 10), None);
    assert_eq!(t.nearest_beat_ms(4_167, 20), None);
    assert_eq!(t.snap_start(1_255, 75, None, 100, 8), 1_262);
    assert_eq!(t.snap_start(1_192, 75, None, 100, 8), 1_187);
    assert_eq!(t.duration_ms(), duration);
}

#[test]
fn beat_projects_are_v12_and_branch_snapshots_do_not_drop_guides() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Rhythm.kadrs");
    let variant = dir.path().join("Rhythm beat.kadrs");
    let old = cut();
    old.save(&path).unwrap();
    let original = fs::read(&path).unwrap();
    let original_version: Value = serde_json::from_slice(&original).unwrap();
    assert_eq!(original_version["version"], 10);
    assert!(original_version["timeline"].get("beat_markers").is_none());
    let mut edited = old.clone();
    let marker = BeatMarker {
        id: 11,
        sample: 12_345,
    };
    edited.set_beat_markers(vec![marker]).unwrap();
    let mut invalid = edited.clone();
    assert!(invalid
        .set_beat_markers(vec![marker, BeatMarker { id: 19, ..marker }])
        .is_err());
    assert_eq!(invalid, edited);
    edited.save(&variant).unwrap();
    assert_eq!(Timeline::load(&variant).unwrap(), edited);

    let mut wrong_schema: Value = serde_json::from_slice(&fs::read(&variant).unwrap()).unwrap();
    assert_eq!(wrong_schema["version"], 12);
    wrong_schema["version"] = json!(11);
    fs::write(&variant, serde_json::to_vec(&wrong_schema).unwrap()).unwrap();
    assert!(format!("{:#}", Timeline::load(&variant).unwrap_err()).contains("Beat markers"));

    let store = BranchStore::for_project(&path).unwrap();
    let first = store.snapshot("До ритма", &old).unwrap();
    let second = store.snapshot("С ритмом", &edited).unwrap();
    let restore = store.restore(second.id, &old).unwrap();
    assert_eq!(restore.timeline, edited);
    assert_eq!(
        store.load(restore.safety_revision.unwrap().id).unwrap().1,
        old
    );
    assert_eq!(store.load(first.id).unwrap().1, old);
    assert_eq!(fs::read(&path).unwrap(), original);
}
