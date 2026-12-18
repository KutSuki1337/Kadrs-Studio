//! Independent structural oracle for the deliberately narrow Branches V1
//! merge. It builds its own tiny revisions and expects only explicit rows
//! to transfer. All media paths are synthetic; no renderer or user file is
//! needed to prove source identity, revision staleness and atomic selectivity.

use anyhow::{Context, Result};
use kadrs::{
    branches_compare::{MergeKey, MergePlan, MergeStatus},
    caption_model::CaptionText,
    foundation::graph::{GraphNodeKind, RevealShape, TransitionPreset},
    grade::ColorGrade,
    impact::ImpactPulse,
    model::{Clip, Media},
    motion_blur::{BlurQuality, MotionBlur},
    projection_settings::{ProjectionDirection, ProjectionEase, TransitionProjection},
    retime::Retime,
    rhythm::BeatMarker,
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    timeline::{AudioClip, Overlay, Timeline, Title, TransitionKind},
};
use std::path::Path;
use tempfile::TempDir;

const LEFT: u64 = 91;
const MID: u64 = 7;
const RIGHT: u64 = 52;
const AUDIO_LATER: u64 = 403;
const AUDIO_EARLIER: u64 = 14;
const LEFT_OVERLAP: u64 = 250;
const RIGHT_OVERLAP: u64 = 175;

fn media(dir: &Path, file: &str, duration: u64, has_audio: bool) -> Media {
    Media {
        path: dir.join(file),
        duration_ms: duration,
        has_audio,
    }
}

fn graph(name: &str, shape: RevealShape, feather: f32) -> TransitionPreset {
    let mut preset = TransitionPreset::iris();
    preset.name = name.to_owned();
    for node in &mut preset.graph.nodes {
        if let GraphNodeKind::Reveal {
            shape: s,
            feather: f,
            ..
        } = &mut node.kind
        {
            *s = shape;
            *f = feather;
        }
    }
    preset
}

fn projection() -> TransitionProjection {
    TransitionProjection {
        direction: ProjectionDirection::Right,
        ease: ProjectionEase::Linear,
        strength: 83,
    }
}

fn stroke(x: f32) -> TemporalStroke {
    TemporalStroke {
        id: 700,
        start_ms: 450,
        end_ms: 900,
        mode: TemporalMode::Freeze { anchor_ms: 350 },
        points: vec![BrushPoint { x, y: 0.57 }, BrushPoint { x: 0.38, y: 0.59 }],
        radius: 0.14,
        feather: 0.44,
        strength: 0.68,
    }
}

fn impact(intensity: f32) -> ImpactPulse {
    ImpactPulse {
        id: 601,
        peak_sample: 42_500,
        attack_samples: 470,
        hold_samples: 1_040,
        decay_samples: 4_800,
        intensity,
        flash: 0.37,
        duck: 0.26,
    }
}

fn fixture(dir: &Path) -> Result<Timeline> {
    let mut cut = Timeline::default();
    cut.base.width = 352;
    cut.base.height = 192;
    cut.base.fps = 60;
    // IDs and times deliberately do not sort like this vector. A row is
    // keyed by an authored ID and is not "row N" in either project pane.
    cut.base.clips = [
        (LEFT, "wide plaza A.mov", 100, 1_100),
        (MID, "close B [copy].mov", 0, 1_050),
        (RIGHT, "walking C.mov", 200, 1_400),
    ]
    .into_iter()
    .map(|(id, file, in_ms, out_ms)| Clip {
        id,
        media: media(dir, file, 1_800, true),
        in_ms,
        out_ms,
        blur_frames: 0,
        volume: 1.0,
    })
    .collect();
    cut.audio = [
        (AUDIO_LATER, "room bed.wav", 850, 1_u8, 0.875),
        (AUDIO_EARLIER, "steps early.wav", 140, 0_u8, 0.75),
    ]
    .into_iter()
    .map(|(id, file, start_ms, track, gain)| AudioClip {
        id,
        path: dir.join(file),
        source_duration_ms: 1_230,
        in_ms: 110,
        out_ms: 850,
        start_ms,
        gain,
        track,
    })
    .collect();
    cut.overlays.push(Overlay {
        id: 58,
        media: media(dir, "corner badge.mov", 1_000, false),
        in_ms: 50,
        out_ms: 750,
        start_ms: 310,
        x: 0.71,
        y: 0.06,
        width: 0.24,
        opacity: 0.63,
    });
    cut.titles.push(Title {
        id: 300,
        text: "A private authored title".into(),
        start_ms: 220,
        end_ms: 1_100,
        x: 0.11,
        y: 0.15,
        size: 0.12,
        color: [219, 211, 199],
    });
    cut.add_caption(CaptionText {
        start_ms: 170,
        end_ms: 930,
        text: "A non-mergeable caption".into(),
    })?;
    cut.set_temporal_strokes(RIGHT, vec![stroke(0.31)])?;
    cut.set_impact_pulses(vec![impact(0.82)])?;
    cut.set_beat_markers(vec![
        BeatMarker {
            id: 802,
            sample: 30_311,
        },
        BeatMarker {
            id: 803,
            sample: 71_041,
        },
    ])?;
    cut.set_transition_graph(
        LEFT,
        LEFT_OVERLAP,
        graph("Original iris", RevealShape::Diagonal, 0.071),
    )?;
    cut.set_transition_with_projection(
        MID,
        Some((
            TransitionKind::PerspectiveSwing,
            RIGHT_OVERLAP,
            projection(),
        )),
    )?;
    cut.validate()?;
    Ok(cut)
}

fn clip_mut(cut: &mut Timeline, id: u64) -> &mut Clip {
    cut.base
        .clips
        .iter_mut()
        .find(|c| c.id == id)
        .unwrap_or_else(|| panic!("fixture clip {id} must exist"))
}

fn gain_mut(cut: &mut Timeline, id: u64) -> &mut f32 {
    &mut cut
        .audio
        .iter_mut()
        .find(|c| c.id == id)
        .unwrap_or_else(|| panic!("fixture audio {id} must exist"))
        .gain
}

fn status(plan: &MergePlan, key: &MergeKey) -> Option<MergeStatus> {
    let mut matches = plan.rows().iter().filter(|row| row.key == *key);
    let status = matches.next().map(|row| row.status);
    assert!(
        matches.next().is_none(),
        "multiple statuses for key {key:?}"
    );
    status
}

fn bytes(cut: &Timeline) -> Vec<u8> {
    serde_json::to_vec(cut).expect("fixture serializes")
}

fn set_field(cut: &mut Timeline, key: &MergeKey, value: f32) {
    match *key {
        MergeKey::ClipVolume(id) => clip_mut(cut, id).volume = value,
        MergeKey::AudioGain(id) => *gain_mut(cut, id) = value,
        _ => panic!("oracle does not own scalar key {key:?}"),
    }
}

#[test]
fn explicit_ancestor_scalar_truth_table_is_keyed_by_id_and_never_guesses_without_base() -> Result<()>
{
    let root = TempDir::new()?;
    let fixed = fixture(root.path())?;
    let candidates = [0.25, 0.5, 1.0];
    // This bounded exhaustive table is deliberately independent of the
    // comparison engine. Known common ancestor is provided explicitly, not
    // inferred from a near match, a path or a branch label.
    for key in [
        MergeKey::ClipVolume(MID),
        MergeKey::AudioGain(AUDIO_EARLIER),
    ] {
        for original in candidates {
            for local in candidates {
                for remote in candidates {
                    let mut common = fixed.clone();
                    let mut current = fixed.clone();
                    let mut incoming = fixed.clone();
                    set_field(&mut common, &key, original);
                    set_field(&mut current, &key, local);
                    set_field(&mut incoming, &key, remote);
                    let local_before = bytes(&current);
                    let incoming_before = bytes(&incoming);
                    let expected = if local == remote {
                        None
                    } else if local == original {
                        Some(MergeStatus::Incoming)
                    } else if remote == original {
                        Some(MergeStatus::Current)
                    } else {
                        Some(MergeStatus::Conflict)
                    };
                    let selected = std::slice::from_ref(&key);
                    let plan = MergePlan::compare(Some(&common), &current, &incoming)?;
                    let label =
                        format!("{key:?}, base={original}, current={local}, incoming={remote}");
                    assert_eq!(status(&plan, &key), expected, "{label}");
                    if expected == Some(MergeStatus::Incoming) {
                        let after = plan
                            .apply(&current, selected)
                            .with_context(|| label.clone())?;
                        // With only this one scalar changed, returned result
                        // must equal the incoming snapshot in its entirety.
                        assert_eq!(bytes(&after), incoming_before, "{label}");
                    } else {
                        assert!(plan.apply(&current, selected).is_err(), "{label}");
                    }
                    let uncertain = MergePlan::compare(None, &current, &incoming)?;
                    assert_eq!(
                        status(&uncertain, &key),
                        (local != remote).then_some(MergeStatus::Unbased),
                        "no-base result for {label}"
                    );
                    assert!(
                        uncertain.apply(&current, selected).is_err(),
                        "guessed a merge base: {label}"
                    );
                    assert_eq!(bytes(&current), local_before);
                    assert_eq!(bytes(&incoming), incoming_before);
                }
            }
        }
    }
    // A gain uses its stable ID even if the source revision lists its
    // independent audio items in another order. The order itself remains
    // an acknowledged, unselected structural difference.
    let mut permuted_audio = fixed.clone();
    permuted_audio.audio.swap(0, 1);
    *gain_mut(&mut permuted_audio, AUDIO_EARLIER) = 0.3125;
    let plan = MergePlan::compare(Some(&fixed), &fixed, &permuted_audio)?;
    acknowledge_structure(&plan, "audio vector order");
    let key = MergeKey::AudioGain(AUDIO_EARLIER);
    assert_eq!(status(&plan, &key), Some(MergeStatus::Incoming));
    let mut expected = fixed.clone();
    *gain_mut(&mut expected, AUDIO_EARLIER) = 0.3125;
    assert_eq!(bytes(&plan.apply(&fixed, &[key])?), bytes(&expected));
    Ok(())
}

#[test]
fn selective_graph_replacement_respects_span_clock_and_preserves_every_unselected_domain(
) -> Result<()> {
    let root = TempDir::new()?;
    let ancestor = fixture(root.path())?;
    let mut current = ancestor.clone();
    let mut incoming = ancestor.clone();
    current.titles[0].text = "Local editor title, must survive".into();
    current.overlays[0].opacity = 0.51;
    *gain_mut(&mut current, AUDIO_LATER) = 0.625;
    clip_mut(&mut current, RIGHT).volume = 0.25;
    current.set_temporal_strokes(RIGHT, vec![stroke(0.33)])?;

    // Look is deliberately one group: even though different EXPLICIT
    // subfields were touched, both branches edited the same look row.
    current.set_color_grade(
        LEFT,
        ColorGrade {
            brightness: 0.1,
            ..ColorGrade::default()
        },
    )?;
    incoming.set_color_grade(
        LEFT,
        ColorGrade {
            gamma: 1.3,
            ..ColorGrade::default()
        },
    )?;
    let wanted_grade = ColorGrade {
        saturation: 0.62,
        contrast: 1.12,
        ..ColorGrade::default()
    };
    let wanted_blur = MotionBlur {
        amount: 37,
        shutter_degrees: 155,
        quality: BlurQuality::High,
    };
    incoming.set_color_grade(RIGHT, wanted_grade)?;
    incoming.set_motion_blur(RIGHT, Some(wanted_blur))?;
    clip_mut(&mut incoming, RIGHT).blur_frames = 5;
    clip_mut(&mut incoming, RIGHT).volume = 1.5;
    clip_mut(&mut incoming, MID).volume = 0.55;
    *gain_mut(&mut incoming, AUDIO_EARLIER) = 0.375;
    incoming.set_temporal_strokes(RIGHT, vec![stroke(0.29)])?;
    incoming.set_impact_pulses(vec![impact(0.94)])?;
    incoming.set_beat_markers(vec![
        BeatMarker {
            id: 802,
            sample: 39_021,
        },
        BeatMarker {
            id: 803,
            sample: 77_400,
        },
    ])?;
    incoming.titles[0].text = "Do not replace local editor title".into();
    incoming.set_transition_with_projection(
        LEFT,
        Some((TransitionKind::PerspectivePush, LEFT_OVERLAP, projection())),
    )?;
    let inserted_graph = graph(
        "Incoming cross seam / custom",
        RevealShape::BottomToTop,
        0.128,
    );
    incoming.set_transition_graph(MID, RIGHT_OVERLAP, inserted_graph.clone())?;

    let snapshots = [bytes(&ancestor), bytes(&current), bytes(&incoming)];
    let plan = MergePlan::compare(Some(&ancestor), &current, &incoming)?;
    for key in [
        MergeKey::ClipLook(RIGHT),
        MergeKey::ClipVolume(MID),
        MergeKey::AudioGain(AUDIO_EARLIER),
        MergeKey::Transition(LEFT),
        MergeKey::Transition(MID),
    ] {
        assert_eq!(status(&plan, &key), Some(MergeStatus::Incoming), "{key:?}");
    }
    for key in [MergeKey::ClipLook(LEFT), MergeKey::ClipVolume(RIGHT)] {
        assert_eq!(status(&plan, &key), Some(MergeStatus::Conflict), "{key:?}");
    }
    assert_eq!(
        status(&plan, &MergeKey::AudioGain(AUDIO_LATER)),
        Some(MergeStatus::Current)
    );
    assert!(
        plan.rows()
            .iter()
            .any(|r| r.key == MergeKey::Other && r.status == MergeStatus::Unsupported),
        "non-mergeable domains need an explicit unsupported row"
    );
    let intended = [MergeKey::Transition(LEFT), MergeKey::ClipLook(RIGHT)];
    let mixed = [intended[0], MergeKey::ClipVolume(RIGHT), intended[1]];
    assert!(
        plan.apply(&current, &mixed).is_err(),
        "Conflict must reject complete mixed selection"
    );
    assert!(plan.apply(&current, &[intended[0], intended[0]]).is_err());
    assert!(plan
        .apply(&current, &[intended[0], MergeKey::ClipVolume(u64::MAX)])
        .is_err());
    assert_eq!(bytes(&current), snapshots[1]);
    let no_base = MergePlan::compare(None, &current, &incoming)?;
    assert!(
        no_base.apply(&current, &intended).is_err(),
        "no base cannot select graph or look"
    );

    let out = plan.apply(&current, &intended)?;
    let mut expected = current.clone();
    expected.set_color_grade(RIGHT, wanted_grade)?;
    expected.set_motion_blur(RIGHT, Some(wanted_blur))?;
    clip_mut(&mut expected, RIGHT).blur_frames = 5;
    expected.set_transition_with_projection(
        LEFT,
        Some((TransitionKind::PerspectivePush, LEFT_OVERLAP, projection())),
    )?;
    assert_eq!(
        bytes(&out),
        bytes(&expected),
        "a field outside selection changed"
    );
    assert_eq!(out.duration_ms(), current.duration_ms());
    assert_eq!(out.video_spans(), current.video_spans());
    assert_eq!(
        out.audio, current.audio,
        "picture-only choices modified the sound project"
    );
    assert!(out.transition_graph(LEFT).is_none());
    assert!(out.transition_graph(MID).is_none());
    assert_eq!(out.transition_projection(LEFT), projection());
    assert_eq!(out.transition_projection(MID), projection());
    assert_eq!(
        out.temporal_strokes_for(RIGHT),
        current.temporal_strokes_for(RIGHT)
    );
    assert_eq!(out.beat_markers, current.beat_markers);
    assert_eq!(out.impact_pulses, current.impact_pulses);
    out.validate()?;
    let reordered = [intended[1], intended[0]];
    assert_eq!(bytes(&plan.apply(&current, &reordered)?), bytes(&out));

    // A projective -> graph replacement copies the authored graph exactly,
    // scrubs obsolete projection settings, and does not accidentally select
    // the other graph/property. Same-duration seamless geometry only.
    expected = current.clone();
    expected.set_transition_graph(MID, RIGHT_OVERLAP, inserted_graph.clone())?;
    let only_mid = plan.apply(&current, &[MergeKey::Transition(MID)])?;
    assert_eq!(bytes(&only_mid), bytes(&expected));
    assert_eq!(only_mid.transition_graph(MID), Some(&inserted_graph));
    assert_eq!(
        only_mid.transition_graph(LEFT),
        current.transition_graph(LEFT)
    );
    assert_eq!(only_mid.video_spans(), current.video_spans());
    only_mid.validate()?;

    // Same visible name, length and node count still represent a distinct
    // authored graph when one typed Reveal value changes.
    let mut typed_edit = ancestor.clone();
    let name = &ancestor
        .transition_graph(LEFT)
        .context("fixture graph missing")?
        .name;
    let edited_graph = graph(name, RevealShape::RightToLeft, 0.071);
    typed_edit.set_transition_graph(LEFT, LEFT_OVERLAP, edited_graph.clone())?;
    let visual_only = MergePlan::compare(Some(&ancestor), &ancestor, &typed_edit)?;
    let entry = visual_only
        .rows()
        .iter()
        .find(|row| row.key == MergeKey::Transition(LEFT))
        .context("typed Reveal edit was lost behind equal descriptions")?;
    assert_eq!(entry.current, entry.incoming);
    assert_eq!(entry.status, MergeStatus::Incoming);
    assert_eq!(
        bytes(&visual_only.apply(&ancestor, &[entry.key])?),
        bytes(&typed_edit)
    );

    let mut stale = current.clone();
    // An unrelated live title edit is enough to stale the complete plan,
    // even when all requested typed data still happen to match by value.
    stale.titles[0]
        .text
        .push_str(" [new local edit after Compare]");
    let stale_before = bytes(&stale);
    assert!(
        plan.apply(&stale, &intended).is_err(),
        "stale plan was applied to a different project"
    );
    assert_eq!(bytes(&stale), stale_before);
    assert_eq!(
        [bytes(&ancestor), bytes(&current), bytes(&incoming)],
        snapshots
    );
    Ok(())
}

fn acknowledge_structure(plan: &MergePlan, label: &str) {
    assert!(
        plan.rows()
            .iter()
            .any(|row| row.key == MergeKey::TimelineStructure
                && row.status == MergeStatus::Unsupported),
        "{label} was not disclosed as an unsupported structural change"
    );
}

#[test]
fn unstable_source_identity_and_clip_geometry_cannot_be_merged_by_matching_id() -> Result<()> {
    let root = TempDir::new()?;
    let ancestor = fixture(root.path())?;
    let current = ancestor.clone();
    let original = bytes(&current);

    // Bytes deliberately match; the branch-referenced path was changed.
    // These are tiny harmless local sentinels, never parsed as media, and
    // equal content is not consent to silently substitute either path.
    let old = &ancestor.base.clips[1].media.path;
    let new = root.path().join("renamed close B.mov");
    std::fs::write(old, b"synthetic path sentinel")?;
    std::fs::write(&new, b"synthetic path sentinel")?;
    let mut incoming = ancestor.clone();
    let clip = clip_mut(&mut incoming, MID);
    clip.media.path = new.clone();
    clip.volume = 0.42;
    incoming.set_transition(LEFT, Some((TransitionKind::WipeLeft, LEFT_OVERLAP)))?;
    let renamed = MergePlan::compare(Some(&ancestor), &current, &incoming)?;
    acknowledge_structure(&renamed, "renamed source using the same stable clip id");
    for key in [MergeKey::ClipVolume(MID), MergeKey::Transition(LEFT)] {
        assert_eq!(
            status(&renamed, &key),
            Some(MergeStatus::Unsupported),
            "{key:?}"
        );
        assert!(renamed.apply(&current, &[key]).is_err());
    }
    assert_eq!(bytes(&current), original);

    // Both branches agreeing on a new path does not rebind the old
    // ancestor's clip. Matching current/incoming IDs alone is insufficient.
    let mut both_new = current.clone();
    clip_mut(&mut both_new, MID).media.path = new.clone();
    let crossed = MergePlan::compare(Some(&ancestor), &both_new, &incoming)?;
    let uncertain = MergePlan::compare(None, &both_new, &incoming)?;
    for key in [MergeKey::ClipVolume(MID), MergeKey::Transition(LEFT)] {
        assert_eq!(status(&crossed, &key), Some(MergeStatus::Unsupported));
        assert_eq!(status(&uncertain, &key), Some(MergeStatus::Unbased));
        assert!(crossed.apply(&both_new, &[key]).is_err());
        assert!(uncertain.apply(&both_new, &[key]).is_err());
    }
    assert_eq!(std::fs::read(old)?, b"synthetic path sentinel");
    assert_eq!(std::fs::read(&new)?, b"synthetic path sentinel");

    let mut split = ancestor.clone();
    split.split_video(2, 850)?;
    let mut deleted = ancestor.clone();
    deleted.base.remove(2)?;
    deleted.repair_transitions();
    deleted.repair_tracks_fx();
    let mut reordered = ancestor.clone();
    reordered.base.move_clip(2, 1)?;
    reordered.repair_transitions();
    reordered.repair_tracks_fx();
    let mut trimmed = ancestor.clone();
    trimmed.base.trim(1, 150, 1_050)?;
    trimmed.repair_transitions();
    trimmed.repair_tracks_fx();
    let mut clock = ancestor.clone();
    clock.set_primary_retime(MID, Retime::Forward { speed: 1.25 })?;
    for (label, mut incoming) in [
        ("split", split),
        ("delete", deleted),
        ("reorder", reordered),
        ("trim", trimmed),
        ("retime", clock),
    ] {
        // Keep a safe independent scalar in the selection attempt. One
        // unsupported structural choice must make the whole apply fail.
        *gain_mut(&mut incoming, AUDIO_EARLIER) = 0.3125;
        incoming
            .validate()
            .with_context(|| format!("invalid {label} fixture"))?;
        let plan = MergePlan::compare(Some(&ancestor), &current, &incoming)?;
        acknowledge_structure(&plan, label);
        assert!(
            plan.apply(
                &current,
                &[
                    MergeKey::AudioGain(AUDIO_EARLIER),
                    MergeKey::TimelineStructure
                ]
            )
            .is_err(),
            "partially transferred unsafe {label} selection"
        );
        assert_eq!(bytes(&current), original);
    }

    let mut longer = ancestor.clone();
    longer.set_transition_graph(
        LEFT,
        LEFT_OVERLAP + 65,
        graph("Edited duration", RevealShape::Radial, 0.10),
    )?;
    let plan = MergePlan::compare(Some(&ancestor), &current, &longer)?;
    assert_eq!(
        status(&plan, &MergeKey::Transition(LEFT)),
        Some(MergeStatus::Unsupported),
        "same media but changed timing is not a V1-safe replacement"
    );
    assert!(plan.apply(&current, &[MergeKey::Transition(LEFT)]).is_err());
    assert_eq!(bytes(&current), original);
    Ok(())
}
