use kadrs::effects::VisualFx;
use kadrs::model::Media;
use kadrs::timeline::{AudioClip, Overlay, Timeline, TrackKind, TransitionKind};
use kadrs::transform::{TransformFx, TransformKey};
use serde_json::json;
use std::fs;

fn media(file: &str, duration_ms: u64) -> Media {
    Media {
        path: std::env::current_dir().unwrap().join(file),
        duration_ms,
        has_audio: true,
    }
}

fn base(lengths: &[u64]) -> (Timeline, Vec<u64>) {
    let mut timeline = Timeline::default();
    let ids = lengths
        .iter()
        .enumerate()
        .map(|(i, &duration)| {
            timeline
                .append_video(media(&format!("v{i}.mp4"), duration))
                .unwrap()
        })
        .collect();
    (timeline, ids)
}

fn overlay(id: u64, duration_ms: u64) -> Overlay {
    Overlay {
        id,
        media: media("extra-video.mp4", duration_ms),
        start_ms: 0,
        in_ms: 0,
        out_ms: duration_ms,
        x: 0.1,
        y: 0.1,
        width: 0.4,
        opacity: 0.8,
    }
}

fn spans(timeline: &Timeline) -> Vec<(u64, u64)> {
    timeline
        .video_spans()
        .into_iter()
        .map(|s| (s.start_ms, s.end_ms))
        .collect()
}

#[test]
fn v1_gap_insertion_slides_between_neighbors_without_moving_other_clips() {
    let (mut timeline, ids) = base(&[1_000, 1_000, 500]);
    let [a, b, c] = ids.try_into().unwrap();
    timeline.set_gap_before(a, 500).unwrap();
    timeline.set_gap_before(b, 500).unwrap();
    timeline.set_gap_before(c, 500).unwrap();
    assert_eq!(
        spans(&timeline),
        vec![(500, 1_500), (2_000, 3_000), (3_500, 4_000)]
    );
    assert_eq!(timeline.duration_ms(), 4_000);
    assert_eq!(timeline.snap_start(2_006, 50, None, 7_000, 10), 2_000);

    let mut layer = overlay(20, 200);
    layer.start_ms = 1_780;
    timeline.overlays.push(layer);
    timeline.move_primary(b, 2_100).unwrap();
    assert_eq!(
        spans(&timeline),
        vec![(500, 1_500), (2_100, 3_100), (3_500, 4_000)]
    );
    assert_eq!((timeline.gap_before(b), timeline.gap_before(c)), (600, 400));
    assert_eq!(timeline.overlays[0].start_ms, 1_780);
    let unchanged = timeline.clone();
    assert!(timeline.move_primary(b, 1_499).is_err());
    assert!(timeline.move_primary(b, 2_501).is_err());
    assert!(timeline.move_primary(999, 0).is_err());
    assert_eq!(timeline, unchanged);

    timeline.move_primary(b, 1_500).unwrap();
    assert_eq!(timeline.gap_before(b), 0);
    assert!(!timeline.v1_gaps.contains_key(&b));
    assert_eq!(timeline.gap_before(c), 1_000);
    timeline.move_primary(a, 0).unwrap();
    assert_eq!(
        spans(&timeline),
        vec![(0, 1_000), (1_500, 2_500), (3_500, 4_000)]
    );
    assert_eq!(timeline.gap_before(b), 500);
    timeline.move_primary(c, 4_200).unwrap();
    assert_eq!(timeline.gap_before(c), 1_700);
    assert_eq!(timeline.duration_ms(), 4_700);
    timeline.validate().unwrap();
}

#[test]
fn gaps_and_transitions_cannot_share_a_seam_or_be_broken_by_sliding() {
    let (mut timeline, ids) = base(&[1_000, 1_000, 1_000]);
    let [a, b, c] = ids.try_into().unwrap();
    timeline.set_gap_before(a, 500).unwrap();
    timeline.set_gap_before(c, 200).unwrap();
    timeline
        .set_transition(a, Some((TransitionKind::Dissolve, 300)))
        .unwrap();
    assert_eq!(
        spans(&timeline),
        vec![(500, 1_500), (1_200, 2_200), (2_400, 3_400)]
    );
    assert_eq!(timeline.duration_ms(), 3_400);
    assert_eq!(timeline.max_transition_ms(b), None);
    let unchanged = timeline.clone();
    assert!(timeline.set_gap_before(b, 1).is_err());
    assert!(timeline
        .set_transition(b, Some((TransitionKind::SlideLeft, 200)))
        .is_err());
    assert!(timeline.move_primary(a, 450).is_err());
    assert!(timeline.move_primary(b, 1_300).is_err());
    timeline.move_primary(b, 1_200).unwrap(); // Harmless no-op.
    assert_eq!(timeline, unchanged);

    timeline.set_transition(a, None).unwrap();
    timeline.set_gap_before(b, 250).unwrap();
    assert_eq!(
        spans(&timeline),
        vec![(500, 1_500), (1_750, 2_750), (2_950, 3_950)]
    );
    timeline.set_gap_before(b, 0).unwrap();
    timeline
        .set_transition(a, Some((TransitionKind::WipeLeft, 100)))
        .unwrap();
    timeline.validate().unwrap();
}

#[test]
fn split_and_ripple_reorder_keep_gaps_bound_to_clip_ids_and_repair_deletions() {
    let (mut timeline, ids) = base(&[1_000, 1_000, 600]);
    let [a, b, c] = ids.try_into().unwrap();
    timeline.set_gap_before(a, 200).unwrap();
    timeline.set_gap_before(b, 500).unwrap();
    timeline.set_gap_before(c, 100).unwrap();
    let right = timeline.split_video(0, 500).unwrap();
    assert_eq!(timeline.gap_before(a), 200);
    assert_eq!(timeline.gap_before(right), 0);
    assert_eq!(timeline.duration_ms(), 3_400);

    timeline.base.move_clip(3, 0).unwrap();
    timeline.repair_transitions();
    assert_eq!(
        timeline
            .base
            .clips
            .iter()
            .map(|clip| clip.id)
            .collect::<Vec<_>>(),
        vec![c, a, right, b]
    );
    assert_eq!(
        spans(&timeline),
        vec![(100, 700), (900, 1_400), (1_400, 1_900), (2_400, 3_400)]
    );
    timeline.base.remove(3).unwrap();
    assert!(timeline.validate().is_err());
    timeline.repair_transitions();
    assert!(!timeline.v1_gaps.contains_key(&b));
    assert_eq!(timeline.duration_ms(), 1_900);
    timeline.validate().unwrap();

    // A clip whose highest ID gets reused should not transfer its old gap.
    let old = timeline.append_video(media("old.mp4", 100)).unwrap();
    timeline.set_gap_before(old, 25).unwrap();
    timeline.base.remove(3).unwrap();
    let fresh = timeline.append_video(media("new.mp4", 125)).unwrap();
    assert_eq!(old, fresh);
    assert_eq!(timeline.gap_before(fresh), 0);
    timeline.validate().unwrap();
}

#[test]
fn ripple_reorder_clears_a_previous_transition_if_new_right_has_a_gap() {
    let (mut timeline, ids) = base(&[1_000, 1_000, 1_000]);
    let [a, _b, c] = ids.try_into().unwrap();
    timeline
        .set_transition(a, Some((TransitionKind::DipToBlack, 100)))
        .unwrap();
    timeline.set_gap_before(c, 350).unwrap();
    timeline.base.move_clip(2, 1).unwrap();
    assert!(timeline.validate().is_err());
    timeline.repair_transitions();
    assert!(timeline.transitions.is_empty());
    assert_eq!(timeline.gap_before(c), 350);
    assert_eq!(
        spans(&timeline),
        vec![(0, 1_000), (1_350, 2_350), (2_350, 3_350)]
    );
    timeline.validate().unwrap();
}

#[test]
fn excessive_gaps_and_loss_of_overlap_cannot_overflow_or_partially_edit() {
    let (mut timeline, ids) = base(&[1_000, 1_000]);
    let [a, b] = ids.try_into().unwrap();
    timeline
        .set_transition(a, Some((TransitionKind::Dissolve, 300)))
        .unwrap();
    timeline.set_gap_before(a, u64::MAX - 1_700).unwrap();
    assert_eq!(timeline.duration_ms(), u64::MAX);
    assert_eq!(timeline.video_spans()[1].end_ms, u64::MAX);
    let unchanged = timeline.clone();
    assert!(timeline.set_gap_before(a, u64::MAX - 1_699).is_err());
    assert!(timeline.set_transition(a, None).is_err());
    assert!(timeline.split_video(0, 800).is_err());
    assert!(timeline.append_video(media("overflow.mp4", 1)).is_err());
    assert!(timeline.set_gap_before(b, 5).is_err());
    assert_eq!(timeline, unchanged);

    let (mut timeline, ids) = base(&[100]);
    assert!(timeline.move_primary(ids[0], u64::MAX - 99).is_err());
    assert_eq!(spans(&timeline), vec![(0, 100)]);
}

#[test]
fn reordering_tracks_changes_compositing_not_assignments() {
    let mut timeline = Timeline::default();
    let top = timeline.add_track(TrackKind::Video, "Top".into()).unwrap();
    let middle = timeline
        .add_track(TrackKind::Video, "Middle".into())
        .unwrap();
    timeline.overlays.push(overlay(30, 200));
    timeline.overlays.push(overlay(40, 200));
    timeline.overlays.push(overlay(50, 200));
    timeline.set_overlay_track(40, middle).unwrap();
    timeline.set_overlay_track(50, top).unwrap();
    let stack = |t: &Timeline| {
        t.composite_overlays()
            .into_iter()
            .map(|clip| clip.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(stack(&timeline), vec![30, 50, 40]);
    timeline.reorder_track(TrackKind::Video, 0, 0).unwrap();
    assert!(!timeline.overlay_tracks.contains_key(&30));
    timeline.reorder_track(TrackKind::Video, 0, 2).unwrap();
    assert_eq!(stack(&timeline), vec![50, 40, 30]);
    assert_eq!(timeline.overlay_tracks.get(&30), Some(&0));
    assert_eq!(timeline.overlay_track(40), middle);
    assert_eq!(timeline.overlay_track(50), top);

    timeline.audio.push(AudioClip {
        id: 60,
        path: media("music.mp3", 100).path,
        source_duration_ms: 100,
        in_ms: 0,
        out_ms: 100,
        start_ms: 20,
        gain: 1.0,
        track: 0,
    });
    let old_audio = timeline.audio[0].clone();
    timeline.reorder_track(TrackKind::Audio, 1, 0).unwrap();
    assert_eq!(timeline.audio_tracks[0].id, 1);
    assert_eq!(timeline.audio[0], old_audio);
    assert!(timeline.reorder_track(TrackKind::Audio, 1, 2).is_err());
    assert!(timeline.reorder_track(TrackKind::Audio, 99, 0).is_err());
    timeline.validate().unwrap();
}

#[test]
fn transform_fx_is_overlay_only_and_repairs_out_of_range_keys_and_deletions() {
    let (mut timeline, ids) = base(&[500]);
    timeline.overlays.push(overlay(20, 500));
    let fx = TransformFx {
        keys: vec![
            TransformKey::default(),
            TransformKey {
                at_ms: 250,
                scale: 1.2,
                ..TransformKey::default()
            },
            TransformKey {
                at_ms: 500,
                rotation_deg: 15.0,
                ..TransformKey::default()
            },
        ],
    };
    timeline.transform_fx.insert(ids[0], fx.clone());
    assert!(timeline.validate().is_err());
    timeline.repair_tracks_fx();
    assert!(timeline.transform_fx.is_empty());
    timeline.transform_fx.insert(20, fx);
    timeline.validate().unwrap();

    timeline.overlays[0].out_ms = 250;
    assert!(timeline.validate().is_err());
    timeline.repair_tracks_fx();
    assert_eq!(
        timeline.transform_fx[&20]
            .keys
            .iter()
            .map(|key| key.at_ms)
            .collect::<Vec<_>>(),
        vec![0, 250]
    );
    timeline.validate().unwrap();
    timeline.overlays.clear();
    timeline.repair_tracks_fx();
    assert!(timeline.transform_fx.is_empty());
    timeline.validate().unwrap();
}

#[test]
fn v3_migrates_non_destructively_and_v7_roundtrips_gaps_and_transforms() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("v3.kadrs");
    let new = dir.path().join("v6.kadrs");
    let (mut original, ids) = base(&[350, 450]);
    let track = original.add_track(TrackKind::Video, "FX".into()).unwrap();
    original.overlays.push(overlay(20, 150));
    original.set_overlay_track(20, track).unwrap();
    original.visual_fx.insert(20, VisualFx::default());

    let mut v3 = json!({"version":3,"timeline":original});
    let object = v3["timeline"].as_object_mut().unwrap();
    object.remove("v1_gaps");
    object.remove("transform_fx");
    let bytes = serde_json::to_vec(&v3).unwrap();
    fs::write(&old, &bytes).unwrap();
    let mut loaded = Timeline::load(&old).unwrap();
    assert_eq!(loaded, original);
    assert!(loaded.v1_gaps.is_empty());
    assert!(loaded.transform_fx.is_empty());
    assert_eq!(fs::read(&old).unwrap(), bytes);

    loaded.set_gap_before(ids[0], 300).unwrap();
    loaded.set_gap_before(ids[1], 350).unwrap();
    loaded.transform_fx.insert(
        20,
        TransformFx {
            keys: vec![TransformKey {
                scale: 1.8,
                ..TransformKey::default()
            }],
        },
    );
    loaded.save(&new).unwrap();
    let data: serde_json::Value = serde_json::from_slice(&fs::read(&new).unwrap()).unwrap();
    assert_eq!(data["version"], 10);
    assert_eq!(data["timeline"]["v1_gaps"][ids[0].to_string()], 300);
    assert_eq!(
        data["timeline"]["transform_fx"]["20"]["keys"][0]["at_ms"],
        0
    );
    assert_eq!(Timeline::load(&new).unwrap(), loaded);
}
