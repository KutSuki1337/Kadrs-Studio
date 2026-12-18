use anyhow::Result;
use kadrs::{
    branches::BranchStore,
    catalog_portable::{verify_portable_copy, write_portable_copy},
    model::Media,
    motion_dna::{
        MotionBinding, MotionProfile, MotionQuality, MotionSample, MotionSimilarity,
        MotionSourceClock, SimilaritySample,
    },
    recovery::RecoveryStore,
    timeline::{Overlay, Timeline},
};
use serde_json::Value;
use std::{fs, path::Path, sync::atomic::AtomicBool};

fn binding(observed: bool) -> MotionBinding {
    MotionBinding {
        strength: 0.0, // even dormant observed data cannot be hidden from older apps
        profile: MotionProfile {
            samples: [(0, 0.0, 1.0), (83, 0.04, 0.91), (167, 0.08, 0.89)]
                .into_iter()
                .map(|(at_ms, x, confidence)| MotionSample {
                    at_ms,
                    x,
                    y: 0.0,
                    confidence,
                    quality: if at_ms == 0 {
                        MotionQuality::Anchor
                    } else {
                        MotionQuality::Measured
                    },
                })
                .collect(),
            similarity: Some(MotionSimilarity {
                source_clock: observed.then_some(MotionSourceClock {
                    time_base_num: 1,
                    time_base_den: 90_000,
                    first_pts: 240,
                    ticks: vec![0, 7499, 15017],
                }),
                samples: vec![
                    SimilaritySample {
                        log2_zoom: 0.0,
                        roll_deg: 0.0
                    };
                    3
                ],
                translation_enabled: false,
                zoom_enabled: false,
                roll_enabled: false,
            }),
        },
    }
}

fn project(ref_media: &Path) -> Result<Timeline> {
    let mut cut = Timeline::default();
    let media = Media {
        path: ref_media.into(),
        duration_ms: 2000,
        has_audio: false,
    };
    cut.append_video(media.clone())?;
    cut.overlays.push(Overlay {
        id: 2,
        media,
        in_ms: 245,
        out_ms: 1589,
        start_ms: 417,
        x: 0.3,
        y: 0.2,
        width: 0.4,
        opacity: 0.9,
    });
    Ok(cut)
}

#[test]
fn new_source_clock_is_v27_only_and_removal_restores_exact_v26_bytes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let src = dir.path().join("local witness.mp4");
    fs::write(&src, b"non-decoded deterministic storage fixture")?;
    let path = dir.path().join("Versioned clock.kadrs");
    let mut t = project(&src)?;
    t.set_motion_binding(2, Some(binding(false)))?;
    t.save(&path)?;
    let old = fs::read(&path)?;
    let old_doc: Value = serde_json::from_slice(&old)?;
    assert_eq!(old_doc["version"], 26);
    assert_eq!(Timeline::load(&path)?, t);
    assert!(!t.has_motion_source_clock());
    t.set_motion_binding(2, Some(binding(true)))?;
    t.save(&path)?;
    let v27 = fs::read(&path)?;
    let current: Value = serde_json::from_slice(&v27)?;
    assert_eq!(current["version"], 27);
    assert_eq!(Timeline::load(&path)?, t);
    assert!(t.has_motion_source_clock());
    let mut claimed_old = current.clone();
    claimed_old["version"] = 26.into();
    let forged = dir.path().join("Clock in wrong schema.kadrs");
    fs::write(&forged, serde_json::to_vec(&claimed_old)?)?;
    assert!(format!("{:#}", Timeline::load(&forged).unwrap_err())
        .contains("source PTS require timeline version 27"));
    let mut missing = old_doc;
    missing["version"] = 27.into();
    fs::write(&forged, serde_json::to_vec(&missing)?)?;
    assert!(format!("{:#}", Timeline::load(&forged).unwrap_err())
        .contains("requires observed Motion DNA source PTS"));
    t.set_motion_binding(2, Some(binding(false)))?;
    t.save(&path)?;
    assert_eq!(fs::read(&path)?, old);
    Ok(())
}

#[test]
fn portable_roundtrip_copies_media_once_and_preserves_observed_clock() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let src = dir.path().join("local witness.mp4");
    fs::write(&src, b"deterministic standalone portable storage fixture")?;
    let mut t = project(&src)?;
    t.set_motion_binding(2, Some(binding(true)))?;
    let root = dir.path().join("Proyecto portable");
    let cancel = AtomicBool::new(false);
    let receipt = write_portable_copy(&t, &root, &cancel)?;
    let checked = verify_portable_copy(&root, &cancel)?;
    assert_eq!(checked, receipt);
    assert_eq!(checked.assets, 1);
    let loaded = Timeline::load(&checked.project_file)?;
    assert_eq!(loaded.motion_binding(2), t.motion_binding(2));
    assert_eq!(
        loaded.base.clips[0].media.path,
        loaded.overlays[0].media.path
    );
    assert_ne!(loaded.base.clips[0].media.path, src);
    assert_eq!(loaded.duration_ms(), t.duration_ms());
    Ok(())
}

#[test]
fn branch_and_recovery_refuse_clock_smuggled_as_v26_without_changing_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let src = dir.path().join("Immutable origin.mp4");
    fs::write(&src, b"clock metadata regression media")?;
    let target = dir.path().join("PTS history.kadrs");
    let mut t = project(&src)?;
    t.set_motion_binding(2, Some(binding(false)))?;
    t.save(&target)?;
    let old_disk = fs::read(&target)?;
    let old = t.clone();
    let branches = BranchStore::for_project(&target)?;
    let revision_26 = branches.snapshot("Legacy sample grid", &t)?;
    t.set_motion_binding(2, Some(binding(true)))?;
    let revision_27 = branches.snapshot("Observed source PTS", &t)?;
    let recovery = RecoveryStore::for_project(&target)?;
    recovery.snapshot(&t)?;
    assert_eq!(branches.load(revision_26.id)?.1, old);
    assert_eq!(branches.load(revision_27.id)?.1, t);
    assert_eq!(branches.restore(revision_27.id, &old)?.timeline, t);
    assert_eq!(recovery.load()?.unwrap(), t);

    let branch_file = branches
        .directory()
        .join(format!("revision-{:04}.kbranch", revision_27.id.get()));
    let autosave_file = dir.path().join("PTS history.kadrs.autosave/latest.json");
    for f in [&branch_file, &autosave_file] {
        let original = fs::read(f)?;
        let mut doc: Value = serde_json::from_slice(&original)?;
        assert_eq!(doc["timeline_version"], 27);
        doc["timeline_version"] = 26.into();
        let forged = serde_json::to_vec(&doc)?;
        fs::write(f, &forged)?;
        let err = if f == &branch_file {
            branches.load(revision_27.id).unwrap_err()
        } else {
            recovery.load().unwrap_err()
        };
        assert!(format!("{err:#}").contains("source PTS require timeline version 27"));
        assert_eq!(fs::read(f)?, forged);
        fs::write(f, original)?;
    }
    assert_eq!(fs::read(&target)?, old_disk);
    assert_eq!(fs::read(&src)?, b"clock metadata regression media");
    Ok(())
}
