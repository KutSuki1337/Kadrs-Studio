use anyhow::Result;
use kadrs::caption_model::CaptionText;
use kadrs::grade::ColorGrade;
use kadrs::impact::{ImpactPreset, ImpactPulse};
use kadrs::model::Media;
use kadrs::precision_edit::{plan, Operation, PrecisionPlan, MAX_PRECISION_CHANGES};
use kadrs::retime::Retime;
use kadrs::rhythm::BeatMarker;
use kadrs::speed_curve::{SpeedCurve, SpeedKey};
use kadrs::temporal_brush::{BrushPoint, TemporalMode, TemporalStroke};
use kadrs::timeline::{AudioClip, Overlay, Timeline, Title, TransitionKind};
use std::fs;
use std::path::Path;

fn fixture(dir: &Path, fps: u32) -> Result<(Timeline, [u64; 4])> {
    let mut t = Timeline::default();
    t.base.fps = fps;
    let mut ids = [0; 4];
    for (i, id) in ids.iter_mut().enumerate() {
        *id = t.append_video(Media {
            path: dir.join(format!("src #{}.mp4", i + 1)),
            duration_ms: 5_001, // source total deliberately NOT on the editable grid
            has_audio: true,
        })?;
        t.trim_video(i, 1_000, 3_000)?;
    }
    t.set_gap_before(ids[0], 500)?;
    t.set_gap_before(ids[3], 250)?;
    t.set_color_grade(
        ids[1],
        ColorGrade {
            brightness: 0.1,
            ..ColorGrade::default()
        },
    )?;
    t.base.clips[1].volume = 0.63;
    t.validate()?;
    Ok((t, ids))
}

fn independent_tracks(t: &mut Timeline, dir: &Path) -> Result<()> {
    t.audio.push(AudioClip {
        id: t.fresh_id()?,
        path: dir.join("bed.wav"),
        source_duration_ms: 6_000,
        start_ms: 937,
        in_ms: 113,
        out_ms: 1_313,
        gain: 0.81,
        track: 0,
    });
    t.overlays.push(Overlay {
        id: t.fresh_id()?,
        media: Media {
            path: dir.join("overlay.mp4"),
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
    t.set_beat_markers(vec![BeatMarker {
        id: 1,
        sample: 12_345,
    }])?;
    t.set_impact_pulses(vec![ImpactPulse::from_preset(
        1,
        900 * 48,
        ImpactPreset::default(),
    )?])?;
    t.validate()?;
    Ok(())
}

fn in_frames(ms: [u64; 4], fps: u32) -> [u64; 4] {
    ms.map(|n| {
        assert_eq!(n * u64::from(fps) % 1_000, 0);
        n * u64::from(fps) / 1_000
    })
}
fn verify(
    before: &Timeline,
    ids: [u64; 4],
    result: &PrecisionPlan,
    frames: &[(usize, [u64; 4], [u64; 4])],
    probes: &[u64],
) {
    assert_eq!(result.proof_ids, probes);
    assert_eq!(result.changes.len(), frames.len());
    let fps = before.base.fps;
    for (row, &(index, was, now)) in result.changes.iter().zip(frames) {
        assert_eq!(row.id, ids[index]);
        assert_eq!(row.before, in_frames(was, fps));
        assert_eq!(row.after, in_frames(now, fps));
        let clip = &result.timeline.base.clips[index];
        assert_eq!([clip.in_ms, clip.out_ms], [now[2], now[3]]);
    }
    // Program timing changes solely as a result of trims; all metadata,
    // gaps, grades, user-owned lanes and absolute editorial keys are exact.
    let mut without_trim_changes = result.timeline.clone();
    for (clip, old) in without_trim_changes
        .base
        .clips
        .iter_mut()
        .zip(&before.base.clips)
    {
        clip.in_ms = old.in_ms;
        clip.out_ms = old.out_ms;
    }
    assert_eq!(without_trim_changes, *before);
}

#[test]
fn four_operations_have_exact_before_after_geometry_in_both_directions() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for fps in [24, 60, 120] {
        let (mut t, ids) = fixture(dir.path(), fps)?;
        independent_tracks(&mut t, dir.path())?;
        let original = t.clone();
        let office = [500, 2500, 1000, 3000];
        let target = [2500, 4500, 1000, 3000];
        let next = [4500, 6500, 1000, 3000];
        let last = [6750, 8750, 1000, 3000];
        let edit = (fps / 4) as i64; // exactly 250 ms on all three grids
        for (op, delta, rows) in [
            (
                Operation::RippleHead,
                edit,
                vec![
                    (1, target, [2500, 4250, 1250, 3000]),
                    (2, next, [4250, 6250, 1000, 3000]),
                    (3, last, [6500, 8500, 1000, 3000]),
                ],
            ),
            (
                Operation::RippleHead,
                -edit,
                vec![
                    (1, target, [2500, 4750, 750, 3000]),
                    (2, next, [4750, 6750, 1000, 3000]),
                    (3, last, [7000, 9000, 1000, 3000]),
                ],
            ),
            (
                Operation::RippleTail,
                edit,
                vec![
                    (1, target, [2500, 4750, 1000, 3250]),
                    (2, next, [4750, 6750, 1000, 3000]),
                    (3, last, [7000, 9000, 1000, 3000]),
                ],
            ),
            (
                Operation::RippleTail,
                -edit,
                vec![
                    (1, target, [2500, 4250, 1000, 2750]),
                    (2, next, [4250, 6250, 1000, 3000]),
                    (3, last, [6500, 8500, 1000, 3000]),
                ],
            ),
            (
                Operation::Slip,
                edit,
                vec![(1, target, [2500, 4500, 1250, 3250])],
            ),
            (
                Operation::Slip,
                -edit,
                vec![(1, target, [2500, 4500, 750, 2750])],
            ),
            (
                Operation::Slide,
                edit,
                vec![
                    (0, office, [500, 2750, 1000, 3250]),
                    (1, target, [2750, 4750, 1000, 3000]),
                    (2, next, [4750, 6500, 1250, 3000]),
                ],
            ),
            (
                Operation::Slide,
                -edit,
                vec![
                    (0, office, [500, 2250, 1000, 2750]),
                    (1, target, [2250, 4250, 1000, 3000]),
                    (2, next, [4250, 6500, 750, 3000]),
                ],
            ),
        ] {
            let frame_plan = plan(&t, ids[1], op, delta, false)?.unwrap();
            let proof = if op == Operation::Slide {
                vec![ids[1], ids[0], ids[2]]
            } else {
                vec![ids[1]]
            };
            verify(&t, ids, &frame_plan, &rows, &proof);
            assert_eq!(t, original);
        }
    }
    Ok(())
}

#[test]
fn exact_fractional_grid_steps_and_source_length_floor_are_never_rounded() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut t, ids) = fixture(dir.path(), 24)?;
    assert!(plan(&t, ids[1], Operation::RippleTail, 1, false)
        .unwrap_err()
        .to_string()
        .contains("шаг"));
    assert!(plan(&t, ids[1], Operation::Slip, i64::MIN, false).is_err());
    assert!(plan(&t, ids[1], Operation::Slip, i64::MAX, false).is_err());
    assert!(plan(&t, ids[1], Operation::Slide, 6, true)
        .unwrap_err()
        .to_string()
        .contains("Разблокируйте"));
    assert!(plan(&t, 0, Operation::Slip, 0, true)?.is_none());
    assert!(plan(&t, 999, Operation::Slip, 6, false).is_err());

    t.trim_video(1, 1000, 4750)?;
    let limit = plan(&t, ids[1], Operation::RippleTail, 6, false)?.unwrap();
    assert_eq!(limit.timeline.base.clips[1].out_ms, 5_000);
    assert_eq!(limit.changes[0].after[3], 120);
    assert!(plan(&t, ids[1], Operation::RippleTail, 9, false)
        .unwrap_err()
        .to_string()
        .contains("Недостаточно"));
    t.trim_video(1, 0, 2_000)?;
    assert!(plan(&t, ids[1], Operation::RippleHead, -3, false)
        .unwrap_err()
        .to_string()
        .contains("Недостаточно"));
    assert!(plan(&t, ids[1], Operation::RippleHead, 48, false).is_err());
    assert!(plan(&t, ids[1], Operation::RippleTail, -48, false).is_err());

    let (mut odd, ids) = fixture(dir.path(), 119)?;
    odd.set_gap_before(ids[0], 1_000)?;
    odd.set_gap_before(ids[3], 0)?;
    assert!(plan(&odd, ids[1], Operation::Slip, 1, false).is_err());
    let exact = plan(&odd, ids[1], Operation::Slip, 119, false)?.unwrap();
    assert_eq!(exact.changes[0].before, [357, 595, 119, 357]);
    assert_eq!(exact.changes[0].after, [357, 595, 238, 476]);
    Ok(())
}

#[test]
fn off_grid_sources_and_legacy_prefix_padding_are_distinct_guards() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut t, ids) = fixture(dir.path(), 24)?;
    t.trim_video(0, 1001, 3001)?; // the programme remains exactly aligned
    t.trim_video(2, 1001, 3001)?;
    let slip = plan(&t, ids[1], Operation::Slip, 6, false)?.unwrap();
    assert_eq!(slip.proof_ids, [ids[1]]);
    assert!(format!(
        "{:#}",
        plan(&t, ids[1], Operation::RippleHead, 6, false).unwrap_err()
    )
    .contains("Граница исходника V1"));
    assert!(format!(
        "{:#}",
        plan(&t, ids[1], Operation::Slide, 6, false).unwrap_err()
    )
    .contains("Граница исходника V1"));

    let mut legacy = Timeline::default();
    legacy.base.fps = 25;
    let tiny = legacy.append_video(Media {
        path: dir.path().join("tiny.mp4"),
        duration_ms: 1,
        has_audio: false,
    })?;
    let selected = legacy.append_video(Media {
        path: dir.path().join("good.mp4"),
        duration_ms: 3_000,
        has_audio: false,
    })?;
    legacy.trim_video(1, 1_000, 2_000)?;
    legacy.set_gap_before(selected, 39)?;
    assert_eq!(legacy.video_spans()[1].start_ms, 40);
    let error = format!(
        "{:#}",
        plan(&legacy, selected, Operation::Slip, 1, false).unwrap_err()
    );
    assert!(
        error.contains(&format!("Конец V1 №{tiny} (1 мс)")),
        "{error}"
    );
    Ok(())
}

#[test]
fn detached_ripple_anchor_slide_seams_effects_and_retimes_refuse_atomically() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut t, ids) = fixture(dir.path(), 24)?;
    assert!(plan(&t, ids[0], Operation::Slide, 6, false).is_err());
    assert!(plan(&t, ids[3], Operation::Slide, 6, false).is_err());
    t.set_gap_before(ids[1], 250)?;
    assert!(plan(&t, ids[1], Operation::Slide, 6, false)
        .unwrap_err()
        .to_string()
        .contains("стыка"));
    t.set_gap_before(ids[1], 0)?;
    t.set_transition(ids[0], Some((TransitionKind::Dissolve, 250)))?;
    assert!(plan(&t, ids[1], Operation::Slip, 6, false)
        .unwrap_err()
        .to_string()
        .contains("переход"));
    assert!(plan(&t, ids[1], Operation::Slide, 6, false).is_err());
    t.set_transition(ids[0], None)?;

    t.set_gap_before(ids[3], 0)?;
    t.set_transition(ids[2], Some((TransitionKind::Dissolve, 250)))?;
    let trial = plan(&t, ids[1], Operation::RippleTail, 6, false)?.unwrap();
    assert_eq!(trial.timeline.transitions, t.transitions);
    assert_eq!(trial.proof_ids, [ids[1]]);
    assert!(
        plan(&t, ids[1], Operation::Slide, 6, false).is_err(),
        "right donor touches an outer transition"
    );
    t.set_transition(ids[2], None)?;

    let lane = t.detach_source_audio(ids[2], 1, 0)?;
    let original = t.clone();
    for (op, delta) in [
        (Operation::RippleHead, 6),
        (Operation::RippleHead, -6),
        (Operation::RippleTail, 6),
        (Operation::RippleTail, -6),
        (Operation::Slide, 6),
    ] {
        assert!(plan(&t, ids[1], op, delta, false)
            .unwrap_err()
            .to_string()
            .contains("якорь"));
        assert_eq!(t, original);
    }
    assert!(plan(&t, ids[2], Operation::Slip, 6, false).is_err());
    assert!(plan(&t, ids[1], Operation::Slip, 6, false)?.is_some());
    t.restore_source_audio(lane)?;

    t.set_primary_retime(ids[1], Retime::Reverse { speed: 1.0 })?;
    assert!(plan(&t, ids[1], Operation::Slip, 6, false)
        .unwrap_err()
        .to_string()
        .contains("1×"));
    t.set_primary_retime(ids[1], Retime::default())?;
    t.set_speed_curve(
        ids[1],
        Some(SpeedCurve {
            keys: vec![SpeedKey {
                speed: 0.5,
                ..SpeedKey::default()
            }],
        }),
    )?;
    assert!(plan(&t, ids[1], Operation::Slip, 6, false)
        .unwrap_err()
        .to_string()
        .contains("1×"));
    t.set_speed_curve(ids[1], None)?;
    t.base.clips[1].blur_frames = 4;
    assert!(plan(&t, ids[1], Operation::RippleHead, 6, false)
        .unwrap_err()
        .to_string()
        .contains("Motion Trail"));
    t.base.clips[1].blur_frames = 0;
    t.set_temporal_strokes(
        ids[1],
        vec![TemporalStroke {
            id: 1,
            start_ms: 1_030,
            end_ms: 1_200,
            mode: TemporalMode::Freeze { anchor_ms: 1_100 },
            points: vec![BrushPoint { x: 0.5, y: 0.5 }],
            radius: 0.1,
            feather: 0.5,
            strength: 0.8,
        }],
    )?;
    assert!(plan(&t, ids[1], Operation::Slip, 6, false)
        .unwrap_err()
        .to_string()
        .contains("Temporal Brush"));
    // Slide doesn't rewrite the selected source trim or its effect, even
    // though its programme position moves. Only its donor ranges change.
    let trial = plan(&t, ids[1], Operation::Slide, 6, false)?.unwrap();
    assert_eq!(trial.timeline.temporal_strokes, t.temporal_strokes);
    Ok(())
}

#[test]
fn bounded_change_rows_and_saved_master_remain_independent() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut t = Timeline::default();
    t.base.fps = 24;
    let mut ids = Vec::new();
    for i in 0..=MAX_PRECISION_CHANGES {
        let id = t.append_video(Media {
            path: dir.path().join(format!("shot {i}.mp4")),
            duration_ms: 3_000,
            has_audio: false,
        })?;
        let ix = t.base.clips.len() - 1;
        t.trim_video(ix, 500, 1_500)?;
        ids.push(id);
    }
    assert!(plan(&t, ids[0], Operation::RippleTail, 3, false)
        .unwrap_err()
        .to_string()
        .contains("больше"));
    let trial = plan(&t, ids[1], Operation::RippleTail, 3, false)?.unwrap();
    assert_eq!(trial.changes.len(), MAX_PRECISION_CHANGES);
    assert_eq!(trial.proof_ids, [ids[1]]);
    let main = dir.path().join("Master.kadrs");
    t.save(&main)?;
    let bytes = fs::read(&main)?;
    let candidate = dir.path().join("preview.kadrs");
    trial.timeline.save(&candidate)?;
    assert_eq!(Timeline::load(&candidate)?, trial.timeline);
    assert_eq!(Timeline::load(&main)?, t);
    assert_eq!(fs::read(&main)?, bytes);
    Ok(())
}
