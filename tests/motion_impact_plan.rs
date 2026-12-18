use anyhow::Result;
use kadrs::{
    effects::{Keyframe, VisualFx},
    impact::{ImpactPreset, ImpactPulse, MAX_IMPACT_PULSES},
    impact_v2::{
        plan_impact_from_motion, ImpactChroma, ImpactChromaDirection, ImpactMotionDraft,
        ImpactMotionRequest, ImpactPresetFx,
    },
    model::Media,
    motion_dna::{
        MotionBinding, MotionProfile, MotionQuality, MotionSample, MotionSimilarity,
        SimilaritySample,
    },
    native_v1::NativeV1,
    rhythm::BeatMarker,
    timeline::{Overlay, Timeline, TrackKind},
    track_locks::Lane,
};
use serde_json::Value;
use std::{collections::BTreeMap, fs, path::Path};

const START: u64 = 137;
const IN: u64 = 901;
const OUT: u64 = 1904;

fn curve() -> MotionBinding {
    let rows = [
        0, 83, 167, 250, 333, 417, 500, 583, 667, 750, 833, 917, 1000,
    ];
    let samples = rows
        .into_iter()
        .enumerate()
        .map(|(i, at_ms)| {
            // Two changes in velocity of different salience; most of the
            // trajectory has nonzero velocity but negligible acceleration.
            let seconds = f64::from(at_ms) / 1_000.0;
            let a = (seconds - 0.333).max(0.0);
            let b = (seconds - 0.750).max(0.0);
            MotionSample {
                at_ms,
                x: (0.18 * a + 0.5 * b) as f32,
                y: (-0.11 * a + 0.07 * b) as f32,
                quality: if i == 0 {
                    MotionQuality::Anchor
                } else {
                    MotionQuality::Measured
                },
                confidence: if i == 0 {
                    1.0
                } else if i == 2 || i == 7 {
                    0.72
                } else {
                    0.93
                },
            }
        })
        .collect();
    MotionBinding {
        profile: MotionProfile {
            samples,
            similarity: Some(MotionSimilarity {
                source_clock: None,
                samples: vec![
                    SimilaritySample {
                        log2_zoom: 0.0,
                        roll_deg: 0.0
                    };
                    rows.len()
                ],
                translation_enabled: true,
                zoom_enabled: false,
                roll_enabled: false,
            }),
        },
        strength: 1.0,
    }
}

fn fixture(root: &Path, fps: u32) -> Result<Timeline> {
    let mut t = Timeline::default();
    t.base.fps = fps;
    let source = |name: &str| Media {
        path: root.join(name),
        duration_ms: 4_000,
        has_audio: false,
    };
    t.append_video(source("existing video.mp4"))?;
    t.trim_video(0, 1000, 3000)?;
    t.overlays.push(Overlay {
        id: 2,
        media: source("editable overlay.mp4"),
        in_ms: IN,
        out_ms: OUT,
        start_ms: START,
        x: 0.31,
        y: 0.24,
        width: 0.5,
        opacity: 0.73,
    });
    t.set_motion_binding(2, Some(curve()))?;
    // Neither marker coincides with the chosen motion peaks.
    t.set_beat_markers(vec![
        BeatMarker {
            id: 1,
            sample: 7_337,
        },
        BeatMarker {
            id: 2,
            sample: 70_809,
        },
    ])?;
    Ok(t)
}

fn requested() -> ImpactMotionRequest {
    ImpactMotionRequest {
        overlay_id: 2,
        min_acceleration: 1.0,
        min_separation_samples: 14_400,
        preset: ImpactPresetFx {
            shape: ImpactPreset {
                attack_samples: 900,
                hold_samples: 321,
                decay_samples: 2269,
                intensity: 0.8,
                flash: 0.44,
                duck: 0.21,
            },
            chroma: Some(ImpactChroma {
                amount: 4,
                direction: ImpactChromaDirection::Left,
                offset_samples: -801,
            }),
        },
    }
}

fn existing(id: u64, peak_sample: u64) -> ImpactPulse {
    ImpactPulse {
        id,
        peak_sample,
        attack_samples: 100,
        hold_samples: 100,
        decay_samples: 600,
        intensity: 0.8,
        flash: 0.25,
        duck: 0.0,
    }
}

fn assert_unchanged_except_impact(before: &Timeline, after: &Timeline) {
    let mut reset = after.clone();
    reset
        .set_impact_state(before.impact_pulses.clone(), before.impact_chroma.clone())
        .unwrap();
    assert_eq!(reset, *before);
}

#[test]
fn exact_programme_peaks_at_24_60_120_ignore_nonzero_source_trim_and_keep_native_and_rhythm(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    // Exact independently calculated sample origins and 333/1000, 3/4
    // phase distances between the first/last displayed overlay frames.
    for (fps, samples) in [
        (24, [21_318, 40_500]),
        (60, [22_118, 41_800]),
        (120, [22_384, 42_400]),
    ] {
        let mut t = fixture(dir.path(), fps)?;
        t.native_v1 = Some(NativeV1::from_legacy(&t)?);
        // ID 3 is the next ordinary item ID, but already occupied in the
        // independent Impact namespace. Window is outside the overlay.
        t.set_impact_pulses(vec![existing(3, 84_371)])?;
        assert_eq!(t.fresh_id()?, 3);
        let before = t.clone();
        let draft = plan_impact_from_motion(&t, requested())?;
        assert_eq!(
            draft
                .picked_peaks
                .iter()
                .map(|p| p.sample)
                .collect::<Vec<_>>(),
            samples
        );
        assert_eq!(
            draft
                .picked_peaks
                .iter()
                .map(|p| p.source_at_ms)
                .collect::<Vec<_>>(),
            [333, 750]
        );
        assert_eq!(
            draft
                .picked_peaks
                .iter()
                .map(|p| p.min_confidence)
                .collect::<Vec<_>>(),
            [0.72, 0.72]
        );
        assert_eq!(draft.insufficient_windows, 1); // only the window crossing the anchor
        assert_eq!(draft.skipped_edges, 0);
        let preview = draft.preview_timeline(&t)?;
        assert_eq!(t, before);
        assert_unchanged_except_impact(&before, &preview);
        assert_eq!(
            preview
                .impact_pulses
                .iter()
                .map(|p| p.id)
                .collect::<Vec<_>>(),
            [4, 5, 3]
        );
        assert_eq!(
            preview.impact_chroma.keys().copied().collect::<Vec<_>>(),
            [4, 5]
        );
        assert_eq!(draft.apply(&mut t)?, 2);
        assert_eq!(t, preview);
        assert!(draft.apply(&mut t).is_err());

        let path = dir.path().join(format!("native-{fps}.kadrs"));
        t.save(&path)?;
        let json: Value = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(json["version"], 26); // The same V2 Motion DNA schema.
        assert_eq!(Timeline::load(&path)?, t);
        assert!(json["timeline"].get("motion_impact").is_none()); // ordinary editable Impact only
    }
    Ok(())
}

#[test]
fn stale_history_and_all_public_review_details_are_sealed_without_mutation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let t = fixture(dir.path(), 60)?;
    let draft = plan_impact_from_motion(&t, requested())?;
    let corruptions: [fn(&mut ImpactMotionDraft); 7] = [
        |d| d.picked_peaks[0].sample += 1,
        |d| d.picked_peaks[0].acceleration += 0.01,
        |d| d.picked_peaks[0].min_confidence = 0.4,
        |d| d.picked_peaks[0].source_at_ms += 1,
        |d| d.picked_peaks.swap(0, 1),
        |d| d.insufficient_windows += 1,
        |d| d.skipped_edges += 1,
    ];
    for corrupt in corruptions {
        let mut tampered = draft.clone();
        corrupt(&mut tampered);
        let mut live = t.clone();
        assert!(tampered.preview_timeline(&live).is_err());
        assert!(tampered.apply(&mut live).is_err());
        assert_eq!(live, t);
    }
    let mut stale = t.clone();
    stale.beat_markers[1].sample += 1; // unrelated to motion, but new active revision
    let before = stale.clone();
    assert!(format!("{:#}", draft.apply(&mut stale).unwrap_err()).contains("stale"));
    assert_eq!(stale, before);
    let mut hidden = t.clone();
    hidden.set_track_enabled(TrackKind::Video, 0, false)?;
    assert!(draft.apply(&mut hidden).is_err());
    assert!(hidden.impact_pulses.is_empty());
    Ok(())
}

#[test]
fn rejects_false_visibility_locked_wrong_target_untrusted_and_unsupported_clock() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let base = fixture(dir.path(), 60)?;
    let request = requested();
    for id in [0, 1, 200] {
        assert!(plan_impact_from_motion(
            &base,
            ImpactMotionRequest {
                overlay_id: id,
                ..request
            }
        )
        .is_err());
    }
    for (min, separation) in [
        (f64::NAN, 14_400),
        (0.099, 14_400),
        (30.01, 14_400),
        (1.0, 4799),
        (1.0, 48001),
    ] {
        assert!(plan_impact_from_motion(
            &base,
            ImpactMotionRequest {
                min_acceleration: min,
                min_separation_samples: separation,
                ..request
            }
        )
        .is_err());
    }

    let mut t = base.clone();
    t.set_edit_lock(Lane::Video(0), true)?;
    assert!(
        format!("{:#}", plan_impact_from_motion(&t, request).unwrap_err()).contains("unlocked")
    );
    let mut t = base.clone();
    t.set_track_enabled(TrackKind::Video, 0, false)?;
    assert!(
        format!("{:#}", plan_impact_from_motion(&t, request).unwrap_err())
            .contains("visible V2+ track")
    );
    let mut t = base.clone();
    t.overlays[0].opacity = 0.0;
    assert!(
        format!("{:#}", plan_impact_from_motion(&t, request).unwrap_err()).contains("zero opacity")
    );
    // Animated opacity overrides the static field even when the latter is positive.
    let mut t = base.clone();
    t.visual_fx.insert(
        2,
        VisualFx {
            keys: vec![Keyframe {
                at_ms: 0,
                x: 0.2,
                y: 0.2,
                opacity: 0.0,
                ease: Default::default(),
            }],
            mask: None,
        },
    );
    assert!(
        format!("{:#}", plan_impact_from_motion(&t, request).unwrap_err()).contains("zero opacity")
    );
    t.visual_fx.get_mut(&2).unwrap().keys[0].opacity = 0.4;
    t.overlays[0].opacity = 0.0;
    assert!(plan_impact_from_motion(&t, request).is_ok());
    let mut t = base.clone();
    t.base.fps = 25;
    assert!(
        format!("{:#}", plan_impact_from_motion(&t, request).unwrap_err())
            .contains("project FPS 24, 30, 60 or 120")
    );

    for variant in 0..5 {
        let mut t = base.clone();
        let mut binding = curve();
        match variant {
            0 => binding.profile.similarity = None,
            1 => {
                binding
                    .profile
                    .similarity
                    .as_mut()
                    .unwrap()
                    .translation_enabled = false
            }
            2 => binding.strength = 0.0,
            3 => binding.profile.samples.iter_mut().for_each(|p| {
                p.x = 0.0;
                p.y = 0.0;
            }),
            _ => {
                for index in [3, 6, 9] {
                    let sample = &mut binding.profile.samples[index];
                    sample.quality = MotionQuality::Cut;
                    sample.confidence = 0.0;
                }
            }
        }
        t.set_motion_binding(2, Some(binding))?;
        assert!(plan_impact_from_motion(&t, request).is_err());
        assert!(t.impact_pulses.is_empty());
    }
    let silent = ImpactPresetFx {
        shape: ImpactPreset {
            intensity: 0.2,
            flash: 0.0,
            duck: 0.0,
            ..request.preset.shape
        },
        chroma: Some(ImpactChroma {
            amount: 1,
            ..request.preset.chroma.unwrap()
        }),
    };
    assert!(format!(
        "{:#}",
        plan_impact_from_motion(
            &base,
            ImpactMotionRequest {
                preset: silent,
                ..request
            }
        )
        .unwrap_err()
    )
    .contains("cannot reach one chroma sample"));
    Ok(())
}

#[test]
fn distant_cut_rejects_only_the_peak_lacking_seven_row_support() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut t = fixture(dir.path(), 24)?;
    let mut binding = curve();
    // 1000ms is the third row after the 750ms maximum. The earlier
    // five-row check would not see it and would still propose that peak.
    let last = binding.profile.samples.last_mut().unwrap();
    last.quality = MotionQuality::Cut;
    last.confidence = 0.0;
    t.set_motion_binding(2, Some(binding.clone()))?;
    let draft = plan_impact_from_motion(&t, requested())?;
    assert_eq!(draft.picked_peaks.len(), 1);
    assert_eq!(draft.picked_peaks[0].source_at_ms, 333);
    assert_eq!(draft.picked_peaks[0].sample, 21_318);
    assert_eq!(draft.insufficient_windows, 2); // first anchor and final cut
    assert_eq!(draft.skipped_edges, 0);
    assert!(t.impact_pulses.is_empty());

    // 83ms is the third row before the remaining 333ms maximum.
    let early = &mut binding.profile.samples[1];
    early.quality = MotionQuality::Cut;
    early.confidence = 0.0;
    t.set_motion_binding(2, Some(binding))?;
    let error = plan_impact_from_motion(&t, requested()).unwrap_err();
    assert!(format!("{error:#}").contains("3 insufficient seven-row windows"));
    assert!(t.impact_pulses.is_empty());
    Ok(())
}

#[test]
fn signed_chroma_edges_obey_both_authored_and_rounded_visible_windows() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let t24 = fixture(dir.path(), 24)?;
    let mut settings = requested();
    // First peak crosses the layer start only after the long attack.
    settings.preset.shape.attack_samples = 20_000;
    settings.preset.chroma.as_mut().unwrap().offset_samples = -2400;
    let only_late = plan_impact_from_motion(&t24, settings)?;
    assert_eq!(only_late.skipped_edges, 1);
    assert_eq!(only_late.picked_peaks[0].sample, 40_500);
    assert_eq!(only_late.picked_peaks.len(), 1);

    // At 24p visible end is 54,000, authored end 54,720. The later
    // shifted tail ends at 54,600, so authored-only checking would lie.
    let mut settings = requested();
    settings.preset.shape.hold_samples = 500;
    settings.preset.shape.decay_samples = 4000;
    settings.preset.chroma.as_mut().unwrap().offset_samples = 9600;
    let only_early = plan_impact_from_motion(&t24, settings)?;
    assert_eq!(only_early.skipped_edges, 1);
    assert_eq!(only_early.picked_peaks[0].sample, 21_318);
    assert_eq!(only_early.picked_peaks.len(), 1);

    // At 120p the roles reverse: the visible end is 54,800, authored
    // end 54,720, shifted tail 54,750. The tighter authored cut wins.
    let t120 = fixture(dir.path(), 120)?;
    settings.preset.shape.hold_samples = 430;
    settings.preset.shape.decay_samples = 2500;
    settings.preset.chroma.as_mut().unwrap().offset_samples = 9420;
    let only_early = plan_impact_from_motion(&t120, settings)?;
    assert_eq!(only_early.skipped_edges, 1);
    assert_eq!(only_early.picked_peaks[0].sample, 22_384);
    assert_eq!(only_early.picked_peaks.len(), 1);

    // Exact touch at the authored start remains valid (no rounding).
    let mut equal = requested();
    equal.preset.shape.attack_samples = 21_318 - START as u32 * 48;
    equal.preset.shape.hold_samples = 0;
    equal.preset.shape.decay_samples = 1;
    equal.preset.chroma = None;
    let both = plan_impact_from_motion(&t24, equal)?;
    assert_eq!(both.picked_peaks.len(), 2);
    assert_eq!(both.skipped_edges, 0);
    equal.preset.shape.attack_samples = 48_000;
    assert!(
        format!("{:#}", plan_impact_from_motion(&t24, equal).unwrap_err()).contains("2 edge skips")
    );
    assert!(t24.impact_pulses.is_empty() && t120.impact_pulses.is_empty());
    Ok(())
}

#[test]
fn overlap_duplicate_cap_and_id_overflow_refuse_whole_draft() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let base = fixture(dir.path(), 24)?;
    let request = requested();
    let mut conflict = base.clone();
    conflict.set_impact_pulses(vec![existing(1, 21_318)])?;
    assert!(format!(
        "{:#}",
        plan_impact_from_motion(&conflict, request).unwrap_err()
    )
    .contains("overlaps existing"));
    // The base pulse at 25,000 would not touch this suggestion; its
    // shifted chroma envelope is the sole reason they overlap.
    conflict.set_impact_state(
        vec![existing(1, 25_000)],
        BTreeMap::from([(
            1,
            ImpactChroma {
                amount: 3,
                direction: ImpactChromaDirection::Right,
                offset_samples: -9600,
            },
        )]),
    )?;
    let previous = conflict.clone();
    assert!(format!(
        "{:#}",
        plan_impact_from_motion(&conflict, request).unwrap_err()
    )
    .contains("overlaps existing"));
    assert_eq!(conflict, previous);

    let mut long = request;
    long.preset.shape.attack_samples = 8500;
    long.preset.shape.hold_samples = 0;
    long.preset.shape.decay_samples = 11_500;
    long.preset.chroma = None;
    assert!(
        format!("{:#}", plan_impact_from_motion(&base, long).unwrap_err())
            .contains("overlaps proposed")
    );
    let mut full = base.clone();
    full.set_impact_pulses(
        (0..MAX_IMPACT_PULSES as u64)
            .map(|i| existing(i + 1, 80_000 + i * 1000))
            .collect(),
    )?;
    assert!(
        format!("{:#}", plan_impact_from_motion(&full, request).unwrap_err())
            .contains("marker project budget")
    );

    for id in [u64::MAX - 1, u64::MAX] {
        let mut full = base.clone();
        full.set_impact_pulses(vec![existing(id, 80_000)])?;
        let previous = full.clone();
        assert!(
            format!("{:#}", plan_impact_from_motion(&full, request).unwrap_err())
                .contains("No more Impact marker IDs")
        );
        assert_eq!(full, previous);
    }
    assert!(base.impact_pulses.is_empty());
    Ok(())
}

#[test]
fn preview_and_reject_never_write_a_readonly_source_or_project() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let t = fixture(dir.path(), 60)?;
    let source = &t.overlays[0].media.path;
    let project = dir.path().join("Editable Curve.kadrs");
    fs::write(source, b"Intentionally not decoded by the pure planner")?;
    t.save(&project)?;
    let bytes = fs::read(&project)?;
    let media = fs::read(source)?;
    for file in [&project, source] {
        let mut perms = fs::metadata(file)?.permissions();
        perms.set_readonly(true);
        fs::set_permissions(file, perms)?;
    }
    let before = t.clone();
    let review = plan_impact_from_motion(&t, requested())?;
    let preview = review.preview_timeline(&t)?;
    assert!(!preview.impact_pulses.is_empty());
    drop(review); // Pure model equivalent of Reject, not a GUI assertion.
    assert_eq!(t, before);
    assert_eq!(fs::read(&project)?, bytes);
    assert_eq!(fs::read(source)?, media);
    assert_eq!(fs::read_dir(dir.path())?.count(), 2);
    Ok(())
}
