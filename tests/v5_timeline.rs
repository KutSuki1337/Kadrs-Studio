use kadrs::grade::ColorGrade;
use kadrs::model::Media;
use kadrs::retime::{Retime, MAX_FREEZE_MS};
use kadrs::timeline::{Overlay, Timeline, Title, TransitionKind};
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

fn overlay(id: u64) -> Overlay {
    Overlay {
        id,
        media: media("overlay.mp4", 450),
        start_ms: 425,
        in_ms: 0,
        out_ms: 450,
        x: 0.1,
        y: 0.2,
        width: 0.4,
        opacity: 0.85,
    }
}

fn grade() -> ColorGrade {
    ColorGrade {
        brightness: 0.15,
        contrast: 1.15,
        saturation: 0.6,
        gamma: 1.1,
    }
}

fn spans(timeline: &Timeline) -> Vec<(u64, u64)> {
    timeline
        .video_spans()
        .into_iter()
        .map(|s| (s.start_ms, s.end_ms))
        .collect()
}

#[test]
fn retime_clock_rounds_nearest_duration_floors_samples_and_handles_u64_exactly() {
    assert!(Retime::default().is_identity());
    assert_eq!(
        Retime::default().checked_duration_ms(u64::MAX).unwrap(),
        u64::MAX
    );
    assert_eq!(
        Retime::default().source_ms(0, u64::MAX, u64::MAX - 1),
        Some(u64::MAX - 1)
    );
    let fast = Retime::Forward { speed: 4.0 };
    assert_eq!(fast.duration_ms(1), 1);
    assert_eq!(fast.duration_ms(6), 2); // 1.5 -> 2
    assert_eq!(fast.source_ms(100, 106, 1), Some(104));
    assert_eq!(fast.source_ms(100, 106, 2), None);
    let slow = Retime::Forward { speed: 0.25 };
    assert_eq!(slow.duration_ms(3), 12);
    assert_eq!(slow.source_ms(100, 103, 11), Some(102));
    assert!(slow.checked_duration_ms(u64::MAX).is_err());
    assert_eq!(slow.duration_ms(u64::MAX), u64::MAX);

    let reverse = Retime::Reverse { speed: 1.5 };
    assert_eq!(reverse.duration_ms(10), 7);
    assert_eq!(reverse.source_ms(50, 60, 0), Some(59));
    assert_eq!(reverse.source_ms(50, 60, 1), Some(58));
    assert_eq!(reverse.source_ms(50, 60, 6), Some(50));
    assert_eq!(reverse.source_ms(50, 60, 7), None);

    let freeze = Retime::Freeze {
        source_ms: 59,
        duration_ms: MAX_FREEZE_MS,
    };
    freeze.validate(50, 60).unwrap();
    assert_eq!(freeze.source_ms(50, 60, MAX_FREEZE_MS - 1), Some(59));
    assert_eq!(freeze.source_ms(50, 60, MAX_FREEZE_MS), None);
}

#[test]
fn retimed_spans_include_gaps_and_ripple_only_v1() {
    let (mut timeline, ids) = base(&[2_000, 1_000]);
    let [a, b] = ids.try_into().unwrap();
    timeline.base.trim(0, 200, 1_200).unwrap();
    timeline.set_gap_before(a, 100).unwrap();
    timeline.set_gap_before(b, 200).unwrap();
    timeline.overlays.push(overlay(30));
    timeline.titles.push(Title {
        id: 31,
        text: "Anchored".into(),
        start_ms: 1_905,
        end_ms: 2_500,
        x: 0.1,
        y: 0.1,
        size: 0.05,
        color: [255; 3],
    });
    let independent = (timeline.overlays.clone(), timeline.titles.clone());

    timeline
        .set_primary_retime(a, Retime::Forward { speed: 2.0 })
        .unwrap();
    assert_eq!(spans(&timeline), vec![(100, 600), (800, 1_800)]);
    assert_eq!(timeline.primary_duration_ms(a), Some(500));
    assert_eq!(timeline.primary_duration_ms(999), None);
    assert_eq!(timeline.duration_ms(), 2_500);
    assert_eq!(timeline.primary_source_ms(a, 99), None);
    assert_eq!(timeline.primary_source_ms(a, 100), Some(200));
    assert_eq!(timeline.primary_source_ms(a, 599), Some(1_198));
    assert_eq!(timeline.primary_source_ms(a, 600), None);
    assert_eq!(timeline.primary_source_ms(b, 799), None);

    timeline
        .set_primary_retime(a, Retime::Reverse { speed: 2.0 })
        .unwrap();
    assert_eq!(timeline.primary_source_ms(a, 100), Some(1_199));
    assert_eq!(timeline.primary_source_ms(a, 599), Some(201));
    timeline
        .set_primary_retime(
            a,
            Retime::Freeze {
                source_ms: 1_199,
                duration_ms: 700,
            },
        )
        .unwrap();
    assert_eq!(timeline.primary_duration_ms(a), Some(700));
    assert_eq!(spans(&timeline), vec![(100, 800), (1_000, 2_000)]);
    assert_eq!(timeline.primary_source_ms(a, 100), Some(1_199));
    assert_eq!(timeline.primary_source_ms(a, 799), Some(1_199));
    assert_eq!(timeline.primary_source_ms(a, 800), None);
    assert_eq!(timeline.gap_before(a), 100);
    assert_eq!(timeline.gap_before(b), 200);
    assert_eq!(
        (timeline.overlays.clone(), timeline.titles.clone()),
        independent
    );
    assert_eq!(timeline.snap_start(1_002, 40, None, 2_700, 5), 1_000);
    timeline.validate().unwrap();
}

#[test]
fn retiming_adjusts_adjacent_transitions_and_maps_both_active_clip_clocks() {
    let (mut timeline, ids) = base(&[1_000, 1_000, 1_000]);
    let [a, b, c] = ids.try_into().unwrap();
    timeline
        .set_transition(a, Some((TransitionKind::Dissolve, 300)))
        .unwrap();
    timeline
        .set_transition(b, Some((TransitionKind::SlideLeft, 300)))
        .unwrap();
    timeline
        .set_primary_retime(b, Retime::Forward { speed: 2.0 })
        .unwrap();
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
    timeline.validate().unwrap();

    timeline
        .set_primary_retime(
            b,
            Retime::Freeze {
                source_ms: 20,
                duration_ms: 30,
            },
        )
        .unwrap();
    assert!(timeline.transitions.is_empty());
    assert_eq!(
        spans(&timeline),
        vec![(0, 1_000), (1_000, 1_030), (1_030, 2_030)]
    );
    assert_eq!(timeline.primary_source_ms(b, 1_026), Some(20));
    assert_eq!(timeline.max_transition_ms(a), None);
    timeline.validate().unwrap();
}

#[test]
fn moving_a_retimed_clip_uses_its_output_duration() {
    let (mut timeline, ids) = base(&[1_000, 1_000, 1_000]);
    let [_a, b, c] = ids.try_into().unwrap();
    timeline.set_gap_before(b, 500).unwrap();
    timeline.set_gap_before(c, 500).unwrap();
    timeline
        .set_primary_retime(b, Retime::Reverse { speed: 2.0 })
        .unwrap();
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
fn invalid_retime_and_overflow_never_partially_edit_and_trim_keeps_the_sample() {
    let (mut timeline, ids) = base(&[1_000, 1_000]);
    let [a, b] = ids.try_into().unwrap();
    timeline.base.trim(0, 100, 900).unwrap();
    timeline
        .set_transition(a, Some((TransitionKind::Dissolve, 200)))
        .unwrap();
    let unchanged = timeline.clone();
    for invalid in [
        Retime::Forward { speed: 0.24 },
        Retime::Reverse { speed: 4.01 },
        Retime::Forward { speed: f32::NAN },
        Retime::Reverse {
            speed: f32::INFINITY,
        },
        Retime::Freeze {
            source_ms: 99,
            duration_ms: 200,
        },
        Retime::Freeze {
            source_ms: 900,
            duration_ms: 200,
        },
        Retime::Freeze {
            source_ms: 450,
            duration_ms: 0,
        },
        Retime::Freeze {
            source_ms: 450,
            duration_ms: MAX_FREEZE_MS + 1,
        },
    ] {
        assert!(
            timeline.set_primary_retime(a, invalid).is_err(),
            "{invalid:?}"
        );
        assert_eq!(timeline, unchanged);
    }
    assert!(timeline.set_primary_retime(999, Retime::default()).is_err());
    timeline.set_gap_before(a, u64::MAX - 1_600).unwrap();
    let near_max = timeline.clone();
    assert!(timeline
        .set_primary_retime(a, Retime::Forward { speed: 0.5 })
        .is_err());
    assert_eq!(timeline, near_max);

    timeline.set_gap_before(a, 0).unwrap();
    let freeze = Retime::Freeze {
        source_ms: 799,
        duration_ms: 600,
    };
    timeline.set_primary_retime(a, freeze).unwrap();
    timeline.base.trim(0, 100, 799).unwrap();
    timeline.repair_tracks_fx();
    timeline.repair_transitions();
    let error = format!("{:#}", timeline.validate().unwrap_err());
    assert!(
        error.contains("Freeze sample 799 ms is outside the clip trim"),
        "{error}"
    );
    assert_eq!(timeline.primary_retime(a), freeze);
    assert_eq!(timeline.primary_source_ms(a, 0), None);
    assert_eq!(timeline.primary_retime(b), Retime::default());
    timeline.set_primary_retime(a, Retime::default()).unwrap();
    assert!(!timeline.primary_retimes.contains_key(&a));
    timeline.validate().unwrap();
}

#[test]
fn nonidentity_split_rejects_but_ordinary_split_inherits_grade_and_cleans_refs() {
    let (mut timeline, ids) = base(&[1_000]);
    let a = ids[0];
    timeline.set_color_grade(a, grade()).unwrap();
    for retime in [
        Retime::Forward { speed: 2.0 },
        Retime::Reverse { speed: 1.0 },
        Retime::Freeze {
            source_ms: 500,
            duration_ms: 800,
        },
    ] {
        timeline.set_primary_retime(a, retime).unwrap();
        let unchanged = timeline.clone();
        let message = timeline.split_video(0, 400).unwrap_err().to_string();
        assert!(message.contains("before splitting"), "{message}");
        assert_eq!(timeline, unchanged);
    }
    timeline.set_primary_retime(a, Retime::default()).unwrap();
    let b = timeline.split_video(0, 400).unwrap();
    assert_eq!(timeline.color_grade(a), grade());
    assert_eq!(timeline.color_grade(b), grade());
    timeline
        .set_primary_retime(b, Retime::Reverse { speed: 1.0 })
        .unwrap();
    timeline.overlays.push(overlay(20));
    timeline.set_color_grade(20, grade()).unwrap();
    assert!(timeline
        .set_primary_retime(20, Retime::Reverse { speed: 1.0 })
        .is_err());

    timeline.base.remove(1).unwrap();
    timeline.overlays.clear();
    assert!(timeline.validate().is_err());
    timeline.repair_tracks_fx();
    assert!(!timeline.primary_retimes.contains_key(&b));
    assert!(!timeline.color_grades.contains_key(&b));
    assert!(!timeline.color_grades.contains_key(&20));
    assert_eq!(timeline.color_grade(a), grade());
    timeline.validate().unwrap();
}

#[test]
fn grade_is_video_only_validated_and_reset_removes_it() {
    let (mut timeline, ids) = base(&[1_000]);
    let a = ids[0];
    timeline.overlays.push(overlay(20));
    assert_eq!(timeline.color_grade(a), ColorGrade::default());
    timeline.set_color_grade(a, grade()).unwrap();
    timeline.set_color_grade(20, grade()).unwrap();
    let unchanged = timeline.clone();
    assert!(timeline.set_color_grade(999, grade()).is_err());
    assert!(timeline
        .set_color_grade(
            a,
            ColorGrade {
                gamma: f32::NAN,
                ..grade()
            }
        )
        .is_err());
    assert!(timeline
        .set_color_grade(
            20,
            ColorGrade {
                saturation: 2.1,
                ..grade()
            }
        )
        .is_err());
    assert_eq!(timeline, unchanged);
    timeline.set_color_grade(a, ColorGrade::default()).unwrap();
    assert!(!timeline.color_grades.contains_key(&a));
    assert_eq!(timeline.color_grade(20), grade());
    timeline.validate().unwrap();
}

#[test]
fn v4_project_migrates_in_memory_and_v7_saves_exact_clock_and_grades() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("v4.kadrs");
    let new = dir.path().join("v6.kadrs");
    let (mut original, ids) = base(&[500, 500]);
    let [a, b] = ids.try_into().unwrap();
    original.set_gap_before(b, 120).unwrap();
    original.overlays.push(overlay(20));
    let mut v4 = json!({"version":4,"timeline":original});
    let object = v4["timeline"].as_object_mut().unwrap();
    object.remove("primary_retimes");
    object.remove("color_grades");
    let bytes = serde_json::to_vec(&v4).unwrap();
    fs::write(&old, &bytes).unwrap();

    let mut migrated = Timeline::load(&old).unwrap();
    assert_eq!(migrated, original);
    assert_eq!(migrated.primary_retime(a), Retime::default());
    assert_eq!(migrated.color_grade(a), ColorGrade::default());
    assert_eq!(fs::read(&old).unwrap(), bytes);

    migrated
        .set_primary_retime(a, Retime::Reverse { speed: 0.5 })
        .unwrap();
    migrated
        .set_primary_retime(
            b,
            Retime::Freeze {
                source_ms: 100,
                duration_ms: 300,
            },
        )
        .unwrap();
    migrated.set_color_grade(a, grade()).unwrap();
    migrated.set_color_grade(20, grade()).unwrap();
    migrated.save(&new).unwrap();
    let data: serde_json::Value = serde_json::from_slice(&fs::read(&new).unwrap()).unwrap();
    assert_eq!(data["version"], 10);
    assert_eq!(
        data["timeline"]["primary_retimes"][a.to_string()]["Reverse"]["speed"],
        0.5
    );
    assert_eq!(
        data["timeline"]["primary_retimes"][b.to_string()]["Freeze"]["source_ms"],
        100
    );
    assert_eq!(data["timeline"]["v1_gaps"][b.to_string()], 120);
    assert_eq!(Timeline::load(&new).unwrap(), migrated);
    assert_eq!(migrated.duration_ms(), 1_420);
}
