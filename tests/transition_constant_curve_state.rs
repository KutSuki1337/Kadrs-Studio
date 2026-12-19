//! Independent project wire/state tests for Transition Lab animated Mix.
use anyhow::{ensure, Context, Result};
use kadrs::{
    branches_compare::{MergeKey, MergePlan, MergeStatus},
    foundation::graph::{
        NodeId, PublishedCurveKey, PublishedField, TransitionPreset, WeightCombineOp,
        ANIMATED_CONSTANT_PRESET_VERSION,
    },
    impact::{ImpactPreset, ImpactPulse},
    impact_duck_offset::ImpactDuckOffset,
    model::Media,
    temporal_brush::{frame_echo_frame_shadow, BrushPoint, TemporalMode, TemporalStroke},
    timeline::{AudioClip, Timeline, TransitionKind},
    track_locks::{authorize_edit, Lane},
};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, path::Path};

fn model(root: &Path, fps: u32, count: usize) -> Result<Timeline> {
    let mut cut = Timeline::default();
    cut.base.width = 320;
    cut.base.height = 192;
    cut.base.fps = fps;
    for i in 0..count {
        cut.append_video(Media {
            path: root.join(format!("Video {i}.mp4")),
            duration_ms: 2_000,
            has_audio: false,
        })?;
    }
    cut.audio.push(AudioClip {
        id: cut.fresh_id()?,
        path: root.join("Stereo.wav"),
        source_duration_ms: 2_000,
        in_ms: 125,
        out_ms: 1_625,
        start_ms: 125,
        gain: 0.75,
        track: 0,
    });
    cut.validate()?;
    Ok(cut)
}

fn mix_curve() -> Result<TransitionPreset> {
    let mut preset = TransitionPreset::keyframed_mix();
    preset.set_published_animation(
        NodeId(3),
        PublishedField::ConstantValue,
        Some(
            [(0, 0.0), (333, 0.72), (667, 0.30), (1000, 1.0)]
                .into_iter()
                .map(|(at_permille, value)| PublishedCurveKey { at_permille, value })
                .collect(),
        ),
    )?;
    Ok(preset)
}

fn wire(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

#[test]
fn same_seam_mix_only_edits_graph_state_and_clear_returns_old_project_bytes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for fps in [24, 60, 120] {
        let mut old = model(dir.path(), fps, 2)?;
        let seam = old.base.clips[0].id;
        let idle = TransitionPreset::keyframed_mix();
        old.set_transition_graph(seam, 500, idle.clone())?;
        let path = dir.path().join(format!("same seam {fps}.kadrs"));
        old.save(&path)?;
        let old_bytes = fs::read(&path)?;
        assert_eq!(wire(&path)?["version"], 31);
        let mut active = old.clone();
        let authored = mix_curve()?;
        assert_eq!(authored.version, ANIMATED_CONSTANT_PRESET_VERSION);
        active.set_transition_graph(seam, 500, authored.clone())?;
        authorize_edit(&old, &active)?;
        active.save(&path)?;
        assert_eq!(wire(&path)?["version"], 53);
        assert_eq!(Timeline::load(&path)?, active);
        assert_eq!(active.base, old.base);
        assert_eq!(active.audio, old.audio);
        assert_eq!(active.transitions, old.transitions);
        assert_eq!(active.video_spans(), old.video_spans());
        assert_eq!(active.duration_ms(), old.duration_ms());
        let installed = active
            .transition_graph(seam)
            .context("live graph seam")?
            .clone();
        assert_eq!(
            installed.published_value(NodeId(3), PublishedField::ConstantValue),
            Some(0.5)
        );

        let mut locked = active.clone();
        locked.set_edit_lock(Lane::V1, true)?;
        assert!(locked
            .set_transition_graph(seam, 500, idle.clone())
            .is_err());
        assert_eq!(locked.transition_graph(seam), Some(&authored));
        locked.validate()?;
        let mut invalid = authored.clone();
        invalid.version = 3;
        let unchanged = active.clone();
        assert!(active.set_transition_graph(seam, 500, invalid).is_err());
        assert_eq!(active, unchanged);

        let mut clear = installed.clone();
        clear.set_published_animation(NodeId(3), PublishedField::ConstantValue, None)?;
        assert_eq!(clear, idle);
        active.set_transition_graph(seam, 500, clear)?;
        authorize_edit(&unchanged, &active)?;
        active.save(&path)?;
        assert_eq!(active, old);
        assert_eq!(fs::read(&path)?, old_bytes);
    }
    Ok(())
}

#[test]
fn newer_project_tag_alone_or_forged_old_tag_and_orphan_v5_cannot_load() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut old = model(dir.path(), 60, 2)?;
    let seam = old.base.clips[0].id;
    let path = dir.path().join("good.kadrs");
    old.set_transition_graph(seam, 500, TransitionPreset::keyframed_mix())?;
    old.save(&path)?;
    let static_form = wire(&path)?;
    let preset = mix_curve()?;
    old.set_transition_graph(seam, 500, preset.clone())?;
    old.save(&path)?;
    let original = fs::read(&path)?;
    let value = wire(&path)?;
    let mut mismatches = vec![];
    for version in [10, 14, 31, 32, 48, 51, 52] {
        let mut mistagged = value.clone();
        mistagged["version"] = version.into();
        mismatches.push(mistagged);
    }
    let mut no_v5 = static_form.clone();
    no_v5["version"] = 53.into();
    mismatches.push(no_v5.clone());
    // Unknown old envelope keys remain ignored as before. Hiding an
    // extra v5 there cannot satisfy v53's semantic installed-seam gate.
    no_v5["transition_graphs"] = value["timeline"]["transition_graphs"].clone();
    mismatches.push(no_v5);
    let mut wrong_nested = value.clone();
    let name = seam.to_string();
    wrong_nested["timeline"]["transition_graphs"][&name]["version"] = 3.into();
    mismatches.push(wrong_nested);
    let mut flat_without_owner = value;
    flat_without_owner["timeline"]["transitions"][0]["kind"] = json!(TransitionKind::Dissolve);
    mismatches.push(flat_without_owner);
    let bad = dir.path().join("invalid.kadrs");
    for mismatch in mismatches {
        fs::write(&bad, serde_json::to_vec(&mismatch)?)?;
        assert!(Timeline::load(&bad).is_err(), "{mismatch}");
    }
    assert_eq!(fs::read(&path)?, original);

    let portable_preset = dir.path().join("mix.ktransition");
    preset.save_new(&portable_preset)?;
    let saved = fs::read(&portable_preset)?;
    assert_eq!(TransitionPreset::load(&portable_preset)?, preset);
    assert!(preset.save_new(&portable_preset).is_err());
    assert_eq!(fs::read(&portable_preset)?, saved);
    Ok(())
}

#[test]
fn v53_keeps_v52_echo_v51_duck_weight_combine_and_old_exact_branch_policy() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut old = model(dir.path(), 60, 5)?;
    let mix = old.base.clips[0].id;
    let echo = old.base.clips[2].id;
    let other = old.base.clips[3].id;
    old.set_transition_graph(mix, 500, TransitionPreset::keyframed_mix())?;
    let weights = TransitionPreset::weight_combine(WeightCombineOp::Max);
    old.set_transition_graph(other, 500, weights.clone())?;
    let pulse = ImpactPulse::from_preset(87, 12_001, ImpactPreset::default())?;
    let by_id = [(pulse.id, ImpactDuckOffset::new(-1)?)].into();
    old.set_impact_state_with_duck_offsets(vec![pulse], BTreeMap::new(), by_id)?;
    let (start_ms, end_ms) = frame_echo_frame_shadow(60, 28, 36, 4, 637)?;
    let stroke = TemporalStroke {
        id: 21,
        start_ms,
        end_ms,
        mode: TemporalMode::FrameEcho {
            fps: 60,
            start_frame: 28,
            end_frame: 36,
            delay_frames: 4,
            mix_permille: 637,
            mix_end_permille: None,
        },
        points: vec![BrushPoint { x: 0.45, y: 0.5 }],
        radius: 0.1,
        feather: 0.27,
        strength: 0.8,
    };
    old.set_temporal_strokes(echo, vec![stroke.clone()])?;
    let path = dir.path().join("multiple features.kadrs");
    old.save(&path)?;
    assert_eq!(wire(&path)?["version"], 52);
    let before = fs::read(&path)?;

    let mut active = old.clone();
    let mix_preset = mix_curve()?;
    active.set_transition_graph(mix, 500, mix_preset.clone())?;
    active.save(&path)?;
    let reopened = Timeline::load(&path)?;
    assert_eq!(reopened, active);
    assert_eq!(wire(&path)?["version"], 53);
    assert_eq!(
        reopened.temporal_strokes_for(echo),
        std::slice::from_ref(&stroke)
    );
    assert_eq!(reopened.impact_duck_offsets, old.impact_duck_offsets);
    assert_eq!(reopened.transition_graph(other), Some(&weights));
    ensure!(reopened.audio == old.audio && reopened.video_spans() == old.video_spans());
    // The highest schema must preserve both features when they coexist in saved
    // state, without adding support for this combination to the renderer.
    let active_static_bytes = fs::read(&path)?;
    let mut ramped = reopened.clone();
    let mut ramp = stroke.clone();
    let TemporalMode::FrameEcho {
        mix_end_permille, ..
    } = &mut ramp.mode
    else {
        unreachable!("The fixture is a Frame Echo");
    };
    *mix_end_permille = Some(0);
    ramped.set_temporal_strokes(echo, vec![ramp])?;
    ramped.save(&path)?;
    assert_eq!(wire(&path)?["version"], 54);
    assert_eq!(Timeline::load(&path)?, ramped);
    assert_eq!(ramped.transition_graph(mix), Some(&mix_preset));
    active.save(&path)?;
    assert_eq!(fs::read(&path)?, active_static_bytes);
    // This is storage coexistence, not proof of an allowed active render
    // with Echo and any transition. The existing renderer still refuses it.
    for (current, incoming) in [(&old, &active), (&active, &old)] {
        let plan = MergePlan::compare(Some(current), current, incoming)?;
        assert!(plan
            .rows()
            .iter()
            .any(|r| r.key == MergeKey::Transition(mix) && r.status == MergeStatus::Unsupported));
        assert!(plan.check_supported_branch_child().is_err());
    }
    active.set_transition_graph(mix, 500, TransitionPreset::keyframed_mix())?;
    active.save(&path)?;
    assert_eq!(fs::read(&path)?, before);
    Ok(())
}
