use kadrs::{
    branches_compare::{MergeChoice, MergeKey, MergePlan, MergeStatus, MAX_MERGE_ROWS},
    grade::ColorGrade,
    model::{Clip, Media},
    motion_blur::{BlurQuality, MotionBlur},
    native_v1::NativeV1,
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    timeline::{AudioClip, Timeline, Title, TransitionKind},
    track_locks::Lane,
};
use std::path::Path;
use tempfile::tempdir;

const LEFT: u64 = 91;
const MID: u64 = 7;
const RIGHT: u64 = 52;
const BOTH: u64 = 21;
const AUDIO: u64 = 600;

fn video(dir: &Path, id: u64) -> Clip {
    Clip {
        id,
        media: Media {
            path: dir.join(format!("clip-{id}.mp4")),
            duration_ms: 3000,
            has_audio: true,
        },
        in_ms: 100,
        out_ms: 1100,
        blur_frames: 0,
        volume: 1.0,
    }
}

fn fixture(dir: &Path) -> Timeline {
    let mut t = Timeline::default();
    t.base.fps = 60;
    t.base.clips = [LEFT, MID, RIGHT, BOTH]
        .into_iter()
        .map(|id| video(dir, id))
        .collect();
    t.audio.push(AudioClip {
        id: AUDIO,
        path: dir.join("independent.wav"),
        source_duration_ms: 2400,
        in_ms: 475,
        out_ms: 1300,
        start_ms: 615,
        gain: 0.85,
        track: 1,
    });
    t.titles.push(Title {
        id: 300,
        text: "Inherited title".into(),
        start_ms: 120,
        end_ms: 600,
        x: 0.0,
        y: 0.2,
        size: 0.08,
        color: [134, 154, 170],
    });
    t.set_temporal_strokes(
        RIGHT,
        vec![TemporalStroke {
            id: 301,
            start_ms: 230,
            end_ms: 630,
            mode: TemporalMode::Delay { delay_ms: 185 },
            points: vec![BrushPoint { x: 0.26, y: 0.54 }],
            radius: 0.10,
            feather: 0.31,
            strength: 0.75,
        }],
    )
    .unwrap();
    t.set_transition(LEFT, Some((TransitionKind::Dissolve, 250)))
        .unwrap();
    t.validate().unwrap();
    t
}

fn clip_mut(t: &mut Timeline, id: u64) -> &mut Clip {
    t.base.clips.iter_mut().find(|c| c.id == id).unwrap()
}

fn volume(t: &mut Timeline, id: u64, gain: f32) {
    clip_mut(t, id).volume = gain;
}

fn grade(brightness: f32, saturation: f32) -> ColorGrade {
    ColorGrade {
        brightness,
        saturation,
        ..Default::default()
    }
}

fn blur(amount: u16, shutter_degrees: u16) -> MotionBlur {
    MotionBlur {
        amount,
        shutter_degrees,
        quality: BlurQuality::High,
    }
}

fn state_bytes(t: &Timeline) -> Vec<u8> {
    serde_json::to_vec(t).unwrap()
}

#[test]
fn mixed_independent_conflicts_take_entire_look_keep_volume_and_allow_optional_incoming() {
    let dir = tempdir().unwrap();
    let mut parent = fixture(dir.path());
    parent.color_grades.insert(LEFT, grade(0.05, 1.15));
    parent.motion_blurs.insert(LEFT, blur(18, 145));
    clip_mut(&mut parent, LEFT).blur_frames = 2;
    parent.set_edit_lock(Lane::Audio(1), true).unwrap();
    let initial = state_bytes(&parent);

    let mut current = parent.clone();
    current.color_grades.insert(LEFT, grade(0.11, 1.20));
    current.motion_blurs.insert(LEFT, blur(36, 157));
    clip_mut(&mut current, LEFT).blur_frames = 3;
    volume(&mut current, LEFT, 0.65);
    volume(&mut current, MID, 0.31);
    current.color_grades.insert(BOTH, grade(-0.14, 1.43));

    let mut incoming = parent.clone();
    incoming.color_grades.insert(LEFT, grade(-0.10, 1.55));
    incoming.motion_blurs.remove(&LEFT);
    clip_mut(&mut incoming, LEFT).blur_frames = 5;
    volume(&mut incoming, MID, 0.86);
    incoming.color_grades.insert(RIGHT, grade(0.04, 0.53));
    volume(&mut incoming, RIGHT, 0.78);
    incoming.color_grades.insert(BOTH, grade(-0.14, 1.43));

    for child in [&current, &incoming] {
        MergePlan::compare(Some(&parent), &parent, child)
            .unwrap()
            .check_supported_branch_child()
            .unwrap();
    }
    let plan = MergePlan::compare(Some(&parent), &current, &incoming).unwrap();
    assert_eq!(
        plan.rows()
            .iter()
            .map(|row| (row.key, row.status))
            .collect::<Vec<_>>(),
        [
            (MergeKey::ClipLook(RIGHT), MergeStatus::Incoming),
            (MergeKey::ClipLook(LEFT), MergeStatus::Conflict),
            (MergeKey::ClipVolume(MID), MergeStatus::Conflict),
            (MergeKey::ClipVolume(RIGHT), MergeStatus::Incoming),
            (MergeKey::ClipVolume(LEFT), MergeStatus::Current),
        ]
    );
    let left_look = &plan.rows()[1];
    assert!(left_look.base.as_deref().unwrap().contains("0.05/1/1.15/1"));
    assert!(left_look
        .base
        .as_deref()
        .unwrap()
        .contains("18% / 145° / High"));
    assert!(left_look.current.contains("36% / 157° / High"));
    assert!(left_look.incoming.contains("-0.1/1/1.55/1"));
    assert!(left_look.incoming.contains("Trail 5 кадр."));
    let mid = &plan.rows()[2];
    assert_eq!(
        (
            mid.base.as_deref(),
            mid.current.as_str(),
            mid.incoming.as_str()
        ),
        (Some("1×"), "0.31×", "0.86×")
    );

    let choices = [
        (MergeKey::ClipVolume(MID), MergeChoice::KeepCurrent),
        (MergeKey::ClipLook(RIGHT), MergeChoice::TakeIncoming),
        (MergeKey::ClipLook(LEFT), MergeChoice::TakeIncoming),
    ];
    let before = state_bytes(&current);
    let theirs = state_bytes(&incoming);
    let staged = plan.apply_sibling_choices(&current, &choices).unwrap();
    let mut expected = current.clone();
    expected.color_grades.insert(LEFT, grade(-0.10, 1.55));
    expected.color_grades.insert(RIGHT, grade(0.04, 0.53));
    expected.motion_blurs.remove(&LEFT);
    clip_mut(&mut expected, LEFT).blur_frames = 5;
    assert_eq!(state_bytes(&staged), state_bytes(&expected));
    assert_eq!(staged.video_spans(), current.video_spans());
    assert_eq!(staged.duration_ms(), current.duration_ms());
    assert_eq!(state_bytes(&current), before);
    assert_eq!(state_bytes(&incoming), theirs);
    assert_eq!(state_bytes(&parent), initial);
    assert!(
        fs_is_empty(dir.path()),
        "pure compare must neither read media nor write receipts"
    );

    assert!(
        plan.apply_sibling_choices(&current, &choices[1..]).is_err(),
        "even a Keep conflict is mandatory"
    );
    let only_keeps = [
        (MergeKey::ClipLook(LEFT), MergeChoice::KeepCurrent),
        (MergeKey::ClipVolume(MID), MergeChoice::KeepCurrent),
    ];
    assert!(
        plan.apply_sibling_choices(&current, &only_keeps).is_err(),
        "no change must not stage a candidate"
    );
    let mut duplicate = choices.to_vec();
    duplicate.push(choices[0]);
    assert!(plan.apply_sibling_choices(&current, &duplicate).is_err());
    for unknown_or_forbidden in [
        (MergeKey::ClipLook(99), MergeChoice::TakeIncoming),
        (MergeKey::ClipVolume(LEFT), MergeChoice::TakeIncoming),
        (MergeKey::ClipVolume(RIGHT), MergeChoice::KeepCurrent),
    ] {
        let mut invalid = choices.to_vec();
        invalid.push(unknown_or_forbidden);
        assert!(plan.apply_sibling_choices(&current, &invalid).is_err());
    }
    assert!(
        plan.apply(&current, &[MergeKey::ClipLook(LEFT)]).is_err(),
        "legacy Apply never auto-resolves conflict"
    );
    assert!(plan.apply(&current, &[MergeKey::ClipLook(RIGHT)]).is_ok());
}

fn fs_is_empty(path: &Path) -> bool {
    std::fs::read_dir(path).unwrap().next().is_none()
}

#[test]
fn inherited_volume_three_value_truth_table_and_choice_cross_type_guards() {
    let dir = tempdir().unwrap();
    let seed = fixture(dir.path());
    let key = MergeKey::ClipVolume(MID);
    for v_base in [0.25, 0.5, 1.0] {
        for v_current in [0.25, 0.5, 1.0] {
            for v_incoming in [0.25, 0.5, 1.0] {
                let (mut base, mut current, mut incoming) =
                    (seed.clone(), seed.clone(), seed.clone());
                for (t, v) in [
                    (&mut base, v_base),
                    (&mut current, v_current),
                    (&mut incoming, v_incoming),
                ] {
                    volume(t, MID, v);
                }
                let plan = MergePlan::compare(Some(&base), &current, &incoming).unwrap();
                let expected = if v_current == v_incoming {
                    None
                } else if v_base == v_current {
                    Some(MergeStatus::Incoming)
                } else if v_base == v_incoming {
                    Some(MergeStatus::Current)
                } else {
                    Some(MergeStatus::Conflict)
                };
                assert_eq!(plan.rows().first().map(|r| r.status), expected);
                assert!(plan.apply_sibling_choices(&current, &[]).is_err());
                assert!(plan
                    .apply_sibling_choices(&current, &[(key, MergeChoice::KeepCurrent)])
                    .is_err());
                let selected =
                    plan.apply_sibling_choices(&current, &[(key, MergeChoice::TakeIncoming)]);
                if matches!(
                    expected,
                    Some(MergeStatus::Incoming | MergeStatus::Conflict)
                ) {
                    let mut oracle = current.clone();
                    volume(&mut oracle, MID, v_incoming);
                    assert_eq!(state_bytes(&selected.unwrap()), state_bytes(&oracle));
                } else {
                    assert!(selected.is_err());
                }
            }
        }
    }

    let mut unsupported = seed.clone();
    unsupported.audio[0].gain = 0.62;
    unsupported
        .set_transition(LEFT, Some((TransitionKind::WipeLeft, 250)))
        .unwrap();
    let plan = MergePlan::compare(Some(&seed), &seed, &unsupported).unwrap();
    for key in [MergeKey::AudioGain(AUDIO), MergeKey::Transition(LEFT)] {
        assert!(
            plan.rows()
                .iter()
                .any(|r| r.key == key && r.status == MergeStatus::Incoming),
            "legacy still classifies"
        );
        assert!(plan
            .apply_sibling_choices(&seed, &[(key, MergeChoice::TakeIncoming)])
            .is_err());
        assert!(
            plan.apply(&seed, &[key]).is_ok(),
            "legacy application still valid on its wider groups"
        );
    }
    assert!(plan.check_supported_branch_child().is_err());
}

#[test]
fn child_orientation_and_complete_scope_require_the_exact_parent_and_guard_invisible_fields() {
    let root = tempdir().unwrap();
    let parent = fixture(root.path());
    let mut child = parent.clone();
    volume(&mut child, MID, 0.52);
    assert!(MergePlan::compare(Some(&parent), &parent, &parent)
        .unwrap()
        .check_supported_branch_child()
        .is_ok());
    assert!(MergePlan::compare(Some(&parent), &parent, &child)
        .unwrap()
        .check_supported_branch_child()
        .is_ok());
    assert!(MergePlan::compare(None, &parent, &child)
        .unwrap()
        .check_supported_branch_child()
        .is_err());
    assert!(MergePlan::compare(Some(&parent), &child, &parent)
        .unwrap()
        .check_supported_branch_child()
        .is_err());
    for invalid in [
        {
            let mut t = child.clone();
            t.titles[0].text.push('!');
            t
        },
        {
            let mut t = child.clone();
            t.base.clips[2].media.path = root.path().join("sibling-copy.mp4");
            t
        },
        {
            let mut t = child.clone();
            t.base.clips[2].in_ms += 1;
            t
        },
        {
            let mut t = child.clone();
            t.base.clips.swap(2, 3);
            t
        },
        {
            let mut t = child.clone();
            t.captions_visible = false;
            t
        },
        {
            let mut t = child.clone();
            t.titles[0].x = -0.0;
            t
        },
    ] {
        let plan = MergePlan::compare(Some(&parent), &parent, &invalid).unwrap();
        assert!(plan.check_supported_branch_child().is_err());
    }
    let mut structurally_same_a = child.clone();
    structurally_same_a.captions_visible = false;
    let mut structurally_same_b = structurally_same_a.clone();
    volume(&mut structurally_same_b, MID, 0.86);
    let plan =
        MergePlan::compare(Some(&parent), &structurally_same_a, &structurally_same_b).unwrap();
    assert_eq!(
        plan.rows().len(),
        1,
        "forbidden identical fields are invisible in pairwise compare"
    );
    assert_eq!(plan.rows()[0].status, MergeStatus::Conflict);
    assert!(plan
        .apply_sibling_choices(
            &structurally_same_a,
            &[(MergeKey::ClipVolume(MID), MergeChoice::TakeIncoming)]
        )
        .is_err());

    let plan = MergePlan::compare(Some(&parent), &parent, &child).unwrap();
    let mut stale = parent.clone();
    stale.titles[0].x = -0.0;
    assert_eq!(
        parent, stale,
        "ordinary PartialEq does not observe signed zero"
    );
    assert_ne!(state_bytes(&parent), state_bytes(&stale));
    let error = plan
        .apply_sibling_choices(
            &stale,
            &[(MergeKey::ClipVolume(MID), MergeChoice::TakeIncoming)],
        )
        .unwrap_err();
    assert!(error.to_string().contains("changed since comparison"));
}

#[test]
fn unchanged_native_clock_inherits_but_linked_volume_and_v1_locked_diffs_are_not_sibling_edits() {
    let dir = tempdir().unwrap();
    let mut base = Timeline::default();
    base.base.fps = 60;
    base.base.clips.push(video(dir.path(), LEFT)); // exact 100 and 1100 ms bounds
    base.native_v1 = Some(NativeV1::from_legacy(&base).unwrap());
    let mut theirs = base.clone();
    theirs.color_grades.insert(LEFT, grade(0.10, 0.85));
    volume(&mut theirs, LEFT, 0.78);
    let plan = MergePlan::compare(Some(&base), &base, &theirs).unwrap();
    plan.check_supported_branch_child().unwrap();
    let merged = plan
        .apply_sibling_choices(
            &base,
            &[
                (MergeKey::ClipLook(LEFT), MergeChoice::TakeIncoming),
                (MergeKey::ClipVolume(LEFT), MergeChoice::TakeIncoming),
            ],
        )
        .unwrap();
    assert_eq!(state_bytes(&merged), state_bytes(&theirs));
    assert_eq!(merged.native_v1, base.native_v1);
    assert_eq!(merged.video_spans(), base.video_spans());

    let mut linked = fixture(dir.path());
    linked.detach_source_audio(RIGHT, 1, 0).unwrap();
    let mut linked_edit = linked.clone();
    volume(&mut linked_edit, RIGHT, 0.5);
    let plan = MergePlan::compare(Some(&linked), &linked, &linked_edit).unwrap();
    assert_eq!(plan.rows()[0].status, MergeStatus::Unsupported);
    assert!(plan.check_supported_branch_child().is_err());
    assert!(plan
        .apply_sibling_choices(
            &linked,
            &[(MergeKey::ClipVolume(RIGHT), MergeChoice::TakeIncoming)]
        )
        .is_err());

    let mut locked = fixture(dir.path());
    locked.set_edit_lock(Lane::V1, true).unwrap();
    let mut locked_edit = locked.clone();
    volume(&mut locked_edit, MID, 0.5);
    let plan = MergePlan::compare(Some(&locked), &locked, &locked_edit).unwrap();
    assert_eq!(plan.rows()[0].status, MergeStatus::Unsupported);
    assert!(plan.check_supported_branch_child().is_err());
    assert!(plan
        .apply_sibling_choices(
            &locked,
            &[(MergeKey::ClipVolume(MID), MergeChoice::TakeIncoming)]
        )
        .is_err());
}

#[test]
fn comparison_and_review_deny_excessive_rows_or_choices() {
    let dir = tempdir().unwrap();
    let mut base = Timeline::default();
    base.base.clips = (1..=(MAX_MERGE_ROWS as u64 / 2 + 1))
        .map(|id| video(dir.path(), id))
        .collect();
    let mut incoming = base.clone();
    for c in &mut incoming.base.clips {
        c.volume = 0.7;
        c.blur_frames = 2;
    }
    assert!(MergePlan::compare(Some(&base), &base, &incoming).is_err());
    incoming = base.clone();
    volume(&mut incoming, LEFT, 0.75);
    let ok = MergePlan::compare(Some(&base), &base, &incoming).unwrap();
    let excessive =
        vec![(MergeKey::ClipVolume(LEFT), MergeChoice::TakeIncoming); MAX_MERGE_ROWS + 1];
    assert!(ok.apply_sibling_choices(&base, &excessive).is_err());
}
