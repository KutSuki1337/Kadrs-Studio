use kadrs::{
    branches::BranchStore,
    impact::ImpactPulse,
    timeline::{Timeline, Title},
};
use serde_json::{json, Value};
use std::fs;

fn pulse(id: u64, peak_sample: u64) -> ImpactPulse {
    ImpactPulse {
        id,
        peak_sample,
        attack_samples: 4_800,
        hold_samples: 1_200,
        decay_samples: 9_600,
        intensity: 0.75,
        flash: 1.0,
        duck: 0.5,
    }
}

fn timeline() -> Timeline {
    let mut t = Timeline::default();
    t.titles.push(Title {
        id: 1,
        text: "Снимок без исходного медиа".into(),
        start_ms: 0,
        end_ms: 1_000,
        x: 0.12,
        y: 0.15,
        size: 0.09,
        color: [230, 220, 200],
    });
    t
}

#[test]
fn legacy_projects_remain_v10_and_only_authored_impact_uses_v11() {
    fn object(path: &std::path::Path) -> Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old.kadrs");
    let new = dir.path().join("новый.kadrs");
    let mut t = timeline();
    t.save(&old).unwrap();
    let immutable = fs::read(&old).unwrap();
    assert_eq!(object(&old)["version"], 10);
    assert!(object(&old)["timeline"].get("impact_pulses").is_none());
    assert_eq!(Timeline::load(&old).unwrap(), t);
    assert_eq!(fs::read(&old).unwrap(), immutable);
    t.set_impact_pulses(vec![pulse(12, 72_000), pulse(9, 24_000)])
        .unwrap();
    assert_eq!(t.impact_pulses, [pulse(9, 24_000), pulse(12, 72_000)]);
    assert_eq!(t.duration_ms(), 1_000);
    assert_eq!(t.impact_canvas_end_sample(), 48_000);
    t.save(&new).unwrap();
    assert_eq!(object(&new)["version"], 11);
    assert_eq!(Timeline::load(&new).unwrap(), t);
    assert_eq!(fs::read(&old).unwrap(), immutable);
    // Do not silently interpret an Impact payload as v10 when it cannot
    // have originated in that version and would be dropped by old releases.
    let mut mislabeled = object(&new);
    mislabeled["version"] = json!(10);
    let broken = dir.path().join("mislabeled.kadrs");
    fs::write(&broken, serde_json::to_vec(&mislabeled).unwrap()).unwrap();
    assert!(format!("{:#}", Timeline::load(&broken).unwrap_err()).contains("Impact markers"));
    t.set_impact_pulses(vec![]).unwrap();
    t.save(&new).unwrap();
    assert_eq!(object(&new)["version"], 10);
    assert!(object(&new)["timeline"].get("impact_pulses").is_none());
}

#[test]
fn invalid_edit_is_transactional_and_branch_restore_recovers_impact_without_touching_project_file()
{
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("branch-demo.kadrs");
    let original = timeline();
    original.save(&path).unwrap();
    let immutable = fs::read(&path).unwrap();
    let store = BranchStore::for_project(&path).unwrap();
    let old = store.snapshot("До Impact", &original).unwrap();
    let mut active = original.clone();
    active.set_impact_pulses(vec![pulse(17, 24_000)]).unwrap();
    let snapshot = store.snapshot("С Impact", &active).unwrap();

    let mut bad = pulse(17, 13_600);
    bad.duck = f32::NAN;
    let before = active.clone();
    assert!(active.set_impact_pulses(vec![bad]).is_err());
    assert_eq!(active, before);
    assert!(active
        .set_impact_pulses(vec![pulse(17, 13_600), pulse(17, 24_000)])
        .is_err());
    assert_eq!(active, before);
    active.titles[0].end_ms = 250;
    assert_eq!(active.duration_ms(), 250);
    assert_eq!(active.impact_pulses, [pulse(17, 24_000)]);
    active.validate().unwrap();

    let restored = store.restore(snapshot.id, &active).unwrap();
    assert_eq!(restored.timeline, before);
    assert_eq!(
        store.load(restored.safety_revision.unwrap().id).unwrap().1,
        active
    );
    assert_eq!(store.load(old.id).unwrap().1, original);
    assert_eq!(fs::read(&path).unwrap(), immutable);
}
