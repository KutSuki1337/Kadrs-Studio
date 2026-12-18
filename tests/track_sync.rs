use kadrs::{
    grade::ColorGrade,
    model::Media,
    native_v1::NativeV1,
    timeline::{AudioClip, Timeline, Transition, TransitionKind},
    track_locks::authorize_edit,
};

const AUDIO_ID: u64 = 10_000;

fn media(name: &str) -> Media {
    Media {
        path: std::env::temp_dir().join(name),
        duration_ms: 4_000,
        has_audio: true,
    }
}

fn audio(id: u64, track: u8, start_ms: u64, end_ms: u64) -> AudioClip {
    AudioClip {
        id,
        path: std::env::temp_dir().join("sync-guard.wav"),
        source_duration_ms: 6_000,
        in_ms: 100,
        out_ms: 100 + (end_ms - start_ms),
        start_ms,
        gain: 1.0,
        track,
    }
}

fn legacy(fps: u32) -> Timeline {
    let mut timeline = Timeline::default();
    timeline.base.fps = fps;
    for name in ["sync-left.mp4", "sync-right.mp4", "sync-tail.mp4"] {
        timeline.append_video(media(name)).unwrap();
    }
    for clip in &mut timeline.base.clips {
        (clip.in_ms, clip.out_ms) = (500, 1_500);
    }
    timeline.validate().unwrap();
    timeline
}

fn native(mut timeline: Timeline) -> Timeline {
    let geometry = NativeV1::from_legacy(&timeline).unwrap();
    geometry.apply_projection(&mut timeline).unwrap();
    timeline.native_v1 = Some(geometry);
    timeline.validate().unwrap();
    timeline
}

fn protected(mut timeline: Timeline, range: Option<(u64, u64)>) -> Timeline {
    if let Some((start, end)) = range {
        timeline.audio.push(audio(AUDIO_ID, 0, start, end));
    }
    timeline.set_sync_lock(0, true).unwrap();
    timeline.validate().unwrap();
    timeline
}

fn candidate(before: &Timeline, mutate: impl FnOnce(&mut NativeV1)) -> Timeline {
    let mut after = before.clone();
    let mut geometry = before.native_v1.clone().unwrap();
    mutate(&mut geometry);
    geometry.apply_projection(&mut after).unwrap();
    after.native_v1 = Some(geometry);
    after.validate().unwrap();
    after
}

/// Construct a single exact Roll candidate independently of the edit planner:
/// only [seam,seam+delta) or [seam+delta,seam) changes donor or source frame.
fn roll(before: &Timeline, delta: i64) -> Timeline {
    candidate(before, |native| {
        let left_out = &mut native.clips[0].source_out;
        *left_out = left_out.checked_add_signed(delta).unwrap();
        let right_in = &mut native.clips[1].source_in;
        *right_in = right_in.checked_add_signed(delta).unwrap();
    })
}

fn check_roll(fps: u32, range: (u64, u64), delta: i64, expect_allow: bool) {
    let before = protected(native(legacy(fps)), Some(range));
    let before_snapshot = before.clone();
    let after = roll(&before, delta);
    let after_snapshot = after.clone();
    let actual = authorize_edit(&before, &after);
    assert_eq!(
        actual.is_ok(),
        expect_allow,
        "{fps} fps, delta={delta}, audio={range:?}: {actual:?}"
    );
    if !expect_allow {
        let text = format!("{:#}", actual.unwrap_err());
        assert!(
            text.contains("синхронизации") && text.contains(&AUDIO_ID.to_string()),
            "{text}"
        );
    }
    assert_eq!(
        before, before_snapshot,
        "authorization must not alter live data"
    );
    assert_eq!(
        after, after_snapshot,
        "authorization must not alter candidate data"
    );
}

#[test]
fn one_frame_roll_intersects_exact_native_audio_clock_in_both_directions() {
    for fps in [24_u32, 30, 60, 120] {
        let fps64 = u64::from(fps);
        let last_ms = 1_000 + 1_000 / fps64;
        let edge_ceil = 1_000 + 1_000_u64.div_ceil(fps64);
        check_roll(fps, (900, 1_000), 1, true); // touch at exact seam
        check_roll(fps, (last_ms, edge_ceil), 1, false); // fractional trailing samples
        check_roll(fps, (edge_ceil, edge_ceil + 12), 1, true);
        check_roll(fps, (2_100, 2_150), 1, true); // far future audio is not auto-rippled
        check_roll(fps, (1_000, 1_001), -1, true); // touch at exact seam
        check_roll(fps, (999, 1_000), -1, false);
    }
}

#[test]
fn slip_changes_picture_everywhere_in_selected_span_and_ripple_changes_suffix() {
    for fps in [24, 60, 120] {
        let on_first = protected(native(legacy(fps)), Some((300, 450)));
        let slipped = candidate(&on_first, |n| {
            n.clips[0].source_in += 1;
            n.clips[0].source_out += 1;
        });
        assert!(authorize_edit(&on_first, &slipped).is_err());

        let on_third = protected(native(legacy(fps)), Some((2_100, 2_200)));
        let slipped = candidate(&on_third, |n| {
            n.clips[0].source_in += 1;
            n.clips[0].source_out += 1;
        });
        authorize_edit(&on_third, &slipped).unwrap();
        let rippled = candidate(&on_third, |n| n.clips[0].source_out += 1);
        assert!(authorize_edit(&on_third, &rippled).is_err());
    }
}

#[test]
fn blank_gaps_and_constant_source_mapping_do_not_overprotect() {
    let mut timeline = legacy(120);
    timeline
        .set_gap_before(timeline.base.clips[1].id, 1_000)
        .unwrap();
    let before = protected(native(timeline), Some((1_200, 1_800)));
    // Extend clip 1 by one frame, move clip 2's gap closer by one frame:
    // only the first frame of the blank gap changes from black to picture.
    let after = candidate(&before, |n| {
        n.clips[0].source_out += 1;
        n.clips[1].gap -= 1;
    });
    authorize_edit(&before, &after).unwrap();

    let mut under_first_blank = before.clone();
    under_first_blank.audio[0] = audio(AUDIO_ID, 0, 1_001, 1_005);
    let after = candidate(&under_first_blank, |n| {
        n.clips[0].source_out += 1;
        n.clips[1].gap -= 1;
    });
    assert!(authorize_edit(&under_first_blank, &after).is_err());
}

#[test]
fn track_sync_is_independent_of_gain_mute_name_and_color_grade() {
    let before = protected(native(legacy(120)), Some((950, 1_100)));
    let mut after = before.clone();
    after.audio[0].gain = 0.1;
    after.audio_tracks[0].enabled = false;
    after.audio_tracks[0].name = "reference".into();
    after.base.clips[0].volume = 0.3;
    after.color_grades.insert(
        after.base.clips[0].id,
        ColorGrade {
            brightness: 0.12,
            ..ColorGrade::default()
        },
    );
    after.validate().unwrap();
    authorize_edit(&before, &after).unwrap();
    // Muting doesn't turn the protection off.
    assert!(authorize_edit(&after, &roll(&after, 1)).is_err());
}

#[test]
fn protected_audio_source_trim_assignment_and_membership_cannot_change() {
    let before = protected(native(legacy(120)), Some((950, 1_100)));
    let mutations: [fn(&mut Timeline); 8] = [
        |t| t.audio[0].start_ms += 1,
        |t| t.audio[0].in_ms += 1,
        |t| t.audio[0].out_ms += 1,
        |t| t.audio[0].path = t.audio[0].path.with_file_name("other.wav"),
        |t| t.audio[0].source_duration_ms += 1,
        |t| t.audio[0].track = 1,
        |t| t.audio.clear(),
        |t| t.audio.push(audio(AUDIO_ID + 1, 0, 1_500, 2_000)),
    ];
    for mutate in mutations {
        let mut after = before.clone();
        mutate(&mut after);
        after.validate().unwrap();
        assert!(authorize_edit(&before, &after).is_err());
    }
    let mut other = before.clone();
    other.audio.push(audio(AUDIO_ID + 1, 1, 1_500, 2_000));
    authorize_edit(&before, &other).unwrap();
    let mut moved_into = other.clone();
    moved_into.audio[1].track = 0;
    assert!(authorize_edit(&other, &moved_into).is_err());
}

#[test]
fn detached_stream_and_anchor_are_not_reauthorized_by_sync() {
    let mut before = legacy(120);
    let v1_id = before.base.clips[0].id;
    let audio_id = before.detach_source_audio(v1_id, 1, 0).unwrap();
    before.set_sync_lock(0, true).unwrap();
    let mut after = before.clone();
    after
        .detached_audio
        .get_mut(&audio_id)
        .unwrap()
        .stream_index = 2;
    after.validate().unwrap();
    assert!(authorize_edit(&before, &after).is_err());
    let mut after = before.clone();
    after.detached_audio.remove(&audio_id);
    after.audio.clear();
    after.validate().unwrap();
    assert!(authorize_edit(&before, &after).is_err());

    let before = protected(legacy(120), Some((2_200, 2_300)));
    let mut after = before.clone();
    after.set_sync_lock(0, false).unwrap();
    after.detach_source_audio(v1_id, 1, 1).unwrap();
    after.set_sync_lock(0, true).unwrap();
    // Even detaching to an unprotected lane changes V1 attachment; that
    // mixed legacy mapping cannot be proven from the native grid.
    assert!(authorize_edit(&before, &after).is_err());
}

#[test]
fn exact_legacy_migration_allowed_but_unproved_v1_changes_fail_closed() {
    let before = protected(legacy(120), Some((2_200, 2_300)));
    let exact = native(before.clone());
    authorize_edit(&before, &exact).unwrap();
    let rolled = roll(&exact, 1);
    authorize_edit(&before, &rolled).unwrap();

    let mut legacy_exact = before.clone();
    legacy_exact.base.clips[0].in_ms += 25;
    legacy_exact.base.clips[0].out_ms += 25;
    authorize_edit(&before, &legacy_exact).unwrap();

    let mut legacy_unproved = before.clone();
    legacy_unproved.base.clips[0].in_ms += 1;
    legacy_unproved.base.clips[0].out_ms += 1;
    assert!(authorize_edit(&before, &legacy_unproved).is_err());
    let mut look = legacy_unproved.clone();
    look.base.clips[0].volume = 0.4;
    authorize_edit(&legacy_unproved, &look).unwrap();

    let mut transition = before.clone();
    let left = transition.base.clips[0].id;
    transition.transitions.push(Transition {
        after_id: left,
        kind: TransitionKind::Dissolve,
        duration_ms: 100,
    });
    transition.validate().unwrap();
    assert!(authorize_edit(&before, &transition).is_err());

    let mut rate = before.clone();
    rate.base.fps = 60;
    assert!(authorize_edit(&before, &rate).is_err());
}

#[test]
fn empty_marks_do_not_guard_v1_but_still_guard_lane_membership() {
    let before = protected(native(legacy(120)), None);
    authorize_edit(&before, &roll(&before, 1)).unwrap();
    let mut after = before.clone();
    after.audio.push(audio(AUDIO_ID, 0, 1_001, 1_005));
    assert!(authorize_edit(&before, &after).is_err());
    let mut before = before;
    before.set_sync_lock(0, false).unwrap();
    authorize_edit(&before, &roll(&before, 1)).unwrap();
}

#[test]
fn distant_programme_uses_wide_sample_arithmetic_not_a_frame_scan() {
    // At 48 kHz this absolute millisecond position exceeds u64 samples.
    // The test is model-only: it does not ask an encoder to fill that gap.
    let gap: u64 = 2_000_000_000_000_000_000;
    assert!(u128::from(gap) * 48 > u128::from(u64::MAX));
    let mut timeline = legacy(120);
    timeline
        .set_gap_before(timeline.base.clips[1].id, gap)
        .unwrap();
    let t = native(timeline);
    let far = protected(t.clone(), Some((gap + 2_020, gap + 2_021)));
    let near = protected(t, Some((500, 699)));
    for (before, allow) in [(far, false), (near, true)] {
        let shifted = candidate(&before, |n| {
            n.clips[2].source_in += 1;
            n.clips[2].source_out += 1;
        });
        assert_eq!(authorize_edit(&before, &shifted).is_ok(), allow);
    }
}
