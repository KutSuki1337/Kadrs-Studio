use anyhow::Result;
use kadrs::branches::BranchStore;
use kadrs::caption_model::CaptionText;
use kadrs::grade::ColorGrade;
use kadrs::model::Media;
use kadrs::native_v1::{project_ms, NativeV1};
use kadrs::precision_edit::{plan, plan_native, Operation};
use kadrs::recovery::RecoveryStore;
use kadrs::retime::Retime;
use kadrs::rhythm::BeatMarker;
use kadrs::scene3d_motion::SceneCameraKey;
use kadrs::timeline::{AudioClip, Overlay, Timeline, Title, Transition, TransitionKind};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

fn fixture(dir: &Path, fps: u32) -> Result<(Timeline, [u64; 4])> {
    let mut t = Timeline::default();
    t.base.fps = fps;
    let mut ids = [0; 4];
    for (index, id) in ids.iter_mut().enumerate() {
        let path = dir.join(format!("Native #{index}.mp4"));
        fs::write(&path, format!("model fixture {index}"))?;
        *id = t.append_video(Media {
            path,
            duration_ms: 6_000,
            has_audio: true,
        })?;
        t.trim_video(index, 1_000, 3_000)?;
    }
    t.set_gap_before(ids[0], 500)?;
    t.set_gap_before(ids[3], 500)?;
    t.base.clips[1].volume = 0.61;
    t.set_color_grade(
        ids[1],
        ColorGrade {
            brightness: 0.1,
            ..ColorGrade::default()
        },
    )?;
    Ok((t, ids))
}

fn absolute_items(t: &mut Timeline, dir: &Path) -> Result<()> {
    let path = dir.join("Ритм.wav");
    fs::write(&path, b"model audio fixture")?;
    t.audio.push(AudioClip {
        id: t.fresh_id()?,
        path,
        source_duration_ms: 6_000,
        start_ms: 937,
        in_ms: 113,
        out_ms: 1_313,
        gain: 0.81,
        track: 0,
    });
    let path = dir.join("V2.mp4");
    fs::write(&path, b"model overlay fixture")?;
    t.overlays.push(Overlay {
        id: t.fresh_id()?,
        media: Media {
            path,
            duration_ms: 4_000,
            has_audio: false,
        },
        start_ms: 481,
        in_ms: 403,
        out_ms: 941,
        x: 0.2,
        y: 0.3,
        width: 0.5,
        opacity: 0.7,
    });
    t.titles.push(Title {
        id: t.fresh_id()?,
        start_ms: 1_002,
        end_ms: 6_704,
        text: "До и после".into(),
        x: 0.16,
        y: 0.2,
        size: 0.05,
        color: [220, 140, 200],
    });
    t.add_caption(CaptionText {
        start_ms: 33,
        end_ms: 819,
        text: "Независимые субтитры".into(),
    })?;
    let scene = t.new_scene_3d("S1 без сдвига".into())?;
    t.add_scene_clip(scene, 990, 70, 570)?;
    let mut document = t.scenes3d[&scene].clone();
    document.animation.camera.push(SceneCameraKey {
        ms: 0,
        value: document.camera,
    });
    t.update_scene_3d(scene, document)?; // pre-existing v17 schema
    t.set_beat_markers(vec![BeatMarker {
        id: 1,
        sample: 12_345,
    }])?;
    t.validate()?;
    Ok(())
}

fn in_frames(ms: [u64; 4], fps: u32) -> [u64; 4] {
    ms.map(|n| {
        assert_eq!(n * u64::from(fps) % 1_000, 0);
        n * u64::from(fps) / 1_000
    })
}

#[test]
fn signed_one_frame_operations_keep_canonical_whole_frame_geometry_at_every_native_rate(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    for fps in [24, 30, 60, 120] {
        let (mut t, ids) = fixture(dir.path(), fps)?;
        absolute_items(&mut t, dir.path())?;
        let original = t.clone();
        let rows = [
            [500, 2500, 1000, 3000],
            [2500, 4500, 1000, 3000],
            [4500, 6500, 1000, 3000],
            [7000, 9000, 1000, 3000],
        ];
        for (op, delta, edits) in [
            (
                Operation::RippleHead,
                1,
                vec![(1, [0, -1, 1, 0]), (2, [-1, -1, 0, 0]), (3, [-1, -1, 0, 0])],
            ),
            (
                Operation::RippleHead,
                -1,
                vec![(1, [0, 1, -1, 0]), (2, [1, 1, 0, 0]), (3, [1, 1, 0, 0])],
            ),
            (
                Operation::RippleTail,
                1,
                vec![(1, [0, 1, 0, 1]), (2, [1, 1, 0, 0]), (3, [1, 1, 0, 0])],
            ),
            (
                Operation::RippleTail,
                -1,
                vec![
                    (1, [0, -1, 0, -1]),
                    (2, [-1, -1, 0, 0]),
                    (3, [-1, -1, 0, 0]),
                ],
            ),
            (Operation::Slip, 1, vec![(1, [0, 0, 1, 1])]),
            (Operation::Slip, -1, vec![(1, [0, 0, -1, -1])]),
            (
                Operation::Slide,
                1,
                vec![(0, [0, 1, 0, 1]), (1, [1, 1, 0, 0]), (2, [1, 0, 1, 0])],
            ),
            (
                Operation::Slide,
                -1,
                vec![
                    (0, [0, -1, 0, -1]),
                    (1, [-1, -1, 0, 0]),
                    (2, [-1, 0, -1, 0]),
                ],
            ),
        ] {
            let plan = plan_native(&t, ids[1], op, delta, false)?.unwrap();
            assert_eq!(plan.proof_ids, [ids[1], ids[0], ids[2], ids[3]]);
            assert_eq!(plan.changes.len(), edits.len());
            let mut expected = rows.map(|row| in_frames(row, fps));
            for (change, (index, offset)) in plan.changes.iter().zip(&edits) {
                let (index, offset) = (*index, *offset);
                let before = expected[index];
                let after =
                    std::array::from_fn(|i| before[i].checked_add_signed(offset[i]).unwrap());
                assert_eq!(change.id, ids[index]);
                assert_eq!(change.before, before);
                assert_eq!(change.after, after);
                expected[index] = after;
            }
            let native = plan.timeline.native_v1.as_ref().unwrap();
            assert_eq!(native.fps, fps);
            assert_eq!(
                native.clips.iter().map(|clip| clip.gap).collect::<Vec<_>>(),
                [u64::from(fps) / 2, 0, 0, u64::from(fps) / 2]
            );
            let rows_from_store: Vec<_> = native
                .spans()?
                .iter()
                .map(|span| [span.start, span.end, span.source_in, span.source_out])
                .collect();
            assert_eq!(rows_from_store, expected);
            for (shadow, vs) in plan.timeline.video_spans().iter().zip(&rows_from_store) {
                assert_eq!(shadow.start_ms, project_ms(fps, vs[0])?);
                assert_eq!(shadow.end_ms, project_ms(fps, vs[1])?);
            }
            assert_eq!(
                plan.timeline.duration_ms(),
                project_ms(fps, expected[3][1])?
            );
            let mut untouched = plan.timeline.clone();
            untouched.native_v1 = None;
            untouched.base = t.base.clone();
            untouched.v1_gaps = t.v1_gaps.clone();
            assert_eq!(untouched, t);
            assert_eq!(t, original);
        }
    }
    Ok(())
}

#[test]
fn repeated_forward_reverse_cycles_never_accumulate_shadow_or_native_drift() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for fps in [24, 30, 60, 120] {
        let (t, ids) = fixture(dir.path(), fps)?;
        let native = plan_native(&t, ids[1], Operation::Slip, 1, false)?
            .unwrap()
            .timeline;
        let native = plan_native(&native, ids[1], Operation::Slip, -1, false)?
            .unwrap()
            .timeline;
        assert_eq!(
            native.native_v1.as_ref().unwrap(),
            &NativeV1::from_legacy(&t)?
        );
        assert!(plan(&native, ids[1], Operation::Slip, 3, false).is_err());
        assert!(plan_native(&native, ids[1], Operation::Slip, 0, true)?.is_none());
        let mut current = native.clone();
        for _ in 0..15 {
            for op in [
                Operation::RippleHead,
                Operation::RippleTail,
                Operation::Slip,
                Operation::Slide,
            ] {
                let plus = plan_native(&current, ids[1], op, 1, false)?.unwrap();
                assert_eq!(
                    plus.proof_ids,
                    match op {
                        Operation::RippleHead | Operation::RippleTail =>
                            vec![ids[1], ids[2], ids[3]],
                        Operation::Slip => vec![ids[1]],
                        Operation::Slide => vec![ids[1], ids[0], ids[2]],
                        Operation::Roll =>
                            unreachable!("fixture enumerates only existing v18 commands"),
                    }
                );
                current = plan_native(&plus.timeline, ids[1], op, -1, false)?
                    .unwrap()
                    .timeline;
                assert_eq!(current, native);
            }
        }
    }
    Ok(())
}

#[test]
fn legacy_project_bytes_stay_v17_until_choice_while_v18_branches_recover_exact_frames() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let (mut t, ids) = fixture(dir.path(), 60)?;
    absolute_items(&mut t, dir.path())?;
    let main = dir.path().join("Master.kadrs");
    t.save(&main)?;
    let old_bytes = fs::read(&main)?;
    let old: Value = serde_json::from_slice(&old_bytes)?;
    assert_eq!(old["version"], 17);
    assert!(old["timeline"].get("native_v1").is_none());
    let opened = Timeline::load(&main)?;
    assert_eq!(opened, t);
    opened.save(&main)?;
    let new_bytes = fs::read(&main)?;
    assert_eq!(old_bytes, new_bytes);
    let incompatible_one_frame = plan(&opened, ids[1], Operation::Slide, 1, false);
    assert!(incompatible_one_frame.is_err());
    let v25 = plan(&opened, ids[1], Operation::Slide, 3, false)?.unwrap();
    assert!(v25.timeline.native_v1.is_none());
    let native = plan_native(&opened, ids[1], Operation::Slide, 1, false)?
        .unwrap()
        .timeline;
    assert_eq!(fs::read(&main)?, old_bytes);
    let store = BranchStore::for_project(&main)?;
    let rev = store.snapshot("Кадр 60p", &native)?;
    assert_eq!(store.load(rev.id)?.1, native);
    let recovery = RecoveryStore::for_project(&main)?;
    recovery.snapshot(&native)?;
    assert_eq!(recovery.load()?.unwrap(), native);
    assert_eq!(fs::read(&main)?, old_bytes);

    let project = dir.path().join("edited.kadrs");
    native.save(&project)?;
    let v18: Value = serde_json::from_slice(&fs::read(&project)?)?;
    assert_eq!(v18["version"], 18);
    assert_eq!(v18["timeline"]["native_v1"]["fps"], 60);
    assert_eq!(v18["timeline"]["native_v1"]["clips"][0]["source_out"], 181);
    assert_eq!(Timeline::load(&project)?, native);
    let mut disguised = v18.clone();
    disguised["version"] = json!(17);
    fs::write(&project, serde_json::to_vec(&disguised)?)?;
    assert!(format!("{:#}", Timeline::load(&project).unwrap_err())
        .contains("Native V1 frames are not supported"));
    let mut missing = v18.clone();
    missing["timeline"]
        .as_object_mut()
        .unwrap()
        .remove("native_v1");
    fs::write(&project, serde_json::to_vec(&missing)?)?;
    assert!(format!("{:#}", Timeline::load(&project).unwrap_err()).contains("requires native V1"));
    let mut legacy = json!({"version":1,"project":t.base});
    legacy["project"]["native_v1"] = v18["timeline"]["native_v1"].clone();
    fs::write(&project, serde_json::to_vec(&legacy)?)?;
    assert!(format!("{:#}", Timeline::load(&project).unwrap_err()).contains("timeline version 1"));
    Ok(())
}

#[test]
fn legacy_v1_mutators_and_raw_shadow_corruption_do_not_repair_or_discard_native() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (t, ids) = fixture(dir.path(), 24)?;
    let native = plan_native(&t, ids[1], Operation::RippleTail, 1, false)?
        .unwrap()
        .timeline;
    let mut changed = native.clone();
    let selected = ids[1];
    let edits: [fn(&mut Timeline, u64) -> Result<()>; 13] = [
        |t, _| t.trim_video(1, 1000, 2_000),
        |t, _| t.split_video(1, 1_500).map(|_| ()),
        |t, _| t.remove_video(1),
        |t, _| t.reorder_video(1, 2),
        |t, id| t.move_primary(id, 3_000),
        |t, id| t.set_gap_before(id, 42),
        |t, id| t.set_primary_retime(id, Retime::Forward { speed: 0.5 }),
        |t, id| t.set_speed_curve(id, None),
        |t, id| t.set_transition(id, Some((TransitionKind::Dissolve, 250))),
        |t, id| t.detach_source_audio(id, 1, 0).map(|_| ()),
        |t, id| t.set_temporal_strokes(id, Vec::new()),
        |t, id| t.set_motion_blur(id, None),
        |t, _| {
            let media = t.base.clips[0].media.clone();
            t.append_video(media).map(|_| ())
        },
    ];
    for edit in edits {
        assert!(edit(&mut changed, selected).is_err());
        assert_eq!(changed, native);
    }
    assert_eq!(native.max_transition_ms(selected), None);
    let raw_mutations: [fn(&mut Timeline); 7] = [
        |t| t.base.clips[1].in_ms += 1,
        |t| t.base.clips[1].out_ms += 1,
        |t| t.base.fps = 30,
        |t| t.v1_gaps.clear(),
        |t| t.native_v1.as_mut().unwrap().clips.swap(0, 1),
        |t| t.base.clips[1].blur_frames = 4,
        |t| {
            t.transitions.push(Transition {
                after_id: t.base.clips[1].id,
                kind: TransitionKind::Dissolve,
                duration_ms: 250,
            })
        },
    ];
    for mutate in raw_mutations {
        let mut bad = native.clone();
        mutate(&mut bad);
        let before = bad.clone();
        bad.repair_tracks_fx();
        bad.repair_transitions();
        assert_eq!(bad, before);
        assert!(bad.validate().is_err());
    }
    changed.set_color_grade(selected, ColorGrade::default())?;
    changed.base.clips[1].volume = 0.4;
    changed.validate()?;
    Ok(())
}

#[test]
fn first_conversion_rejects_bad_inputs_and_frame_handles_without_implicit_candidate() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let (mut t, ids) = fixture(dir.path(), 24)?;
    let snapshot = t.clone();
    assert!(plan_native(&t, ids[1], Operation::Slip, 1, true).is_err());
    assert!(plan_native(&t, 0, Operation::Slip, 0, true)?.is_none());
    assert!(plan_native(&t, ids[1], Operation::Slip, i64::MIN, false).is_err());
    assert!(plan_native(&t, ids[1], Operation::Slip, i64::MAX, false).is_err());
    assert_eq!(t, snapshot);
    t.trim_video(1, 0, 2_000)?;
    assert!(plan_native(&t, ids[1], Operation::Slip, -1, false).is_err());
    t.trim_video(1, 1000, 6_000)?;
    assert!(plan_native(&t, ids[1], Operation::RippleTail, 1, false).is_err());
    t.trim_video(1, 1000, 3_000)?;
    t.set_gap_before(ids[2], 500)?;
    assert!(plan_native(&t, ids[1], Operation::Slide, 1, false).is_err());
    t.set_gap_before(ids[2], 0)?;

    let detached = t.detach_source_audio(ids[0], 1, 0)?;
    assert!(plan_native(&t, ids[1], Operation::Slip, 1, false).is_err());
    t.restore_source_audio(detached)?;
    t.base.clips[0].blur_frames = 4;
    assert!(plan_native(&t, ids[1], Operation::Slip, 1, false).is_err());
    t.base.clips[0].blur_frames = 0;
    t.trim_video(0, 1001, 3001)?;
    assert!(plan_native(&t, ids[1], Operation::Slip, 1, false).is_err());
    t.trim_video(0, 1000, 3000)?;
    t.base.fps = 25;
    t.set_gap_before(ids[0], 0)?;
    t.set_gap_before(ids[3], 0)?;
    assert!(plan_native(&t, ids[1], Operation::Slip, 1, false).is_err());
    assert!(plan(&t, ids[1], Operation::Slip, 1, false)?.is_some());

    let mut large = Timeline::default();
    large.base.fps = 24;
    let media = t.base.clips[0].media.clone();
    for _ in 0..9 {
        large.append_video(media.clone())?;
    }
    assert!(plan_native(
        &large,
        large.base.clips[0].id,
        Operation::RippleTail,
        -1,
        false
    )
    .is_err());
    Ok(())
}
