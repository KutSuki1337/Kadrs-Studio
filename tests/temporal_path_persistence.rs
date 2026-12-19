//! The Points workflow writes the preexisting path; no new timeline format.
//! Storage/authority only: actual pointer gestures and pixels live in other QA.
use anyhow::{Context, Result};
use kadrs::{
    branches::BranchStore,
    branches_compare::{MergeKey, MergePlan, MergeStatus},
    catalog_portable::{verify_portable_copy, write_portable_copy},
    impact::ImpactPulse,
    model::Media,
    recovery::RecoveryStore,
    rhythm::BeatMarker,
    temporal_brush::{frame_echo_frame_shadow_with_ramp, BrushPoint, TemporalMode, TemporalStroke},
    timeline::{AudioClip, Timeline},
    track_locks::{authorize_edit, Lane},
};
use serde_json::Value;
use std::{fs, path::Path, sync::atomic::AtomicBool};

// Independently written canonical pre-Points v13 envelope. Only a temporary
// source locator is substituted. Unlike a self-round-trip, the expected
// bytes do not come from the writer under test.
const OLD_DOT: &str = r#"{
  "version": 13,
  "timeline": {
    "base": {
      "clips": [
        {
          "id": 1,
          "media": {
            "path": @SOURCE@,
            "duration_ms": 2000,
            "has_audio": false
          },
          "in_ms": 0,
          "out_ms": 2000,
          "blur_frames": 0,
          "volume": 1.0
        }
      ],
      "width": 320,
      "height": 180,
      "fps": 24
    },
    "transitions": [],
    "audio": [],
    "overlays": [],
    "titles": [],
    "captions_visible": true,
    "overlay_tracks": {},
    "video_tracks": [
      {
        "id": 0,
        "name": "V2",
        "enabled": true
      }
    ],
    "audio_tracks": [
      {
        "id": 0,
        "name": "A1",
        "enabled": true
      },
      {
        "id": 1,
        "name": "A2",
        "enabled": true
      }
    ],
    "visual_fx": {},
    "v1_gaps": {},
    "transform_fx": {},
    "primary_retimes": {},
    "speed_curves": {},
    "color_grades": {},
    "motion_blurs": {},
    "temporal_strokes": {
      "1": [
        {
          "id": 7,
          "start_ms": 333,
          "end_ms": 999,
          "mode": {
            "Freeze": {
              "anchor_ms": 125
            }
          },
          "points": [
            {
              "x": 0.1,
              "y": 0.625
            }
          ],
          "radius": 0.075,
          "feather": 0.45,
          "strength": 0.8
        }
      ]
    }
  }
}
"#;

fn point(x: f32, y: f32) -> BrushPoint {
    BrushPoint { x, y }
}

fn bits(points: &[BrushPoint]) -> Vec<[u32; 2]> {
    points
        .iter()
        .map(|p| [p.x.to_bits(), p.y.to_bits()])
        .collect()
}

fn batch(cut: &Timeline, clip: u64, index: usize, points: Vec<BrushPoint>) -> Vec<TemporalStroke> {
    let mut batch = cut.temporal_strokes_for(clip).to_vec();
    batch[index].points = points;
    batch
}

// Same existing Timeline mutation and authority boundary as Studio Apply.
// This helper does not stand in for Studio's gesture, Review, or history UI.
fn change_points(
    old: &Timeline,
    clip: u64,
    index: usize,
    points: Vec<BrushPoint>,
) -> Result<Timeline> {
    let mut next = old.clone();
    next.set_temporal_strokes(clip, batch(old, clip, index, points))?;
    authorize_edit(old, &next)?;
    next.validate()?;
    Ok(next)
}

fn exact_rest_of_timeline(old: &Timeline, next: &Timeline, clip: u64, index: usize) -> Result<()> {
    // Byte comparison (not derived float PartialEq) after restoring only
    // the selected point vector; covers every other clip/stroke/clock/FX.
    let mut restored = next.clone();
    restored
        .temporal_strokes
        .get_mut(&clip)
        .context("edited clip still owns its brush list")?[index]
        .points = old.temporal_strokes_for(clip)[index].points.clone();
    assert_eq!(serde_json::to_vec(&restored)?, serde_json::to_vec(old)?);
    Ok(())
}

#[test]
fn a_canonical_legacy_dot_still_opens_and_saves_exact_bytes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("Original dot.kadrs");
    let source = dir.path().join("Original dot.mp4");
    let canonical = OLD_DOT.replace("@SOURCE@", &serde_json::to_string(&source)?);
    fs::write(&path, &canonical)?;
    let dot = Timeline::load(&path)?;
    let strokes = dot.temporal_strokes_for(1);
    assert_eq!(strokes.len(), 1);
    assert_eq!(strokes[0].id, 7);
    assert_eq!(bits(&strokes[0].points), bits(&[point(0.1, 0.625)]));
    assert_eq!(strokes[0].mode, TemporalMode::Freeze { anchor_ms: 125 });
    let resaved = dir.path().join("Resaved legacy dot.kadrs");
    dot.save(&resaved)?;
    assert_eq!(fs::read(&resaved)?, canonical.as_bytes());
    let reread = Timeline::load(&resaved)?;
    assert_eq!(serde_json::to_vec(&reread)?, serde_json::to_vec(&dot)?);
    assert_eq!(fs::read(&path)?, canonical.as_bytes());
    Ok(())
}

const VIDEO_INPUT: &[u8] = b"Ordinal fixture locator only; Portable copies these exact bytes.";
const AUDIO_INPUT: &[u8] = b"Independent A1 placeholder for the storage-only test.";

fn plain_cut(root: &Path) -> Result<(Timeline, u64, u64)> {
    let video = root.join("Shared source.mp4");
    let audio = root.join("Separate A1.wav");
    fs::write(&video, VIDEO_INPUT)?;
    fs::write(&audio, AUDIO_INPUT)?;
    let mut cut = Timeline::default();
    (cut.base.width, cut.base.height, cut.base.fps) = (320, 180, 24);
    let media = Media {
        path: video,
        duration_ms: 2500,
        has_audio: true,
    };
    let selected = cut.append_video(media.clone())?;
    let neighbor = cut.append_video(media)?;
    cut.trim_video(0, 250, 2250)?;
    cut.trim_video(1, 500, 2000)?;
    cut.audio.push(AudioClip {
        id: cut.fresh_id()?,
        path: audio,
        source_duration_ms: 2000,
        in_ms: 75,
        out_ms: 1575,
        start_ms: 125,
        gain: 0.72,
        track: 0,
    });
    cut.set_beat_markers(vec![BeatMarker {
        id: 401,
        sample: 59999,
    }])?;
    cut.validate()?;
    Ok((cut, selected, neighbor))
}

fn stroked_cut(root: &Path) -> Result<(Timeline, u64, u64)> {
    let (mut cut, selected, neighbor) = plain_cut(root)?;
    cut.set_impact_pulses(vec![ImpactPulse {
        id: 402,
        peak_sample: 112345,
        attack_samples: 400,
        hold_samples: 600,
        decay_samples: 4300,
        intensity: 0.7,
        flash: 0.35,
        duck: 0.2,
    }])?;
    let side = TemporalStroke {
        id: 32,
        start_ms: 625,
        end_ms: 1333,
        mode: TemporalMode::Delay { delay_ms: 137 },
        points: vec![point(0.625, 0.125)],
        radius: 0.03,
        feather: 0.3,
        strength: 0.55,
    };
    let focus = TemporalStroke {
        id: 8,
        start_ms: 597,
        end_ms: 1555,
        mode: TemporalMode::Freeze { anchor_ms: 410 },
        points: vec![
            point(-0.0, 0.125),
            point(0.25, 0.375),
            point(0.625, 0.6875),
            point(0.875, 0.75),
        ],
        radius: 0.075,
        feather: 0.45,
        strength: 0.8,
    };
    cut.set_temporal_strokes(selected, vec![side.clone(), focus])?;
    cut.set_temporal_strokes(neighbor, vec![side])?;
    cut.validate()?;
    Ok((cut, selected, neighbor))
}

#[test]
fn move_insert_remove_keep_prior_order_whole_wire_and_relocated_portable_paths() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (old, clip, neighbor) = stroked_cut(dir.path())?;
    let project = dir.path().join("Before edit.kadrs");
    let anchor = old
        .save_with_recovery_anchor(&project)?
        .context("bounded v13 save gets an exact anchor")?;
    let old_wire = fs::read(&project)?;
    let old = Timeline::load(&project)?;
    let before = old.temporal_strokes_for(clip)[1].points.clone();
    assert_eq!(before[0].x.to_bits(), (-0.0_f32).to_bits());
    assert_ne!(clip, neighbor);

    let moved_point = point(0.375, 0.5);
    let moved = vec![before[0], moved_point, before[2], before[3]];
    // Explicit midpoint of selected vertex and its existing successor.
    let mid = point(0.5, 0.59375);
    let inserted = vec![before[0], moved_point, mid, before[2], before[3]];
    // Remove a different interior vertex, not the midpoint just inserted.
    let removed = vec![before[0], moved_point, mid, before[3]];
    let variants = [moved, inserted, removed];
    let mut current = old.clone();
    for (i, expected) in variants.iter().enumerate() {
        let next = change_points(&current, clip, 1, expected.clone())?;
        exact_rest_of_timeline(&old, &next, clip, 1)?;
        assert_eq!(
            bits(&next.temporal_strokes_for(clip)[1].points),
            bits(expected)
        );
        assert_eq!(next.video_spans(), old.video_spans());
        assert_eq!(next.duration_ms(), old.duration_ms());
        let save = dir.path().join(format!("Edited {i}.kadrs"));
        next.save(&save)?;
        let raw = fs::read(&save)?;
        let wire: Value = serde_json::from_slice(&raw)?;
        assert_eq!(wire["version"], 13);
        let expected_wire: Value = serde_json::from_slice(&serde_json::to_vec(expected)?)?;
        assert_eq!(
            wire["timeline"]["temporal_strokes"][clip.to_string()][1]["points"],
            expected_wire
        );
        current = Timeline::load(&save)?;
        exact_rest_of_timeline(&old, &current, clip, 1)?;
        assert_eq!(
            bits(&current.temporal_strokes_for(clip)[1].points),
            bits(expected)
        );
        current.save(&save)?;
        assert_eq!(fs::read(&save)?, raw);
    }

    let store = BranchStore::for_project(&project)?;
    let base = store.snapshot("Before points", &old)?;
    let edited = store.snapshot("Edited points", &current)?;
    // Restore snapshots retain exact whole geometry. This is not a new
    // selective geometry merge or a claim about the GUI's undo stack.
    assert_eq!(
        serde_json::to_vec(&store.load(base.id)?.1)?,
        serde_json::to_vec(&old)?
    );
    assert_eq!(
        serde_json::to_vec(&store.restore(edited.id, &old)?.timeline)?,
        serde_json::to_vec(&current)?
    );
    let merge = MergePlan::compare(Some(&old), &old, &current)?;
    assert!(merge
        .rows()
        .iter()
        .any(|r| r.key == MergeKey::Other && r.status == MergeStatus::Unsupported));
    assert!(merge.apply(&old, &[MergeKey::Other]).is_err());
    let recovery = RecoveryStore::for_project(&project)?;
    recovery.snapshot_anchored(&anchor, &current)?;
    let found = recovery.review(false)?.context("reviewed path recovery")?;
    assert!(recovery.recheck(&found)?);
    assert_eq!(
        serde_json::to_vec(&found.timeline)?,
        serde_json::to_vec(&current)?
    );
    assert_eq!(fs::read(&project)?, old_wire);

    let no_cancel = AtomicBool::new(false);
    let dst = dir.path().join("Portable initial");
    let receipt = write_portable_copy(&current, &dst, &no_cancel)?;
    assert_eq!(
        receipt.assets, 2,
        "two V1 references share one copied original"
    );
    assert_eq!(
        receipt.bytes,
        (VIDEO_INPUT.len() + AUDIO_INPUT.len()) as u64
    );
    assert_eq!(verify_portable_copy(&dst, &no_cancel)?, receipt);
    assert!(write_portable_copy(&current, &dst, &no_cancel).is_err());
    let packed_wire = fs::read(&receipt.project_file)?;
    let packed: Value = serde_json::from_slice(&packed_wire)?;
    assert_eq!(packed["version"], 13);
    let moved = dir.path().join("New parent");
    fs::create_dir(&moved)?;
    let moved = moved.join("Relocated portable");
    fs::rename(&dst, &moved)?;
    let original_v = &old.base.clips[0].media.path;
    let original_a = &old.audio[0].path;
    fs::rename(original_v, original_v.with_extension("withheld"))?;
    fs::rename(original_a, original_a.with_extension("withheld"))?;
    assert!(!original_v.exists() && !original_a.exists());
    let relocated = verify_portable_copy(&moved, &no_cancel)?;
    assert_eq!(fs::read(&relocated.project_file)?, packed_wire);
    let mut reopened = Timeline::load(&relocated.project_file)?;
    assert_eq!(
        bits(&reopened.temporal_strokes_for(clip)[1].points),
        bits(&variants[2])
    );
    assert_eq!(
        reopened.base.clips[0].media.path,
        reopened.base.clips[1].media.path
    );
    for item in &reopened.base.clips {
        assert!(item.media.path.starts_with(moved.join("media")));
        assert_eq!(fs::read(&item.media.path)?, VIDEO_INPUT);
    }
    assert!(reopened.audio[0].path.starts_with(moved.join("media")));
    assert_eq!(fs::read(&reopened.audio[0].path)?, AUDIO_INPUT);
    // Aside from exactly the expected locator changes, every field agrees
    // with the active project, including ordered serialized point bits.
    for (new, before) in reopened.base.clips.iter_mut().zip(&current.base.clips) {
        new.media.path.clone_from(&before.media.path);
    }
    reopened.audio[0].path.clone_from(&current.audio[0].path);
    assert_eq!(
        serde_json::to_vec(&reopened)?,
        serde_json::to_vec(&current)?
    );
    assert_eq!(fs::read(&project)?, old_wire);
    Ok(())
}

#[test]
fn bad_points_wrong_owner_and_v1_edit_lock_do_not_publish_changes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut old, clip, _) = stroked_cut(dir.path())?;
    let project = dir.path().join("Original.kadrs");
    old.save(&project)?;
    let saved = fs::read(&project)?;
    let frozen = serde_json::to_vec(&old)?;
    for bad in [
        vec![],
        vec![point(0.25, 0.5); 65],
        vec![point(f32::NAN, 0.5)],
        vec![point(0.5, f32::INFINITY)],
        vec![point(-0.01, 0.5)],
        vec![point(0.5, 1.01)],
    ] {
        let candidate = batch(&old, clip, 1, bad);
        assert!(old.set_temporal_strokes(clip, candidate).is_err());
        assert_eq!(serde_json::to_vec(&old)?, frozen);
    }
    let existing = old.temporal_strokes_for(clip).to_vec();
    assert!(old.set_temporal_strokes(u64::MAX, existing).is_err());
    assert_eq!(serde_json::to_vec(&old)?, frozen);
    old.set_edit_lock(Lane::V1, true)?;
    let locked = serde_json::to_vec(&old)?;
    let mut points = old.temporal_strokes_for(clip)[1].points.clone();
    points[1] = point(0.5, 0.5);
    let error = change_points(&old, clip, 1, points).unwrap_err();
    assert!(format!("{error:#}").contains("V1 заблокирована"));
    assert_eq!(serde_json::to_vec(&old)?, locked);
    assert_eq!(fs::read(&project)?, saved);
    Ok(())
}

#[test]
fn exact_echo_static_and_ramp_keep_their_preexisting_project_versions_and_clock() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (bare, clip, _) = plain_cut(dir.path())?;
    for (version, end_mix) in [(52, None), (54, Some(325))] {
        let mut cut = bare.clone();
        let (start_ms, end_ms) = frame_echo_frame_shadow_with_ramp(24, 9, 21, 2, 725, end_mix)?;
        let original_mode = TemporalMode::FrameEcho {
            fps: 24,
            start_frame: 9,
            end_frame: 21,
            delay_frames: 2,
            mix_permille: 725,
            mix_end_permille: end_mix,
        };
        let original = TemporalStroke {
            id: 4,
            start_ms,
            end_ms,
            mode: original_mode,
            points: vec![point(0.2, 0.3), point(0.45, 0.55), point(0.7, 0.6)],
            radius: 0.08,
            feather: 0.4,
            strength: 0.75,
        };
        cut.set_temporal_strokes(clip, vec![original.clone()])?;
        let mut new = original.points.clone();
        new[1] = point(0.5, 0.6);
        let edited = change_points(&cut, clip, 0, new.clone())?;
        exact_rest_of_timeline(&cut, &edited, clip, 0)?;
        for (stage, cut, points) in [("before", &cut, &original.points), ("after", &edited, &new)] {
            let location = dir.path().join(format!("Echo {version} {stage}.kadrs"));
            cut.save(&location)?;
            let raw = fs::read(&location)?;
            let wire: Value = serde_json::from_slice(&raw)?;
            assert_eq!(wire["version"], version);
            let mode =
                &wire["timeline"]["temporal_strokes"][clip.to_string()][0]["mode"]["FrameEcho"];
            assert_eq!(mode["fps"], 24);
            assert_eq!(mode["start_frame"], 9);
            assert_eq!(mode["end_frame"], 21);
            assert_eq!(mode["delay_frames"], 2);
            assert_eq!(mode["mix_permille"], 725);
            assert_eq!(
                mode.get("mix_end_permille").and_then(Value::as_u64),
                end_mix.map(u64::from)
            );
            assert_eq!(mode.get("mix_end_permille").is_some(), end_mix.is_some());
            let loaded = Timeline::load(&location)?;
            assert_eq!(
                bits(&loaded.temporal_strokes_for(clip)[0].points),
                bits(points)
            );
            assert_eq!(loaded.temporal_strokes_for(clip)[0].mode, original_mode);
            assert_eq!(serde_json::to_vec(&loaded)?, serde_json::to_vec(cut)?);
            loaded.save(&location)?;
            assert_eq!(fs::read(&location)?, raw);
        }
    }
    Ok(())
}
