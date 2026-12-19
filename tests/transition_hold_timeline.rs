use anyhow::Result;
use kadrs::{
    branches::BranchStore,
    foundation::graph::{HoldRect, OutgoingHold, TransitionPreset},
    impact::{ImpactPreset, ImpactPulse},
    impact_flash_offset::ImpactFlashOffset,
    model::Media,
    timeline::{Timeline, TransitionKind},
    track_locks::{authorize_edit, Lane},
};
use serde_json::Value;
use std::{collections::BTreeMap, fs, path::Path};

const DURATION: u64 = 250;

fn fixture(dir: &Path) -> Result<(Timeline, u64)> {
    let mut t = Timeline::default();
    (t.base.width, t.base.height, t.base.fps) = (320, 180, 24);
    let include = |n: &str| Media {
        path: dir.join(n),
        duration_ms: 2_000,
        has_audio: true,
    };
    let id = t.append_video(include("outgoing.mov"))?;
    t.append_video(include("incoming.mov"))?;
    t.trim_video(0, 250, 1_250)?;
    t.trim_video(1, 500, 1_500)?;
    t.set_transition_graph(id, DURATION, TransitionPreset::keyframed_mix())?;
    Ok((t, id))
}

fn hold() -> OutgoingHold {
    OutgoingHold::FirstOverlapA {
        rect: HoldRect {
            x0: 2_500,
            y0: 2_500,
            x1: 7_500,
            y1: 7_500,
        },
    }
}

fn set(t: &mut Timeline, id: u64, h: Option<OutgoingHold>) -> Result<()> {
    let mut p = t.transition_graph(id).unwrap().clone();
    p.set_outgoing_hold(h)?;
    t.set_transition_graph(id, DURATION, p)
}

#[test]
fn v56_coexists_with_flash_and_clear_restores_exact_v55_project_and_preset() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut t, id) = fixture(dir.path())?;
    let pulse = ImpactPulse::from_preset(92, 24_000, ImpactPreset::default())?;
    t.set_impact_state_with_offsets(
        vec![pulse],
        BTreeMap::new(),
        BTreeMap::new(),
        [(92, ImpactFlashOffset::new(19)?)].into(),
    )?;
    let path = dir.path().join("hold.kadrs");
    t.save(&path)?;
    let v55 = fs::read(&path)?;
    assert_eq!(serde_json::from_slice::<Value>(&v55)?["version"], 55);
    let before = t.clone();
    set(&mut t, id, Some(hold()))?;
    t.save(&path)?;
    let v56_bytes = fs::read(&path)?;
    let v56 = serde_json::from_slice::<Value>(&v56_bytes)?;
    assert_eq!(v56["version"], 56);
    assert_eq!(v56["timeline"]["impact_flash_offsets"]["92"], 19);
    assert_eq!(Timeline::load(&path)?, t);
    let store = BranchStore::for_project(&path)?;
    let snapshot = store.snapshot("Exact combined graph and flash", &t)?;
    assert_eq!(store.load(snapshot.id)?.1, t);

    let mut downgraded = v56.clone();
    downgraded["version"] = 55.into();
    fs::write(&path, serde_json::to_vec(&downgraded)?)?;
    assert!(Timeline::load(&path).is_err());
    let mut missing = v56.clone();
    missing["timeline"]["transition_graphs"][id.to_string()]
        .as_object_mut()
        .unwrap()
        .remove("outgoing_hold");
    fs::write(&path, serde_json::to_vec(&missing)?)?;
    assert!(Timeline::load(&path).is_err());

    set(&mut t, id, None)?;
    assert_eq!(t, before);
    t.save(&path)?;
    assert_eq!(fs::read(&path)?, v55);
    Ok(())
}

#[test]
fn existing_seam_explicit_clear_and_original_lock_are_atomic() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut t, id) = fixture(dir.path())?;
    let mut no_graph = t.clone();
    no_graph.set_transition(id, None)?;
    let mut forged = t.transition_graph(id).unwrap().clone();
    forged.set_outgoing_hold(Some(hold()))?;
    let pure = no_graph.clone();
    assert!(no_graph.set_transition_graph(id, DURATION, forged).is_err());
    assert_eq!(no_graph, pure);
    set(&mut t, id, Some(hold()))?;
    let active = t.clone();
    assert!(t.trim_video(0, 500, 1_250).is_err());
    assert!(t.split_video(0, 750).is_err());
    assert!(t.reorder_video(1, 0).is_err());
    assert!(t.remove_video(0).is_err());
    assert!(t
        .set_transition(id, Some((TransitionKind::Graph, 500)))
        .is_err());
    assert!(t.set_transition(id, None).is_err());
    assert_eq!(t, active);

    let mut alias = active.clone();
    alias.base.clips[0].media.path = dir.path().join("./outgoing.mov");
    assert!(authorize_edit(&active, &alias).is_err());
    t.set_edit_lock(Lane::V1, true)?;
    let locked = t.clone();
    assert!(set(&mut t, id, None).is_err());
    assert_eq!(t, locked);
    t.set_edit_lock(Lane::V1, false)?;
    set(&mut t, id, None)?;
    t.trim_video(0, 500, 1250)?;
    Ok(())
}
