use anyhow::Result;
use kadrs::{
    grade::ColorGrade,
    model::Media,
    native_v1::NativeV1,
    precision_edit::{plan, plan_native, Operation, PrecisionChange},
    timeline::{AudioClip, Timeline, Title, TransitionKind},
    track_locks::Lane,
};
use std::path::Path;

fn fixture(dir: &Path, fps: u32) -> Result<(Timeline, [u64; 4])> {
    let mut timeline = Timeline::default();
    timeline.base.fps = fps;
    let mut ids = [0; 4];
    for (index, id) in ids.iter_mut().enumerate() {
        *id = timeline.append_video(Media {
            path: dir.join(format!("unchanged source #{index}.mp4")),
            duration_ms: 4_001,
            has_audio: true,
        })?;
        timeline.trim_video(index, 1_000, 2_000)?;
    }
    for id in [ids[0], ids[1], ids[3]] {
        timeline.set_gap_before(id, 500)?;
    }
    timeline.base.clips[2].volume = 0.63;
    timeline.set_color_grade(
        ids[1],
        ColorGrade {
            brightness: 0.12,
            ..ColorGrade::default()
        },
    )?;
    timeline.audio.push(AudioClip {
        id: timeline.fresh_id()?,
        path: dir.join("original independent A1.wav"),
        source_duration_ms: 7_000,
        in_ms: 269,
        out_ms: 2_693,
        start_ms: 913,
        gain: 0.86,
        track: 0,
    });
    timeline.titles.push(Title {
        id: timeline.fresh_id()?,
        text: "Не зависит от стыка V1".into(),
        start_ms: 149,
        end_ms: 2_541,
        x: 0.1,
        y: 0.2,
        size: 0.07,
        color: [210, 149, 51],
    });
    timeline.validate()?;
    Ok((timeline, ids))
}

fn native(t: &Timeline) -> Result<Timeline> {
    let sidecar = NativeV1::from_legacy(t)?;
    let mut native = t.clone();
    sidecar.apply_projection(&mut native)?;
    native.native_v1 = Some(sidecar);
    native.validate()?;
    Ok(native)
}

fn assert_same_non_geometry(before: &Timeline, after: &Timeline) {
    let mut reset = after.clone();
    reset.native_v1.clone_from(&before.native_v1);
    for (new, old) in reset.base.clips.iter_mut().zip(&before.base.clips) {
        new.in_ms = old.in_ms;
        new.out_ms = old.out_ms;
    }
    assert_eq!(&reset, before);
}

#[test]
fn one_frame_roll_moves_only_the_selected_seam_in_both_directions_at_every_native_rate(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    for fps in [24, 30, 60, 120] {
        let (timeline, ids) = fixture(dir.path(), fps)?;
        let untouched = timeline.clone();
        let initial_native = native(&timeline)?;
        let f = u64::from(fps);
        for delta in [-1, 1] {
            let plan = plan_native(&timeline, ids[1], Operation::Roll, delta, false)?.unwrap();
            let moved_cut = (3 * f).checked_add_signed(delta).unwrap();
            let moved_right_source = f.checked_add_signed(delta).unwrap();
            let moved_left_source = (2 * f).checked_add_signed(delta).unwrap();
            assert_eq!(
                plan.changes,
                [
                    PrecisionChange {
                        id: ids[1],
                        before: [2 * f, 3 * f, f, 2 * f],
                        after: [2 * f, moved_cut, f, moved_left_source],
                    },
                    PrecisionChange {
                        id: ids[2],
                        before: [3 * f, 4 * f, f, 2 * f],
                        after: [moved_cut, 4 * f, moved_right_source, 2 * f],
                    },
                ]
            );
            assert_eq!(
                plan.proof_ids,
                [ids[1], ids[0], ids[2], ids[3]],
                "first conversion must prove every original, not only the two trims"
            );
            let next = plan.timeline.native_v1.as_ref().unwrap();
            let spans = next.spans()?;
            let old = initial_native.native_v1.as_ref().unwrap().spans()?;
            assert_eq!(spans[0], old[0]);
            assert_eq!(spans[3], old[3]);
            assert_eq!(spans[1].end, spans[2].start);
            assert_eq!(spans[1].start, old[1].start);
            assert_eq!(spans[2].end, old[2].end);
            assert_eq!(next.fps, fps);
            let rounded_cut = (moved_cut * 1_000 + f / 2) / f;
            let right_in_ms = moved_right_source * 1_000 / f;
            assert_eq!(
                (
                    plan.timeline.base.clips[1].in_ms,
                    plan.timeline.base.clips[1].out_ms,
                    plan.timeline.base.clips[2].in_ms,
                    plan.timeline.base.clips[2].out_ms,
                ),
                (
                    1_000,
                    1_000 + rounded_cut - 2_000,
                    right_in_ms,
                    right_in_ms + 4_000 - rounded_cut
                )
            );
            assert_eq!(plan.timeline.duration_ms(), timeline.duration_ms());
            assert_same_non_geometry(&timeline, &plan.timeline);
            assert_eq!(timeline, untouched);
            plan.timeline.validate()?;

            let inverse =
                plan_native(&plan.timeline, ids[1], Operation::Roll, -delta, false)?.unwrap();
            assert_eq!(inverse.proof_ids, [ids[1], ids[2]]);
            assert_eq!(inverse.timeline, initial_native);
            assert_eq!(inverse.changes[0].before, plan.changes[0].after);
            assert_eq!(inverse.changes[1].after, plan.changes[1].before);
        }
    }
    Ok(())
}

#[test]
fn roll_has_no_extra_schema_and_remains_reversible_through_save_load() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (timeline, ids) = fixture(dir.path(), 120)?;
    let original = dir.path().join("legacy-source.kadrs");
    timeline.save(&original)?;
    let bytes = std::fs::read(&original)?;
    let legacy = Timeline::load(&original)?;
    let plan = plan_native(&legacy, ids[1], Operation::Roll, 1, false)?.unwrap();
    let destination = dir.path().join("native-roll.kadrs");
    plan.timeline.save(&destination)?;
    assert_eq!(std::fs::read(&original)?, bytes);
    let json: serde_json::Value = serde_json::from_slice(&std::fs::read(&destination)?)?;
    assert_eq!(json["version"], 18);
    let reopened = Timeline::load(&destination)?;
    assert_eq!(reopened, plan.timeline);
    let back = plan_native(&reopened, ids[1], Operation::Roll, -1, false)?.unwrap();
    assert_eq!(back.timeline, native(&legacy)?);
    Ok(())
}

#[test]
fn roll_rejects_gaps_ends_incompatible_legacy_and_insufficient_handles_without_mutating(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (timeline, ids) = fixture(dir.path(), 120)?;
    let original = timeline.clone();
    for delta in [-1, 0, 1] {
        assert!(plan(&timeline, ids[1], Operation::Roll, delta, false)
            .unwrap_err()
            .to_string()
            .contains("только на нативной"));
    }
    assert!(plan_native(&timeline, 0, Operation::Roll, 0, true)?.is_none());
    assert!(plan_native(&timeline, ids[3], Operation::Roll, 1, false).is_err());
    // The first clip's right neighbor has a half-second gap.
    assert!(plan_native(&timeline, ids[0], Operation::Roll, 1, false)
        .unwrap_err()
        .to_string()
        .contains("без зазора"));
    for delta in [i64::MIN, -120, 120, i64::MAX] {
        assert!(plan_native(&timeline, ids[1], Operation::Roll, delta, false).is_err());
    }
    for delta in [-119, 119] {
        let ok = plan_native(&timeline, ids[1], Operation::Roll, delta, false)?.unwrap();
        let spans = ok.timeline.native_v1.as_ref().unwrap().spans()?;
        assert_eq!(
            (spans[1].end - spans[1].start).min(spans[2].end - spans[2].start),
            1
        );
    }
    let mut missing_head = timeline.clone();
    missing_head.trim_video(2, 0, 1_000)?;
    let untouched = missing_head.clone();
    assert!(plan_native(&missing_head, ids[1], Operation::Roll, -1, false).is_err());
    assert_eq!(missing_head, untouched);

    let mut missing_tail = timeline.clone();
    missing_tail.trim_video(1, 3_000, 4_000)?;
    let untouched = missing_tail.clone();
    assert!(plan_native(&missing_tail, ids[1], Operation::Roll, 1, false).is_err());
    assert_eq!(missing_tail, untouched);

    let mut unsupported = timeline.clone();
    unsupported.base.fps = 25;
    assert!(plan_native(&unsupported, ids[1], Operation::Roll, 1, false).is_err());
    assert_eq!(timeline, original);
    Ok(())
}

#[test]
fn both_sides_of_roll_obey_detached_and_transition_guards() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (timeline, ids) = fixture(dir.path(), 60)?;
    for side in [ids[1], ids[2]] {
        let mut attached = timeline.clone();
        attached.detach_source_audio(side, 1, 1)?;
        let untouched = attached.clone();
        let err = plan_native(&attached, ids[1], Operation::Roll, 1, false).unwrap_err();
        assert!(format!("{err:#}").contains("detached source audio"));
        assert_eq!(attached, untouched);
    }
    let mut with_transition = timeline;
    with_transition.set_transition(ids[1], Some((TransitionKind::Dissolve, 250)))?;
    let untouched = with_transition.clone();
    let err = plan_native(&with_transition, ids[1], Operation::Roll, -1, false).unwrap_err();
    assert!(format!("{err:#}").contains("does not support transitions"));
    assert_eq!(with_transition, untouched);
    Ok(())
}

#[test]
fn edit_locks_and_sync_locks_protect_different_parts_of_a_roll() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (timeline, ids) = fixture(dir.path(), 60)?;
    let mut locked = timeline.clone();
    locked.set_edit_lock(Lane::V1, true)?;
    let untouched = locked.clone();
    // Caller-supplied v1_locked=false must not bypass a persisted lock.
    assert!(plan(&locked, ids[1], Operation::Slip, 3, false).is_err());
    assert!(plan_native(&locked, ids[1], Operation::Roll, 1, false).is_err());
    assert_eq!(locked, untouched);

    let mut locked_native = native(&timeline)?;
    locked_native.set_edit_lock(Lane::V1, true)?;
    let untouched = locked_native.clone();
    assert!(plan_native(&locked_native, ids[1], Operation::Roll, -1, false).is_err());
    assert_eq!(locked_native, untouched);

    // A1's [913,3337) ms straddles the 3 s seam. Edit Lock alone
    // protects the audio item, and this Roll leaves the audio untouched.
    let mut audio_locked = native(&timeline)?;
    audio_locked.set_edit_lock(Lane::Audio(0), true)?;
    let edit = plan_native(&audio_locked, ids[1], Operation::Roll, 1, false)?.unwrap();
    assert_eq!(edit.timeline.audio, audio_locked.audio);

    // Sync Lock also protects the picture mapping under A1. The very
    // same Roll must refuse despite no change to the overall duration.
    audio_locked.set_sync_lock(0, true)?;
    let untouched = audio_locked.clone();
    let err = plan_native(&audio_locked, ids[1], Operation::Roll, 1, false).unwrap_err();
    assert!(format!("{err:#}").contains("Защита синхронизации"));
    assert_eq!(audio_locked, untouched);

    // Move this test fixture's interval before the seam, then lock it.
    // The exact change now lies outside the protected range.
    let mut disjoint = native(&timeline)?;
    disjoint.audio[0].start_ms = 50;
    disjoint.set_edit_lock(Lane::Audio(0), true)?;
    disjoint.set_sync_lock(0, true)?;
    let untouched = disjoint.clone();
    let edit = plan_native(&disjoint, ids[1], Operation::Roll, 1, false)?.unwrap();
    assert_eq!(edit.timeline.audio, disjoint.audio);
    assert_eq!(edit.timeline.track_locks, disjoint.track_locks);
    assert_eq!(edit.timeline.duration_ms(), disjoint.duration_ms());
    assert_eq!(disjoint, untouched);
    Ok(())
}
