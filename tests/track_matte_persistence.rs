//! Independent Track Matte model/compatibility/storage witnesses.
//! This is not a picture test; actual FFmpeg alpha/clocks are covered separately.
use anyhow::{Context, Result};
use kadrs::{
    branches::BranchStore,
    catalog_portable::{verify_portable_copy, write_portable_copy},
    effects::{Keyframe, Mask, VisualFx},
    foundation::graph::{
        NodeId, PublishedCurveKey, PublishedField, PublishedParameter, TransitionPreset,
    },
    grade::ColorGrade,
    model::Media,
    motion_dna::{MotionBinding, MotionProfile, MotionQuality, MotionSample},
    recovery::{RecoveryAnchor, RecoverySource, RecoveryStore},
    timeline::{Overlay, Timeline, TrackKind, TrackMatte, TrackMatteMode},
    track_locks::{authorize_edit, Lane},
    transform::{Crop, TransformFx, TransformKey},
};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

const TARGET: u64 = 20;
const DONOR: u64 = 21;
const OTHER_TARGET: u64 = 22;
const OTHER_DONOR: u64 = 23;
const MATTE: TrackMatte = TrackMatte {
    target_id: TARGET,
    donor_id: DONOR,
    mode: TrackMatteMode::LumaInverted,
    strength_per_mille: 735,
};

fn synthetic_file(dir: &Path, name: &str) -> Result<Media> {
    let path = dir.join(name);
    fs::write(
        &path,
        format!("deterministic storage-only bytes for {name}"),
    )?;
    Ok(Media {
        path,
        duration_ms: 2400,
        has_audio: false,
    })
}

fn cut(dir: &Path) -> Result<Timeline> {
    let mut cut = Timeline::default();
    cut.base.width = 640;
    cut.base.height = 360;
    cut.base.fps = 60;
    let v1 = synthetic_file(dir, "Existing V1.mp4")?;
    let target = synthetic_file(dir, "RGBA target.mp4")?;
    let donor = synthetic_file(dir, "Матовый свидетель.mp4")?;
    cut.append_video(v1)?;
    let v3 = cut.add_track(TrackKind::Video, "V3".into())?;
    let v4 = cut.add_track(TrackKind::Video, "V4".into())?;
    let v5 = cut.add_track(TrackKind::Video, "V5".into())?;
    let programs = [TARGET, DONOR, OTHER_TARGET, OTHER_DONOR];
    let entries = [target.clone(), donor.clone(), target, donor];
    for (i, (id, media)) in programs.into_iter().zip(entries).enumerate() {
        let start = 125 * i as u64 + 250;
        cut.overlays.push(Overlay {
            id,
            media,
            in_ms: start,
            out_ms: start + 1250,
            start_ms: 375,
            x: 0.12 + 0.1 * i as f32,
            y: 0.17,
            width: 0.34 + 0.1 * i as f32,
            opacity: if id == DONOR { 0.37 } else { 0.68 },
        });
        if let Some(lane) = [None, Some(v3), Some(v4), Some(v5)][i] {
            cut.set_overlay_track(id, lane)?;
        }
    }
    cut.validate()?;
    Ok(cut)
}

fn wire(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn stable_blob(directory: &Path, extension: &str) -> Result<Vec<(PathBuf, Vec<u8>)>> {
    let mut v = Vec::new();
    for entry in fs::read_dir(directory)? {
        let p = entry?.path();
        if p.extension().is_some_and(|ext| ext == extension) {
            v.push((p.clone(), fs::read(p)?));
        }
    }
    v.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(v)
}

fn moving(strength: f32, end_x: f32) -> MotionBinding {
    MotionBinding {
        profile: MotionProfile {
            samples: vec![
                MotionSample {
                    at_ms: 0,
                    x: 0.0,
                    y: 0.0,
                    confidence: 1.0,
                    quality: MotionQuality::Anchor,
                },
                MotionSample {
                    at_ms: 83,
                    x: end_x,
                    y: 0.0,
                    confidence: 0.9,
                    quality: MotionQuality::Measured,
                },
            ],
            similarity: None,
        },
        strength,
    }
}

fn rejected(cut: &mut Timeline, edit: impl FnOnce(&mut Timeline) -> Result<()>) {
    let before = cut.clone();
    assert!(edit(cut).is_err());
    assert_eq!(*cut, before);
}

#[test]
fn topology_span_dimension_and_direct_calls_refuse_without_repairing_away_binding() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut t = cut(temp.path())?;
    let ordinary = t.clone();
    let v1 = t.base.clips[0].id;
    for invalid in [
        TrackMatte {
            target_id: 0,
            ..MATTE
        },
        TrackMatte {
            target_id: v1,
            ..MATTE
        },
        TrackMatte {
            target_id: DONOR,
            ..MATTE
        },
        TrackMatte {
            donor_id: 2000,
            ..MATTE
        },
        TrackMatte {
            donor_id: OTHER_TARGET,
            ..MATTE
        },
        TrackMatte {
            target_id: DONOR,
            donor_id: TARGET,
            ..MATTE
        },
        TrackMatte {
            strength_per_mille: 0,
            ..MATTE
        },
        TrackMatte {
            strength_per_mille: 1001,
            ..MATTE
        },
    ] {
        rejected(&mut t, |edit| edit.set_track_matte(Some(invalid)));
    }
    t.set_track_matte(Some(MATTE))?;
    assert_eq!(t.track_matte, Some(MATTE));
    assert_eq!(t.overlays, ordinary.overlays);
    assert_eq!(
        t.composite_overlays().len(),
        4,
        "the real compositor consumes the explicit donor; it stays in registry"
    );
    assert_eq!(
        t.overlays[1].opacity, 0.37,
        "ignored donor opacity remains authored"
    );

    let donor_lane = t.overlay_track(DONOR);
    let target_lane = t.overlay_track(TARGET);
    let next_lane = t.overlay_track(OTHER_TARGET);
    rejected(&mut t, |edit| {
        edit.set_track_enabled(TrackKind::Video, donor_lane, false)
    });
    rejected(&mut t, |edit| {
        edit.set_track_enabled(TrackKind::Video, target_lane, false)
    });
    rejected(&mut t, |edit| edit.set_overlay_track(DONOR, target_lane));
    rejected(&mut t, |edit| edit.set_overlay_track(DONOR, next_lane));
    rejected(&mut t, |edit| {
        edit.reorder_track(TrackKind::Video, next_lane, 1)
    });
    rejected(&mut t, |edit| {
        edit.reorder_track(TrackKind::Video, donor_lane, 0)
    });
    rejected(&mut t, |edit| {
        edit.remove_track(TrackKind::Video, donor_lane)
    });
    t.set_track_enabled(TrackKind::Video, next_lane, false)?;
    // Hidden unrelated tracks still count as registry slots, but unrelated
    // mute is allowed and the pair can still render at unchanged positions.
    rejected(&mut t, |edit| {
        edit.reorder_track(TrackKind::Video, next_lane, 1)
    });

    let mut wrong = t.clone();
    wrong.overlays[1].start_ms += 1;
    wrong.repair_tracks_fx();
    assert_eq!(wrong.track_matte, Some(MATTE));
    let err = wrong.validate().unwrap_err();
    assert!(format!("{err:#}").contains("сбросьте яркостную маску"));
    let mut wrong = t.clone();
    wrong.overlays[1].out_ms -= 1;
    assert!(wrong.validate().is_err());
    let mut removed = t.clone();
    removed.overlays.retain(|item| item.id != DONOR);
    removed.repair_tracks_fx();
    assert_eq!(removed.track_matte, Some(MATTE));
    assert!(removed.validate().is_err());

    let mut extent = t.clone();
    extent.base.width = 3840;
    extent.base.height = 2160;
    extent.validate_track_matte(&MATTE)?;
    extent.base.height = 2162;
    assert!(extent.validate_track_matte(&MATTE).is_err());
    extent.base.height = 1080;
    extent.base.width = 3842;
    assert!(extent.validate_track_matte(&MATTE).is_err());
    extent.track_matte = None;
    extent.validate()?; // upper size cap exists only for the active pair
    t.set_track_matte(None)?;
    assert_eq!(
        t.overlays, ordinary.overlays,
        "reset restores the donor without rewriting its settings"
    );
    t.set_track_enabled(TrackKind::Video, donor_lane, false)?;
    Ok(())
}

#[test]
fn zero_authored_opacity_cannot_attach_or_publish_a_linked_edit() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let valid_path = root.join("Editable source.kadrs");
    let invalid_path = root.join("Invalid authored opacity.kadrs");
    let mut live = cut(root)?;
    live.set_track_matte(Some(MATTE))?;
    live.save_with_recovery_anchor(&valid_path)?
        .context("missing live recovery anchor")?;
    let saved = fs::read(&valid_path)?;
    let document = wire(&valid_path);

    for index in [0, 1] {
        let id = live.overlays[index].id;
        assert!(id == TARGET || id == DONOR);
        let mut ordinary = live.clone();
        ordinary.set_track_matte(None)?;
        ordinary.overlays[index].opacity = 0.0;
        ordinary.validate()?;
        let ordinary_path = root.join(format!("Ordinary zero opacity {id}.kadrs"));
        ordinary.save(&ordinary_path)?;
        let ordinary_bytes = fs::read(&ordinary_path)?;
        assert_eq!(Timeline::load(&ordinary_path)?, ordinary);
        rejected(&mut ordinary, |edit| edit.set_track_matte(Some(MATTE)));
        assert_eq!(fs::read(&ordinary_path)?, ordinary_bytes);

        // A caller can stage raw struct changes, but the normal transaction,
        // anchored Save, and reopening cannot accept an invalid paired edit.
        let mut staged = live.clone();
        staged.overlays[index].opacity = -0.0;
        staged.repair_tracks_fx();
        assert_eq!(staged.track_matte, Some(MATTE), "never silently detach");
        let reason = format!("{:#}", staged.validate().unwrap_err());
        assert!(
            reason.contains("непрозрачность строго больше 0"),
            "{reason}"
        );
        assert!(staged.save_with_recovery_anchor(&valid_path).is_err());
        assert_eq!(fs::read(&valid_path)?, saved);
        assert_eq!(Timeline::load(&valid_path)?, live);

        let mut invalid_wire = document.clone();
        invalid_wire["timeline"]["overlays"][index]["opacity"] = json!(0);
        let forged = serde_json::to_vec(&invalid_wire)?;
        fs::write(&invalid_path, &forged)?;
        assert!(Timeline::load(&invalid_path).is_err());
        assert!(Timeline::load_with_recovery_anchor(&invalid_path).is_err());
        assert_eq!(fs::read(&invalid_path)?, forged);

        let mut tiny_positive = live.clone();
        tiny_positive.overlays[index].opacity = f32::MIN_POSITIVE;
        tiny_positive.validate()?;
        assert_eq!(tiny_positive.track_matte, Some(MATTE));
    }

    live.overlays[2].opacity = 0.0;
    live.validate()?;
    Ok(())
}

#[test]
fn only_supported_live_effect_combinations_and_both_role_locks_are_atomic() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut t = cut(temp.path())?;
    let grade = ColorGrade {
        brightness: 0.14,
        ..ColorGrade::default()
    };
    t.set_color_grade(TARGET, grade)?;
    t.transform_fx.insert(
        TARGET,
        TransformFx {
            keys: vec![TransformKey::default()],
        },
    );
    t.set_motion_binding(DONOR, Some(moving(0.0, 0.12)))?;
    t.set_motion_binding(TARGET, Some(moving(1.0, 0.0)))?;
    t.set_track_matte(Some(MATTE))?;
    assert_eq!(t.color_grade(TARGET), grade);
    rejected(&mut t, |edit| edit.set_color_grade(DONOR, grade));
    for id in [TARGET, DONOR] {
        rejected(&mut t, |edit| {
            edit.set_motion_binding(id, Some(moving(1.0, 0.12)))
        });
        for fx in [
            VisualFx {
                keys: Vec::new(),
                mask: Some(Mask::default()),
            },
            VisualFx {
                keys: vec![Keyframe {
                    at_ms: 0,
                    x: 0.3,
                    y: 0.4,
                    opacity: 1.0,
                    ease: Default::default(),
                }],
                mask: None,
            },
        ] {
            let mut invalid = t.clone();
            invalid.visual_fx.insert(id, fx);
            assert!(invalid.validate_track_matte(&MATTE).is_err());
        }
        let mut invalid = t.clone();
        invalid.transform_fx.insert(
            id,
            TransformFx {
                keys: vec![TransformKey {
                    crop: Crop {
                        left: 0.12,
                        ..Crop::default()
                    },
                    ..TransformKey::default()
                }],
            },
        );
        assert!(invalid.validate_track_matte(&MATTE).is_err());
    }
    let fresh = cut(temp.path())?;
    for id in [TARGET, DONOR] {
        let mut attach = fresh.clone();
        let lane = Lane::Video(attach.overlay_track(id));
        attach.set_edit_lock(lane, true)?;
        rejected(&mut attach, |edit| edit.set_track_matte(Some(MATTE)));
        let mut tampered = attach.clone();
        tampered.track_matte = Some(MATTE);
        tampered.validate()?;
        assert!(
            authorize_edit(&attach, &tampered).is_err(),
            "no direct snapshot lock bypass"
        );

        let mut configured = fresh.clone();
        configured.set_track_matte(Some(MATTE))?;
        let unlocked = configured.clone();
        configured.set_edit_lock(lane, true)?;
        authorize_edit(&unlocked, &configured)?; // independent policy toggle is allowed
        configured.validate()?;
        rejected(&mut configured, |edit| edit.set_track_matte(None));
        rejected(&mut configured, |edit| {
            edit.set_track_matte(Some(TrackMatte {
                strength_per_mille: 1000,
                ..MATTE
            }))
        });
        let replacement = TrackMatte {
            target_id: OTHER_TARGET,
            donor_id: OTHER_DONOR,
            ..MATTE
        };
        configured.validate_track_matte(&replacement)?;
        rejected(&mut configured, |edit| {
            edit.set_track_matte(Some(replacement))
        });
        configured.set_edit_lock(lane, false)?;
        configured.set_track_matte(Some(replacement))?;
        assert_eq!(configured.track_matte, Some(replacement));
    }
    let mut new_role = fresh;
    new_role.set_track_matte(Some(MATTE))?;
    new_role.set_edit_lock(Lane::Video(new_role.overlay_track(OTHER_DONOR)), true)?;
    rejected(&mut new_role, |edit| {
        edit.set_track_matte(Some(TrackMatte {
            target_id: OTHER_TARGET,
            donor_id: OTHER_DONOR,
            ..MATTE
        }))
    });
    Ok(())
}

fn add_v32(cut: &mut Timeline) -> Result<()> {
    let a = cut.base.clips[0].id;
    cut.append_video(cut.base.clips[0].media.clone())?;
    let n = NodeId(5);
    let field = PublishedField::RevealFeather;
    let mut preset = TransitionPreset::sweep();
    preset.publish_parameter(PublishedParameter {
        node: n,
        field,
        label: "Feather".into(),
    })?;
    preset.set_published_animation(
        n,
        field,
        Some(vec![
            PublishedCurveKey {
                at_permille: 0,
                value: 0.02,
            },
            PublishedCurveKey {
                at_permille: 1000,
                value: 0.19,
            },
        ]),
    )?;
    cut.set_transition_graph(a, 500, preset)
}

#[test]
fn strict_v33_only_wire_and_exact_legacy_reset_bytes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let folder = temp.path();
    let path = folder.join("Scene.kadrs");
    let bad = folder.join("Inconsistent.kadrs");
    let mut t = cut(folder)?;
    let legacy_v1 = folder.join("Version one.kadrs");
    let v1 = json!({"version":1,"project":t.base});
    fs::write(&legacy_v1, serde_json::to_vec(&v1)?)?;
    assert_eq!(Timeline::load(&legacy_v1)?.base, t.base);
    let mut forged = v1.clone();
    forged["project"]["track_matte"] = json!(null);
    fs::write(&bad, serde_json::to_vec(&forged)?)?;
    assert!(Timeline::load(&bad).is_err());
    let mut wrong_root = v1;
    wrong_root["track_matte"] = json!(MATTE);
    fs::write(&bad, serde_json::to_vec(&wrong_root)?)?;
    assert!(Timeline::load(&bad).is_err());

    for version in [10, 32] {
        if version == 32 {
            add_v32(&mut t)?;
        }
        t.save(&path)?;
        let exact_old = fs::read(&path)?;
        let old = wire(&path);
        assert_eq!(old["version"], version);
        assert!(old["timeline"].get("track_matte").is_none());
        t.set_track_matte(Some(MATTE))?;
        let anchor = t
            .save_with_recovery_anchor(&path)?
            .context("named save missing anchor")?;
        assert_eq!(RecoveryAnchor::from_bytes(&fs::read(&path)?)?, anchor);
        let document = wire(&path);
        assert_eq!(document["version"], 33);
        assert_eq!(document["timeline"]["track_matte"]["mode"], "luma_inverted");
        assert_eq!(
            document["timeline"]["track_matte"]["strength_per_mille"],
            735
        );
        let (opened, capture) = Timeline::load_with_recovery_anchor(&path)?;
        assert_eq!(opened, t);
        assert_eq!(capture, Some(anchor));
        let reject = |doc: Value| -> Result<()> {
            let bytes = serde_json::to_vec(&doc)?;
            fs::write(&bad, &bytes)?;
            assert!(Timeline::load(&bad).is_err());
            assert!(Timeline::load_with_recovery_anchor(&bad).is_err());
            assert_eq!(fs::read(&bad)?, bytes);
            Ok(())
        };
        let mut forged = document.clone();
        forged["version"] = json!(version);
        reject(forged)?;
        let mut forged = document.clone();
        forged["track_matte"] = forged["timeline"]["track_matte"].clone();
        reject(forged)?;
        let mut forged = document.clone();
        forged["timeline"]
            .as_object_mut()
            .unwrap()
            .remove("track_matte");
        reject(forged)?;
        let mut forged = document.clone();
        forged["timeline"]["track_matte"] = json!([20, 21, "luma_inverted", 735]);
        reject(forged)?;
        let mut forged = old;
        forged["timeline"]["track_matte"] = Value::Null;
        reject(forged)?;
        for (field, new) in [
            ("target_id", json!(0)),
            ("donor_id", json!(TARGET)),
            ("donor_id", json!(9999)),
            ("mode", json!("unknown")),
            ("mode", json!({"luma": null})),
            ("strength_per_mille", json!(0)),
            ("strength_per_mille", json!(1001)),
            ("strength_per_mille", json!(87.5)),
            ("strength_per_mille", Value::Null),
            ("script", json!("opaque unsupported")),
        ] {
            let mut replaced = document.clone();
            replaced["timeline"]["track_matte"][field] = new;
            reject(replaced)?;
        }
        let compact = serde_json::to_string(&document)?;
        let duplicate = compact.replace("\"target_id\":20", "\"target_id\":20,\"target_id\":22");
        assert_ne!(compact, duplicate);
        fs::write(&bad, &duplicate)?;
        assert!(Timeline::load(&bad).is_err());
        assert_eq!(fs::read_to_string(&bad)?, duplicate);

        t.set_track_matte(None)?;
        t.save(&path)?;
        assert_eq!(
            fs::read(&path)?,
            exact_old,
            "remove must return byte-exact legacy v{version}"
        );
    }
    Ok(())
}

#[test]
fn paired_scene_stays_typed_in_branches_recovery_and_moved_portable_without_mutation() -> Result<()>
{
    let temp = tempfile::tempdir()?;
    let folder = temp.path();
    let path = folder.join("Named basis.kadrs");
    let mut t = cut(folder)?;
    let plain = t.clone();
    let basis = t
        .save_with_recovery_anchor(&path)?
        .context("missing saved anchor")?;
    let ordinary = fs::read(&path)?;
    let branches = BranchStore::for_project(&path)?;
    let root = branches.snapshot("Existing ordinary", &plain)?;
    let first = stable_blob(branches.directory(), "kbranch")?;
    t.set_track_matte(Some(MATTE))?;
    let linked = branches.snapshot("Paired V2+", &t)?;
    assert_eq!(branches.load(root.id)?.1, plain);
    assert_eq!(branches.load(linked.id)?.1, t);
    for (location, bytes) in first {
        assert_eq!(fs::read(location)?, bytes);
    }
    let branch_wire = stable_blob(branches.directory(), "kbranch")?;
    assert!(branch_wire
        .iter()
        .any(|(_, b)| serde_json::from_slice::<Value>(b).unwrap()["timeline_version"] == 33));
    let recovery = RecoveryStore::for_project(&path)?;
    recovery.snapshot_anchored(&basis, &t)?;
    let review = recovery
        .review(false)?
        .context("v33 pending edit not offered")?;
    assert_eq!(review.source, RecoverySource::Journal);
    assert_eq!(review.timeline, t);
    assert!(recovery.recheck(&review)?);
    assert_eq!(fs::read(&path)?, ordinary);
    assert_eq!(Timeline::load(&path)?, plain);

    let cancel = AtomicBool::new(false);
    let original = folder.join("Created portable");
    let receipt = write_portable_copy(&t, &original, &cancel)?;
    assert_eq!(
        receipt.assets, 3,
        "target/donor retain original source references and duplicate inputs are copied once"
    );
    assert_eq!(verify_portable_copy(&original, &cancel)?, receipt);
    let renamed = folder.join("Relocated portable");
    fs::rename(&original, &renamed)?;
    let read = verify_portable_copy(&renamed, &cancel)?;
    let reopened = Timeline::load(&read.project_file)?;
    assert_eq!(reopened.track_matte, Some(MATTE));
    assert_eq!(
        reopened
            .overlays
            .iter()
            .map(|overlay| overlay.id)
            .collect::<Vec<_>>(),
        [TARGET, DONOR, OTHER_TARGET, OTHER_DONOR]
    );
    for (left, right) in reopened.overlays.iter().zip(&t.overlays) {
        assert!(left.media.path.starts_with(&renamed));
        assert_eq!(fs::read(&left.media.path)?, fs::read(&right.media.path)?);
    }
    assert_eq!(wire(&read.project_file)["version"], 33);
    assert_eq!(fs::read(&path)?, ordinary);
    assert_eq!(stable_blob(branches.directory(), "kbranch")?, branch_wire);
    Ok(())
}
