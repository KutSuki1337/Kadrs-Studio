use kadrs::grade::ColorGrade;
use kadrs::model::Media;
use kadrs::retime::Retime;
use kadrs::speed_curve::{CurveEase, SpeedCurve, SpeedKey};
use kadrs::timeline::{Overlay, Timeline, TransitionKind};
use serde_json::json;
use std::fs;

fn media(file: &str, duration_ms: u64) -> Media {
    Media {
        path: std::env::current_dir().unwrap().join(file),
        duration_ms,
        has_audio: true,
    }
}

fn base(lengths: &[u64]) -> (Timeline, Vec<u64>) {
    let mut timeline = Timeline::default();
    let ids = lengths
        .iter()
        .enumerate()
        .map(|(i, &duration)| {
            timeline
                .append_video(media(&format!("scene-{i}.mp4"), duration))
                .unwrap()
        })
        .collect();
    (timeline, ids)
}

fn key(source_ms: u64, speed: f32, ease: CurveEase) -> SpeedKey {
    SpeedKey {
        source_ms,
        speed,
        ease,
    }
}

fn curve(keys: Vec<SpeedKey>) -> SpeedCurve {
    SpeedCurve { keys }
}

fn held(speed: f32) -> SpeedCurve {
    curve(vec![key(0, speed, CurveEase::Hold)])
}

fn spans(timeline: &Timeline) -> Vec<(u64, u64)> {
    timeline
        .video_spans()
        .into_iter()
        .map(|s| (s.start_ms, s.end_ms))
        .collect()
}

fn overlay(id: u64) -> Overlay {
    Overlay {
        id,
        media: media("layer.mp4", 450),
        start_ms: 425,
        in_ms: 0,
        out_ms: 450,
        x: 0.1,
        y: 0.2,
        width: 0.4,
        opacity: 0.85,
    }
}

#[test]
fn analytic_linear_curve_uses_one_forward_inverse_clock_in_trim_and_gap() {
    let (mut timeline, ids) = base(&[1_500, 300]);
    let [a, b] = ids.try_into().unwrap();
    timeline.base.trim(0, 250, 1_250).unwrap();
    timeline.set_gap_before(a, 100).unwrap();
    timeline.set_gap_before(b, 200).unwrap();
    timeline.overlays.push(overlay(30));
    let before_overlay = timeline.overlays[0].clone();
    let animation = curve(vec![
        key(0, 0.5, CurveEase::Linear),
        key(1_000, 2.0, CurveEase::Hold),
    ]);
    let plan = animation.plan(1_000).unwrap();
    let exact = 1_000.0_f64 / 1.5 * 4.0_f64.ln();
    assert!((plan.output_duration_ms_exact() - exact).abs() < 0.01);
    assert_eq!(plan.duration_ms(), 924);

    timeline.set_speed_curve(a, Some(animation)).unwrap();
    assert_eq!(timeline.primary_duration_ms(a), Some(924));
    assert_eq!(spans(&timeline), vec![(100, 1_024), (1_224, 1_524)]);
    assert_eq!(timeline.duration_ms(), 1_524);
    assert_eq!(timeline.overlays[0], before_overlay);
    assert_eq!(timeline.primary_source_ms(a, 99), None);
    assert_eq!(timeline.primary_source_ms(a, 100), Some(250));
    assert_eq!(timeline.primary_source_ms(a, 1_024), None);
    assert_eq!(timeline.primary_source_ms(b, 1_223), None);
    for offset in [1, 200, 500, 900, 923] {
        let expected = 250 + (plan.source_at(offset as f64).floor() as u64).min(999);
        assert_eq!(timeline.primary_source_ms(a, 100 + offset), Some(expected));
    }
    let output_middle = plan.output_at(500.0).round() as u64;
    assert!(
        timeline
            .primary_source_ms(a, 100 + output_middle)
            .unwrap()
            .abs_diff(750)
            <= 2
    );
    assert_eq!(timeline.snap_start(1_221, 100, None, 2_500, 4), 1_224);
    timeline.validate().unwrap();
}

#[test]
fn speed_curve_repairs_adjacent_transitions_and_respects_both_clip_clocks() {
    let (mut timeline, ids) = base(&[1_000, 1_000, 1_000]);
    let [a, b, c] = ids.try_into().unwrap();
    timeline
        .set_transition(a, Some((TransitionKind::Dissolve, 300)))
        .unwrap();
    timeline
        .set_transition(b, Some((TransitionKind::SlideLeft, 300)))
        .unwrap();
    timeline.set_speed_curve(b, Some(held(2.0))).unwrap();
    assert_eq!(timeline.transitions[0].duration_ms, 300);
    assert_eq!(timeline.transitions[1].duration_ms, 166);
    assert_eq!(timeline.max_transition_ms(b), Some(166));
    assert_eq!(
        spans(&timeline),
        vec![(0, 1_000), (700, 1_200), (1_034, 2_034)]
    );
    assert_eq!(timeline.primary_source_ms(a, 702), Some(702));
    assert_eq!(timeline.primary_source_ms(b, 702), Some(4));
    assert_eq!(timeline.primary_source_ms(c, 1_034), Some(0));
    assert!(timeline.move_primary(b, 701).is_err());
    timeline.validate().unwrap();
}

#[test]
fn curve_durations_set_move_bounds_and_other_v1_positions_stay_fixed() {
    let (mut timeline, ids) = base(&[1_000, 1_000, 1_000]);
    let [_a, b, c] = ids.try_into().unwrap();
    timeline.set_gap_before(b, 500).unwrap();
    timeline.set_gap_before(c, 500).unwrap();
    timeline.set_speed_curve(b, Some(held(2.0))).unwrap();
    timeline.move_primary(b, 1_950).unwrap();
    assert_eq!(
        spans(&timeline),
        vec![(0, 1_000), (1_950, 2_450), (2_500, 3_500)]
    );
    assert_eq!(timeline.gap_before(c), 50);
    let unchanged = timeline.clone();
    assert!(timeline.move_primary(b, 2_001).is_err());
    assert_eq!(timeline, unchanged);
    timeline.validate().unwrap();
}

#[test]
fn curve_and_standalone_motion_modes_are_exclusive_and_reset_explicitly() {
    let (mut timeline, ids) = base(&[1_000]);
    let id = ids[0];
    let reverse = Retime::Reverse { speed: 1.5 };
    timeline.set_primary_retime(id, reverse).unwrap();
    timeline.set_speed_curve(id, None).unwrap();
    assert_eq!(timeline.primary_retime(id), reverse);

    timeline.set_speed_curve(id, Some(held(0.5))).unwrap();
    assert!(!timeline.primary_retimes.contains_key(&id));
    assert!(timeline.speed_curve(id).is_some());
    assert_eq!(timeline.primary_duration_ms(id), Some(2_000));
    let unchanged = timeline.clone();
    let error = timeline.split_video(0, 400).unwrap_err().to_string();
    assert!(error.contains("before splitting"), "{error}");
    assert_eq!(timeline, unchanged);

    timeline.set_primary_retime(id, Retime::default()).unwrap();
    assert!(timeline.speed_curve(id).is_none());
    assert_eq!(timeline.primary_duration_ms(id), Some(1_000));
    timeline.set_primary_retime(id, reverse).unwrap();
    timeline.set_speed_curve(id, Some(held(1.0))).unwrap();
    assert!(timeline.speed_curve(id).is_none());
    assert_eq!(timeline.primary_retime(id), Retime::default());
    let unchanged = timeline.clone();
    timeline
        .set_speed_curve(id, Some(SpeedCurve::default()))
        .unwrap();
    assert_eq!(timeline, unchanged);
    timeline.split_video(0, 400).unwrap();
    timeline.validate().unwrap();
}

#[test]
fn invalid_curve_and_u64_overflow_preserve_the_old_mode() {
    let (mut timeline, ids) = base(&[1_000, 1_000]);
    let [a, _b] = ids.try_into().unwrap();
    let reverse = Retime::Reverse { speed: 1.0 };
    timeline.set_primary_retime(a, reverse).unwrap();
    let unchanged = timeline.clone();
    assert!(timeline.set_speed_curve(a, Some(held(2.01))).is_err());
    assert!(timeline.set_speed_curve(a, Some(held(f32::NAN))).is_err());
    assert!(timeline
        .set_speed_curve(a, Some(curve(vec![key(1_001, 1.5, CurveEase::Hold)])))
        .is_err());
    assert!(timeline.set_speed_curve(900, Some(held(0.5))).is_err());
    assert_eq!(timeline, unchanged);
    timeline.set_gap_before(a, u64::MAX - 2_000).unwrap();
    let unchanged = timeline.clone();
    assert!(timeline.set_speed_curve(a, Some(held(0.5))).is_err());
    assert_eq!(timeline, unchanged);
    assert_eq!(timeline.primary_retime(a), reverse);

    timeline.set_speed_curve(a, Some(held(2.0))).unwrap();
    timeline.set_gap_before(a, u64::MAX - 1_500).unwrap();
    let unchanged = timeline.clone();
    assert!(timeline.set_primary_retime(a, Retime::default()).is_err());
    assert!(timeline.set_speed_curve(a, None).is_err());
    assert_eq!(timeline, unchanged);
    assert_eq!(timeline.duration_ms(), u64::MAX);
    timeline.validate().unwrap();
}

#[test]
fn trims_prune_knots_but_preserve_pre_first_speed_when_all_are_beyond_trim() {
    let (mut timeline, ids) = base(&[1_000]);
    let id = ids[0];
    timeline
        .set_speed_curve(
            id,
            Some(curve(vec![
                key(600, 0.75, CurveEase::Smooth),
                key(800, 1.5, CurveEase::Hold),
            ])),
        )
        .unwrap();
    timeline.base.trim(0, 30, 530).unwrap();
    assert!(timeline.validate().is_err());
    timeline.repair_transitions();
    let kept = &timeline.speed_curve(id).unwrap().keys;
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].source_ms, 0);
    assert_eq!(kept[0].speed, 0.75);
    assert_eq!(timeline.primary_duration_ms(id), Some(667));
    assert_eq!(timeline.primary_source_ms(id, 0), Some(30));

    timeline
        .set_speed_curve(
            id,
            Some(curve(vec![
                key(0, 1.25, CurveEase::Linear),
                key(200, 1.5, CurveEase::Smooth),
                key(450, 2.0, CurveEase::Hold),
            ])),
        )
        .unwrap();
    timeline.base.trim(0, 30, 330).unwrap();
    timeline.repair_tracks_fx();
    let kept = &timeline.speed_curve(id).unwrap().keys;
    assert_eq!(
        kept.iter().map(|key| key.source_ms).collect::<Vec<_>>(),
        vec![0, 200]
    );
    assert!(timeline.primary_duration_ms(id).unwrap() < 300);
    timeline.validate().unwrap();

    timeline.base.remove(0).unwrap();
    timeline.repair_transitions();
    assert!(timeline.speed_curves.is_empty());
    let new = timeline.append_video(media("new.mp4", 150)).unwrap();
    assert_eq!(new, id); // Old curve didn't leak to a reused ID.
    assert!(timeline.speed_curve(new).is_none());
    timeline.validate().unwrap();
}

#[test]
fn a_hand_edited_curve_cannot_target_an_overlay_or_coexist_with_retime() {
    let (mut timeline, ids) = base(&[1_000]);
    let id = ids[0];
    timeline.overlays.push(overlay(20));
    assert!(timeline.set_speed_curve(20, Some(held(2.0))).is_err());
    timeline.speed_curves.insert(20, held(2.0));
    assert!(timeline.validate().is_err());
    timeline.repair_tracks_fx();
    assert!(!timeline.speed_curves.contains_key(&20));

    timeline.set_speed_curve(id, Some(held(2.0))).unwrap();
    timeline
        .primary_retimes
        .insert(id, Retime::Reverse { speed: 1.0 });
    let error = format!("{:#}", timeline.validate().unwrap_err());
    assert!(error.contains("cannot have both"), "{error}");
}

#[test]
fn v5_migration_to_v7_defaults_to_no_curve_and_preserves_old_retime_grade_and_links() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("v5.kadrs");
    let new = dir.path().join("v6.kadrs");
    let (mut original, ids) = base(&[1_000, 1_000]);
    let [a, b] = ids.try_into().unwrap();
    original
        .set_primary_retime(a, Retime::Reverse { speed: 1.5 })
        .unwrap();
    original
        .set_color_grade(
            a,
            ColorGrade {
                saturation: 0.8,
                ..ColorGrade::default()
            },
        )
        .unwrap();
    original.set_gap_before(b, 100).unwrap();
    let mut v5 = json!({"version":5,"timeline":original});
    v5["timeline"]
        .as_object_mut()
        .unwrap()
        .remove("speed_curves");
    v5["timeline"]["base"]["clips"][0]["media"]["path"] = json!("assets/relative.mp4");
    let bytes = serde_json::to_vec(&v5).unwrap();
    fs::write(&old, &bytes).unwrap();

    let mut migrated = Timeline::load(&old).unwrap();
    assert!(migrated.speed_curves.is_empty());
    assert_eq!(migrated.primary_retime(a), original.primary_retime(a));
    assert_eq!(migrated.color_grade(a), original.color_grade(a));
    assert_eq!(migrated.gap_before(b), 100);
    assert_eq!(
        migrated.base.clips[0].media.path,
        dir.path().join("assets").join("relative.mp4")
    );
    assert_eq!(fs::read(&old).unwrap(), bytes);

    migrated.set_speed_curve(b, Some(held(0.5))).unwrap();
    migrated.save(&new).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&new).unwrap()).unwrap();
    assert_eq!(saved["version"], 10);
    assert_eq!(
        saved["timeline"]["speed_curves"][b.to_string()]["keys"][0]["speed"],
        0.5
    );
    assert_eq!(Timeline::load(&new).unwrap(), migrated);
}
