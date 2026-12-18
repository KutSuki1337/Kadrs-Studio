use anyhow::Result;
use kadrs::{
    caption_model::CaptionText,
    grade::ColorGrade,
    model::Media,
    motion_blur::MotionBlur,
    native_v1::{
        project_ms, supports_native_rate, NativeClip, NativeSpan, NativeV1, MAX_NATIVE_CLIPS,
        MAX_NATIVE_PREFIX_FRAMES,
    },
    retime::Retime,
    timeline::{AudioClip, Timeline, Title, TransitionKind},
};
use std::path::Path;

fn fixture(dir: &Path, fps: u32) -> Result<(Timeline, [u64; 3])> {
    let mut timeline = Timeline::default();
    timeline.base.fps = fps;
    let mut ids = [0; 3];
    for (i, id) in ids.iter_mut().enumerate() {
        *id = timeline.append_video(Media {
            path: dir.join(format!("unchanged source #{i}.mp4")),
            duration_ms: 5_001, // deliberately outside the exact legacy grid
            has_audio: true,
        })?;
        timeline.trim_video(i, 500, 1_500)?;
    }
    timeline.set_gap_before(ids[0], 500)?;
    timeline.set_gap_before(ids[2], 500)?;
    timeline.base.clips[1].volume = 0.37;
    timeline.set_color_grade(
        ids[1],
        ColorGrade {
            brightness: 0.15,
            ..ColorGrade::default()
        },
    )?;
    timeline.audio.push(AudioClip {
        id: timeline.fresh_id()?,
        path: dir.join("anchored.wav"),
        source_duration_ms: 2_000,
        in_ms: 113,
        out_ms: 375,
        start_ms: 39,
        gain: 0.9,
        track: 0,
    });
    timeline.titles.push(Title {
        id: timeline.fresh_id()?,
        text: "Независимый заголовок".into(),
        start_ms: 17,
        end_ms: 509,
        x: 0.1,
        y: 0.2,
        size: 0.07,
        color: [210, 149, 51],
    });
    timeline.add_caption(CaptionText {
        start_ms: 11,
        end_ms: 50,
        text: "Положение не меняется".into(),
    })?;
    timeline.validate()?;
    Ok((timeline, ids))
}

#[test]
fn exact_legacy_upgrade_keeps_source_identity_and_every_other_item() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for fps in [24, 30, 60, 120] {
        assert!(supports_native_rate(fps));
        let (timeline, ids) = fixture(dir.path(), fps)?;
        let native = NativeV1::from_legacy(&timeline)?;
        let f = u64::from(fps);
        assert_eq!(
            native.clips,
            vec![
                NativeClip {
                    id: ids[0],
                    gap: f / 2,
                    source_in: f / 2,
                    source_out: f * 3 / 2
                },
                NativeClip {
                    id: ids[1],
                    gap: 0,
                    source_in: f / 2,
                    source_out: f * 3 / 2
                },
                NativeClip {
                    id: ids[2],
                    gap: f / 2,
                    source_in: f / 2,
                    source_out: f * 3 / 2
                },
            ]
        );
        let spans = native.spans()?;
        assert_eq!((spans[0].start, spans[0].end), (f / 2, f * 3 / 2));
        assert_eq!((spans[1].start, spans[1].end), (f * 3 / 2, f * 5 / 2));
        assert_eq!((spans[2].start, spans[2].end), (3 * f, 4 * f));
        let mut upgraded = timeline.clone();
        native.apply_projection(&mut upgraded)?;
        assert_eq!(upgraded, timeline);
        upgraded.native_v1 = Some(native);
        upgraded.validate()?;
        assert!(NativeV1::from_legacy(&upgraded).is_err());
    }
    Ok(())
}

#[test]
fn one_frame_shadow_uses_absolute_programme_rounding_and_source_in_floor() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut timeline, ids) = fixture(dir.path(), 120)?;
    let native = NativeV1 {
        fps: 120,
        clips: vec![
            NativeClip {
                id: ids[0],
                gap: 1,
                source_in: 1,
                source_out: 2,
            },
            NativeClip {
                id: ids[1],
                gap: 1,
                source_in: 2,
                source_out: 4,
            },
            NativeClip {
                id: ids[2],
                gap: 0,
                source_in: 5,
                source_out: 6,
            },
        ],
    };
    assert_eq!(
        native.spans()?,
        vec![
            NativeSpan {
                id: ids[0],
                start: 1,
                end: 2,
                source_in: 1,
                source_out: 2
            },
            NativeSpan {
                id: ids[1],
                start: 3,
                end: 5,
                source_in: 2,
                source_out: 4
            },
            NativeSpan {
                id: ids[2],
                start: 5,
                end: 6,
                source_in: 5,
                source_out: 6
            },
        ]
    );
    let mut expected = timeline.clone();
    for (clip, (input, output)) in expected
        .base
        .clips
        .iter_mut()
        .zip([(8, 17), (16, 33), (41, 49)])
    {
        clip.in_ms = input;
        clip.out_ms = output;
    }
    expected.v1_gaps = [(ids[0], 8), (ids[1], 8)].into_iter().collect();
    native.apply_projection(&mut timeline)?;
    assert_eq!(
        timeline, expected,
        "only shadow trims and V1 gaps may change"
    );
    assert_eq!(
        timeline
            .video_spans()
            .iter()
            .map(|s| (s.start_ms, s.end_ms))
            .collect::<Vec<_>>(),
        [(8, 17), (25, 42), (42, 50)]
    );
    // Source out can differ from both programme-end and a independently
    // rounded source-out millisecond; true frame interval remains [5,6).
    assert_eq!(project_ms(120, 6)?, 50);
    assert_eq!(timeline.base.clips[2].out_ms, 49);
    native.validate_against(&timeline)?;
    timeline.native_v1 = Some(native);
    timeline.validate()?;
    Ok(())
}

#[test]
fn shadow_mismatches_and_invalid_projection_abort_without_mutating_the_timeline() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut timeline, ids) = fixture(dir.path(), 120)?;
    let native = NativeV1::from_legacy(&timeline)?;
    let changes: [fn(&mut NativeV1); 9] = [
        |n: &mut NativeV1| n.fps = 60,
        |n: &mut NativeV1| n.clips[0].id = 0,
        |n: &mut NativeV1| n.clips[0].id = n.clips[1].id,
        |n: &mut NativeV1| n.clips.swap(0, 1),
        |n: &mut NativeV1| n.clips.clear(),
        |n: &mut NativeV1| n.clips[0].gap = u64::MAX,
        |n: &mut NativeV1| {
            // An earlier change would visibly alter the shadow if a late
            // invalid source were checked only after starting the commit.
            n.clips[0].gap += 1;
            n.clips[2].source_out = 601;
        },
        |n: &mut NativeV1| n.clips[2].source_out = n.clips[2].source_in,
        |n: &mut NativeV1| n.clips[2].source_out = n.clips[2].source_in - 1,
    ];
    for change in changes {
        let old = timeline.clone();
        let mut altered = native.clone();
        change(&mut altered);
        assert!(
            altered.apply_projection(&mut timeline).is_err(),
            "{altered:?}"
        );
        assert_eq!(timeline, old);
    }
    // 5001 ms allows only floor(5001 * 120 / 1000) == 600 frames.
    let mut exact_end = native.clone();
    exact_end.clips[2].source_out = 600;
    exact_end.apply_projection(&mut timeline)?;
    assert_eq!(timeline.base.clips[2].out_ms, 5_000);
    exact_end.validate_against(&timeline)?;

    let projected = timeline.clone();
    timeline.base.clips[2].in_ms += 1;
    assert!(exact_end.validate_against(&timeline).is_err());
    timeline = projected.clone();
    timeline.v1_gaps.insert(ids[0], 501);
    assert!(exact_end.validate_against(&timeline).is_err());
    timeline = projected.clone();
    timeline.v1_gaps.insert(9999, 0);
    assert!(exact_end.validate_against(&timeline).is_err());
    timeline = projected;
    timeline.v1_gaps.insert(ids[1], 0);
    exact_end.validate_against(&timeline)?;
    Ok(())
}

#[test]
fn upgrade_rejects_off_grid_legacy_and_requires_the_ordinary_v1_scope() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (timeline, ids) = fixture(dir.path(), 120)?;
    let mut altered = timeline.clone();
    altered.base.clips[1].in_ms += 1;
    altered.base.clips[1].out_ms += 1;
    assert!(
        NativeV1::from_legacy(&altered).is_err(),
        "aligned duration cannot hide off-grid source edges"
    );
    altered = timeline.clone();
    altered.set_gap_before(ids[0], 501)?;
    assert!(NativeV1::from_legacy(&altered).is_err());
    altered = timeline.clone();
    altered.base.fps = 25;
    assert!(NativeV1::from_legacy(&altered).is_err());

    let native = NativeV1::from_legacy(&timeline)?;
    altered = timeline.clone();
    altered.set_transition(ids[0], Some((TransitionKind::Dissolve, 250)))?;
    assert!(NativeV1::from_legacy(&altered).is_err());
    assert!(native.validate_against(&altered).is_err());
    altered = timeline.clone();
    altered.base.clips[1].blur_frames = 4;
    assert!(native.apply_projection(&mut altered).is_err());
    altered = timeline.clone();
    altered.set_motion_blur(
        ids[1],
        Some(MotionBlur {
            amount: 25,
            ..MotionBlur::default()
        }),
    )?;
    assert!(NativeV1::from_legacy(&altered).is_err());
    altered = timeline.clone();
    altered.set_primary_retime(ids[1], Retime::Reverse { speed: 1.0 })?;
    assert!(NativeV1::from_legacy(&altered).is_err());
    altered = timeline;
    altered.detach_source_audio(ids[0], 1, 1)?;
    assert!(NativeV1::from_legacy(&altered).is_err());
    Ok(())
}

#[test]
fn clock_and_persisted_sequence_are_checked_without_unbounded_allocations() -> Result<()> {
    for (fps, first) in [(24, 42), (30, 33), (60, 17), (120, 8)] {
        assert_eq!(project_ms(fps, 1)?, first);
        for frame in 0..=999 {
            let reference_numerator = i128::from(frame) * 1_000;
            let stored_numerator = i128::from(project_ms(fps, frame)?) * i128::from(fps);
            assert!((stored_numerator - reference_numerator).abs() * 2 <= i128::from(fps));
        }
    }
    for fps in [0, 25, 50, 59, 240] {
        assert!(!supports_native_rate(fps));
        assert!(project_ms(fps, 1).is_err());
    }
    assert!(project_ms(120, u64::MAX).is_err());

    let new = |count| NativeV1 {
        fps: 120,
        clips: (1..=count)
            .map(|id| NativeClip {
                id,
                gap: 0,
                source_in: id,
                source_out: id + 1,
            })
            .collect(),
    };
    let allowed = new(MAX_NATIVE_CLIPS as u64);
    assert_eq!(
        serde_json::from_slice::<NativeV1>(&serde_json::to_vec(&allowed)?)?,
        allowed
    );
    assert_eq!(allowed.spans()?.len(), MAX_NATIVE_CLIPS);
    let oversize = new(MAX_NATIVE_CLIPS as u64 + 1);
    assert!(serde_json::from_slice::<NativeV1>(&serde_json::to_vec(&oversize)?).is_err());
    assert!(oversize.spans().is_err());
    assert!(new(0).spans().is_err());
    assert!(serde_json::from_str::<NativeV1>(r#"{"fps":120,"clips":[],"unknown":true}"#).is_err());
    for corrupt in [
        r#"{"fps":120,"clips":[{"id":1,"id":2,"gap":0,"source_in":1,"source_out":2}]}"#,
        r#"{"fps":120,"clips":[{"id":1,"gap":0,"source_in":1,"source_out":2,"unknown":true}]}"#,
        r#"{"fps":120,"clips":[{"id":1,"gap":-1,"source_in":1,"source_out":2}]}"#,
    ] {
        assert!(serde_json::from_str::<NativeV1>(corrupt).is_err());
    }
    Ok(())
}

#[test]
fn the_decode_budget_counts_discarded_native_prefixes_not_only_retained_frames() -> Result<()> {
    let half = MAX_NATIVE_PREFIX_FRAMES / 2;
    let mut native = NativeV1 {
        fps: 120,
        clips: (1..=2)
            .map(|id| NativeClip {
                id,
                gap: 0,
                source_in: half - 1,
                source_out: half,
            })
            .collect(),
    };
    assert_eq!(native.spans()?.last().unwrap().end, 2);
    native.clips[1].source_in += 1;
    native.clips[1].source_out += 1;
    assert!(native
        .spans()
        .unwrap_err()
        .to_string()
        .contains("prefix frames"));
    Ok(())
}
