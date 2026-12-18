use kadrs::model::Media;
use kadrs::motion_blur::{BlurQuality, MotionBlur};
use kadrs::projection_settings::{ProjectionDirection, ProjectionEase, TransitionProjection};
use kadrs::retime::Retime;
use kadrs::timeline::{Timeline, Transition, TransitionKind};
use serde_json::json;
use std::fs;

fn base(lengths_ms: &[u64]) -> (Timeline, Vec<u64>) {
    let mut timeline = Timeline::default();
    let ids = lengths_ms
        .iter()
        .enumerate()
        .map(|(index, &duration_ms)| {
            timeline
                .append_video(Media {
                    path: std::env::current_dir()
                        .unwrap()
                        .join(format!("v1-{index}.mp4")),
                    duration_ms,
                    has_audio: true,
                })
                .unwrap()
        })
        .collect();
    (timeline, ids)
}

fn right_linear() -> TransitionProjection {
    TransitionProjection {
        direction: ProjectionDirection::Right,
        ease: ProjectionEase::Linear,
        strength: 91,
    }
}

fn left_weak() -> TransitionProjection {
    TransitionProjection {
        direction: ProjectionDirection::Left,
        ease: ProjectionEase::Smooth,
        strength: 38,
    }
}

#[test]
fn old_transition_wire_shapes_and_perspective_defaults_are_stable() {
    assert_eq!(
        TransitionProjection::default(),
        TransitionProjection {
            direction: ProjectionDirection::Left,
            ease: ProjectionEase::Smooth,
            strength: 70,
        }
    );
    for strength in [25, 100] {
        TransitionProjection {
            strength,
            ..TransitionProjection::default()
        }
        .validate()
        .unwrap();
    }
    for strength in [24, 101] {
        assert!(TransitionProjection {
            strength,
            ..TransitionProjection::default()
        }
        .validate()
        .is_err());
    }
    for (kind, name) in [
        (TransitionKind::Dissolve, "Dissolve"),
        (TransitionKind::DipToBlack, "DipToBlack"),
        (TransitionKind::WipeLeft, "WipeLeft"),
        (TransitionKind::SlideLeft, "SlideLeft"),
    ] {
        assert!(!kind.is_projective());
        let serialized = serde_json::to_value(Transition {
            kind,
            after_id: 1,
            duration_ms: 200,
        })
        .unwrap();
        assert_eq!(
            serialized,
            json!({"after_id":1,"kind":name,"duration_ms":200})
        );
        assert_eq!(
            serde_json::from_value::<Transition>(serialized)
                .unwrap()
                .kind,
            kind
        );
    }
    assert!(TransitionKind::PerspectiveFlip.is_projective());
    assert!(TransitionKind::PerspectiveSwing.is_projective());
    assert!(TransitionKind::PerspectivePush.is_projective());
}

#[test]
fn transition_and_projection_edits_are_atomic_and_legacy_updates_preserve_projection() {
    let (mut timeline, ids) = base(&[1_000, 1_000]);
    let [a, b] = ids.try_into().unwrap();
    timeline
        .set_transition_with_projection(
            a,
            Some((TransitionKind::PerspectiveFlip, 300, right_linear())),
        )
        .unwrap();
    assert_eq!(timeline.transition_projection(a), right_linear());
    assert_eq!(timeline.duration_ms(), 1_700);
    let unchanged = timeline.clone();

    let invalid = TransitionProjection {
        strength: 101,
        ..left_weak()
    };
    assert!(timeline
        .set_transition_with_projection(a, Some((TransitionKind::PerspectivePush, 200, invalid)))
        .is_err());
    assert!(timeline
        .set_transition_with_projection(
            a,
            Some((TransitionKind::PerspectivePush, 999, left_weak()))
        )
        .is_err());
    assert!(timeline
        .set_transition_with_projection(
            b,
            Some((TransitionKind::PerspectivePush, 200, left_weak()))
        )
        .is_err());
    assert_eq!(timeline, unchanged);
    timeline
        .set_transition(a, Some((TransitionKind::PerspectiveSwing, 250)))
        .unwrap();
    assert_eq!(timeline.transition_projection(a), right_linear());
    assert_eq!(timeline.duration_ms(), 1_750);

    timeline
        .set_transition(a, Some((TransitionKind::Dissolve, 200)))
        .unwrap();
    assert!(timeline.transition_projections.is_empty());
    assert_eq!(
        timeline.transition_projection(a),
        TransitionProjection::default()
    );
    timeline
        .set_transition(a, Some((TransitionKind::PerspectivePush, 300)))
        .unwrap();
    assert_eq!(
        timeline.transition_projection(a),
        TransitionProjection::default()
    );
    assert_eq!(
        timeline.transition_projections.get(&a),
        Some(&TransitionProjection::default())
    );
    timeline.set_transition(a, None).unwrap();
    assert!(timeline.transition_projections.is_empty());
    assert!(timeline.transitions.is_empty());
    timeline.validate().unwrap();
}

#[test]
fn projection_settings_follow_the_outgoing_seam_through_split_and_reorder() {
    let (mut timeline, ids) = base(&[1_200, 1_200, 1_200, 1_200]);
    let [a, b, c, d] = ids.try_into().unwrap();
    timeline
        .set_transition_with_projection(
            a,
            Some((TransitionKind::PerspectiveFlip, 250, left_weak())),
        )
        .unwrap();
    timeline
        .set_transition_with_projection(
            b,
            Some((TransitionKind::PerspectivePush, 300, right_linear())),
        )
        .unwrap();
    let intermediate = timeline.split_video(1, 650).unwrap();
    assert_eq!(timeline.transition_projection(a), left_weak());
    assert_eq!(timeline.transition_projection(intermediate), right_linear());
    assert!(!timeline.transition_projections.contains_key(&b));
    assert_eq!(
        timeline
            .transitions
            .iter()
            .map(|t| t.after_id)
            .collect::<Vec<_>>(),
        vec![a, intermediate]
    );
    timeline.validate().unwrap();

    // Moving another clip between the outgoing clip and its neighbor
    // retains the V1 left-ID seam settings, while the seam is still live.
    timeline.base.move_clip(4, 3).unwrap();
    timeline.repair_transitions();
    assert_eq!(timeline.base.clips[3].id, d);
    assert_eq!(timeline.base.clips[4].id, c);
    assert_eq!(timeline.transition_projection(intermediate), right_linear());
    timeline.validate().unwrap();

    // Moving the left clip to last gives it no outgoing seam; settings go.
    timeline.base.move_clip(2, 4).unwrap();
    timeline.repair_transitions();
    assert!(!timeline.transition_projections.contains_key(&intermediate));
    assert_eq!(timeline.transition_projection(a), left_weak());
    timeline.validate().unwrap();
}

#[test]
fn retiming_or_removing_a_seam_prunes_its_projection_without_touching_other_settings() {
    let (mut timeline, ids) = base(&[1_000, 1_000, 1_000]);
    let [a, b, _c] = ids.try_into().unwrap();
    timeline
        .set_transition_with_projection(
            a,
            Some((TransitionKind::PerspectiveFlip, 400, right_linear())),
        )
        .unwrap();
    timeline
        .set_transition_with_projection(
            b,
            Some((TransitionKind::PerspectivePush, 400, left_weak())),
        )
        .unwrap();
    timeline
        .set_primary_retime(b, Retime::Forward { speed: 2.0 })
        .unwrap();
    assert_eq!(timeline.transitions[0].duration_ms, 400);
    assert_eq!(timeline.transitions[1].duration_ms, 66);
    assert_eq!(timeline.transition_projection(a), right_linear());
    assert_eq!(timeline.transition_projection(b), left_weak());
    timeline
        .set_primary_retime(
            b,
            Retime::Freeze {
                source_ms: 100,
                duration_ms: 30,
            },
        )
        .unwrap();
    assert!(timeline.transitions.is_empty());
    assert!(timeline.transition_projections.is_empty());
    timeline.validate().unwrap();
}

#[test]
fn split_rollback_preserves_the_projection_if_losing_overlap_would_overflow() {
    let (mut timeline, ids) = base(&[1_000, 1_000]);
    let a = ids[0];
    timeline
        .set_transition_with_projection(
            a,
            Some((TransitionKind::PerspectiveSwing, 300, right_linear())),
        )
        .unwrap();
    timeline.set_gap_before(a, u64::MAX - 1_700).unwrap();
    let unchanged = timeline.clone();
    assert!(timeline.split_video(0, 800).is_err());
    assert_eq!(timeline, unchanged);
    assert_eq!(timeline.transition_projection(a), right_linear());
    assert_eq!(timeline.duration_ms(), u64::MAX);
    timeline.validate().unwrap();
}

#[test]
fn load_cleans_detached_or_flat_sidecars_but_rejects_bad_live_parameters() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("hand edited.kadrs");
    let (mut original, ids) = base(&[1_000, 1_000, 1_000]);
    let [a, b, _c] = ids.try_into().unwrap();
    original
        .set_transition_with_projection(
            a,
            Some((TransitionKind::PerspectivePush, 200, right_linear())),
        )
        .unwrap();
    original
        .set_transition(b, Some((TransitionKind::SlideLeft, 200)))
        .unwrap();
    let mut dirty = original.clone();
    let bad = TransitionProjection {
        strength: 500,
        ..left_weak()
    };
    dirty.transition_projections.insert(b, bad);
    dirty.transition_projections.insert(99, bad);
    assert!(dirty.validate().is_err());
    fs::write(
        &file,
        serde_json::to_vec(&json!({"version":8,"timeline":dirty})).unwrap(),
    )
    .unwrap();
    assert_eq!(Timeline::load(&file).unwrap(), original);

    dirty.transition_projections.insert(a, bad);
    fs::write(
        &file,
        serde_json::to_vec(&json!({"version":8,"timeline":dirty})).unwrap(),
    )
    .unwrap();
    let error = format!("{:#}", Timeline::load(&file).unwrap_err());
    assert!(error.contains("Perspective strength"), "{error}");

    // Missing projection metadata on a live projective seam uses defaults.
    original.transition_projections.clear();
    fs::write(
        &file,
        serde_json::to_vec(&json!({"version":8,"timeline":original})).unwrap(),
    )
    .unwrap();
    let loaded = Timeline::load(&file).unwrap();
    assert_eq!(
        loaded.transition_projection(a),
        TransitionProjection::default()
    );
    assert_eq!(loaded.transitions, original.transitions);
}

#[test]
fn v7_legacy_transitions_and_effects_survive_and_new_perspective_roundtrips_v8() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old v7.kadrs");
    let new = dir.path().join("new v8.kadrs");
    let (mut original, ids) = base(&[1_000, 1_000, 1_000, 1_000, 1_000]);
    let legacy = [
        TransitionKind::Dissolve,
        TransitionKind::DipToBlack,
        TransitionKind::WipeLeft,
        TransitionKind::SlideLeft,
    ];
    for (&id, kind) in ids.iter().zip(legacy) {
        original.set_transition(id, Some((kind, 200))).unwrap();
    }
    original.set_gap_before(ids[0], 150).unwrap();
    original
        .set_motion_blur(
            ids[1],
            Some(MotionBlur {
                amount: 80,
                shutter_degrees: 200,
                quality: BlurQuality::High,
            }),
        )
        .unwrap();
    original.base.clips[1].blur_frames = 4;
    let mut fixture = json!({"version":7,"timeline":original});
    fixture["timeline"]
        .as_object_mut()
        .unwrap()
        .remove("transition_projections");
    let bytes = serde_json::to_vec(&fixture).unwrap();
    fs::write(&old, &bytes).unwrap();

    let mut migrated = Timeline::load(&old).unwrap();
    assert_eq!(migrated, original);
    assert_eq!(
        migrated
            .transitions
            .iter()
            .map(|t| t.kind)
            .collect::<Vec<_>>(),
        legacy
    );
    assert!(migrated.transition_projections.is_empty());
    assert_eq!(fs::read(&old).unwrap(), bytes);

    migrated
        .set_transition_with_projection(
            ids[0],
            Some((TransitionKind::PerspectiveFlip, 200, right_linear())),
        )
        .unwrap();
    assert_eq!(migrated.duration_ms(), original.duration_ms());
    migrated.save(&new).unwrap();
    let result: serde_json::Value = serde_json::from_slice(&fs::read(&new).unwrap()).unwrap();
    assert_eq!(result["version"], 10);
    assert_eq!(
        result["timeline"]["transitions"][0]["kind"],
        "PerspectiveFlip"
    );
    let settings = &result["timeline"]["transition_projections"][ids[0].to_string()];
    assert_eq!(settings["direction"], "Right");
    assert_eq!(settings["ease"], "Linear");
    assert_eq!(settings["strength"], 91);
    assert_eq!(Timeline::load(&new).unwrap(), migrated);
}
