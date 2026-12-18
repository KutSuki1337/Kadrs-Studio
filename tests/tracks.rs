use kadrs::effects::{Ease, Keyframe, VisualFx};
use kadrs::model::Media;
use kadrs::timeline::{
    AudioClip, Overlay, Timeline, Title, TrackKind, TransitionKind, MAX_TRACKS_PER_KIND,
    MAX_TRACK_NAME_CHARS,
};
use serde_json::json;
use std::fs;

fn media(file: &str, duration_ms: u64) -> Media {
    Media {
        path: std::env::current_dir().unwrap().join(file),
        duration_ms,
        has_audio: true,
    }
}

fn overlay(id: u64, start_ms: u64, duration_ms: u64) -> Overlay {
    Overlay {
        id,
        media: media("overlay.mp4", duration_ms),
        start_ms,
        in_ms: 0,
        out_ms: duration_ms,
        x: 0.1,
        y: 0.3,
        width: 0.5,
        opacity: 0.9,
    }
}

fn audio(id: u64, track: u8, start_ms: u64, duration_ms: u64) -> AudioClip {
    AudioClip {
        id,
        path: media("sound.m4a", duration_ms).path,
        start_ms,
        source_duration_ms: duration_ms,
        in_ms: 0,
        out_ms: duration_ms,
        track,
        gain: 1.0,
    }
}

fn title(id: u64, start_ms: u64, end_ms: u64) -> Title {
    Title {
        id,
        text: "Title".into(),
        start_ms,
        end_ms,
        x: 0.1,
        y: 0.1,
        size: 0.05,
        color: [20, 200, 190],
    }
}

#[test]
fn dynamic_tracks_have_stable_order_and_enforce_caps_and_names() {
    let mut timeline = Timeline::default();
    assert_eq!(
        timeline
            .tracks(TrackKind::Video)
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        vec![0]
    );
    assert_eq!(
        timeline
            .tracks(TrackKind::Audio)
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        vec![0, 1]
    );
    assert!(timeline.remove_track(TrackKind::Video, 0).is_err());
    for kind in [TrackKind::Video, TrackKind::Audio] {
        let start = timeline.tracks(kind).len();
        for n in start..MAX_TRACKS_PER_KIND {
            let id = timeline.add_track(kind, format!(" Track {n} ")).unwrap();
            assert_eq!(usize::from(id), n);
            assert_eq!(timeline.tracks(kind)[n].name, format!("Track {n}"));
            assert!(timeline.is_track_enabled(kind, id));
        }
        assert!(timeline.add_track(kind, "over cap".into()).is_err());
        assert!(timeline.rename_track(kind, 5, "  ".into()).is_err());
        assert!(timeline
            .rename_track(kind, 5, "line\nbreak".into())
            .is_err());
        assert!(timeline
            .rename_track(kind, 5, "é".repeat(MAX_TRACK_NAME_CHARS + 1))
            .is_err());
        timeline.rename_track(kind, 5, "Фон 🎬".into()).unwrap();
        assert_eq!(timeline.tracks(kind)[5].name, "Фон 🎬");
        timeline.remove_track(kind, 5).unwrap();
        let id = timeline.add_track(kind, "Replacement".into()).unwrap();
        assert_eq!(id, 5);
        assert_eq!(timeline.tracks(kind).last().unwrap().id, id);
    }
    assert_eq!(timeline.tracks(TrackKind::Video).len(), 16);
    assert_eq!(timeline.tracks(TrackKind::Audio).len(), 16);
    assert!(!timeline.is_track_enabled(TrackKind::Video, 42));
    assert!(timeline
        .set_track_enabled(TrackKind::Audio, 42, true)
        .is_err());
    timeline.validate().unwrap();
}

#[test]
fn enabled_layers_follow_lane_order_not_clip_order_or_reused_id() {
    let mut timeline = Timeline::default();
    let v2 = 0;
    let v3 = timeline
        .add_track(TrackKind::Video, "Middle".into())
        .unwrap();
    let v4 = timeline.add_track(TrackKind::Video, "Top".into()).unwrap();
    timeline.remove_track(TrackKind::Video, v3).unwrap();
    let top = timeline
        .add_track(TrackKind::Video, "Really top".into())
        .unwrap();
    assert_eq!(top, v3);
    for id in [42, 30, 50, 20, 21] {
        timeline.overlays.push(overlay(id, 0, 200));
    }
    timeline.set_overlay_track(42, top).unwrap();
    timeline.set_overlay_track(50, v4).unwrap();
    timeline.set_overlay_track(20, v2).unwrap();
    timeline.set_overlay_track(21, top).unwrap();
    assert_eq!(timeline.overlay_track(30), v2);
    assert!(timeline.set_overlay_track(99, v2).is_err());
    assert!(timeline.set_overlay_track(42, 77).is_err());

    let ids = |t: &Timeline| {
        t.composite_overlays()
            .into_iter()
            .map(|clip| clip.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&timeline), vec![30, 20, 50, 42, 21]);
    timeline
        .set_track_enabled(TrackKind::Video, top, false)
        .unwrap();
    assert_eq!(ids(&timeline), vec![30, 20, 50]);
    timeline
        .set_track_enabled(TrackKind::Video, v2, false)
        .unwrap();
    assert_eq!(ids(&timeline), vec![50]);
    assert!(timeline.remove_track(TrackKind::Video, v2).is_err());
    assert!(timeline.remove_track(TrackKind::Video, top).is_err());
    assert_eq!(timeline.duration_ms(), 200);
    timeline.validate().unwrap();
}

#[test]
fn empty_lane_removal_and_mute_preserve_items_and_ripple_v1() {
    let mut timeline = Timeline::default();
    let left = timeline.append_video(media("first.mp4", 1_000)).unwrap();
    let right = timeline.append_video(media("second.mp4", 1_000)).unwrap();
    timeline
        .set_transition(left, Some((TransitionKind::Dissolve, 300)))
        .unwrap();
    let spans = timeline.video_spans();
    let video = timeline
        .add_track(TrackKind::Video, "B-roll".into())
        .unwrap();
    let sound = timeline.add_track(TrackKind::Audio, "SFX".into()).unwrap();
    timeline.overlays.push(overlay(40, 2_500, 300));
    timeline.set_overlay_track(40, video).unwrap();
    timeline.audio.push(audio(41, sound, 3_000, 500));
    timeline
        .set_track_enabled(TrackKind::Audio, sound, false)
        .unwrap();
    assert!(!timeline.is_track_enabled(TrackKind::Audio, sound));
    assert!(timeline.remove_track(TrackKind::Audio, sound).is_err());
    timeline
        .set_track_enabled(TrackKind::Video, video, false)
        .unwrap();
    assert_eq!(timeline.video_spans(), spans);
    assert_eq!(timeline.base.clips[1].id, right);
    assert_eq!(timeline.duration_ms(), 3_500);
    assert!(timeline.composite_overlays().is_empty());

    timeline.remove_track(TrackKind::Video, 0).unwrap();
    assert_eq!(timeline.overlay_track(9_000), video);
    assert_eq!(timeline.overlay_track(40), video);
    timeline.audio.clear();
    timeline.remove_track(TrackKind::Audio, sound).unwrap();
    timeline.validate().unwrap();
}

#[test]
fn snapping_uses_both_ends_other_items_and_playhead_with_stable_ties() {
    let mut timeline = Timeline::default();
    timeline.append_video(media("first.mp4", 1_000)).unwrap();
    timeline.audio.push(audio(20, 1, 1_200, 400));
    timeline.overlays.push(overlay(21, 1_800, 400));
    timeline.titles.push(title(22, 2_600, 3_000));
    timeline
        .set_track_enabled(TrackKind::Audio, 1, false)
        .unwrap();
    assert_eq!(timeline.snap_start(990, 100, None, 3_500, 15), 1_000);
    assert_eq!(timeline.snap_start(1_098, 100, None, 3_500, 5), 1_100);
    assert_eq!(timeline.snap_start(1_701, 0, None, 3_500, 100), 1_800);
    assert_eq!(timeline.snap_start(1_700, 0, None, 3_500, 100), 1_600);
    assert_eq!(timeline.snap_start(1_801, 400, None, 3_500, 10), 1_800);
    assert_eq!(timeline.snap_start(1_801, 400, Some(21), 3_500, 10), 1_801);
    assert_eq!(timeline.snap_start(2_595, 200, None, 3_500, 5), 2_600);
    assert_eq!(timeline.snap_start(3_396, 100, None, 3_500, 5), 3_400);
    assert_eq!(timeline.snap_start(5, 800, None, 3_500, 5), 0);
    assert_eq!(timeline.snap_start(5, 800, None, 3_500, 4), 5);
    assert_eq!(
        timeline.snap_start(u64::MAX, 700, None, 3_500, 20),
        u64::MAX - 700
    );
    let left = timeline.base.clips[0].id;
    timeline.append_video(media("second.mp4", 1_000)).unwrap();
    timeline
        .set_transition(left, Some((TransitionKind::Dissolve, 300)))
        .unwrap();
    assert_eq!(timeline.snap_start(705, 30, None, 3_500, 5), 700);
}

#[test]
fn stale_visual_metadata_is_repaired_and_clip_local_keys_preserve_the_boundary() {
    let mut timeline = Timeline::default();
    let video = timeline
        .add_track(TrackKind::Video, "Motion".into())
        .unwrap();
    timeline.overlays.push(overlay(100, 0, 800));
    timeline.set_overlay_track(100, video).unwrap();
    let key = |at_ms, opacity| Keyframe {
        at_ms,
        x: 0.1,
        y: 0.2,
        opacity,
        ease: Ease::Linear,
    };
    let fx = VisualFx {
        keys: vec![key(0, 1.0), key(500, 0.7), key(800, 0.0)],
        ..VisualFx::default()
    };
    timeline.visual_fx.insert(100, fx);
    timeline.validate().unwrap();
    timeline.overlays[0].in_ms = 300;
    assert!(timeline.validate().is_err());
    timeline.repair_tracks_fx();
    let keys = &timeline.visual_fx.get(&100).unwrap().keys;
    assert_eq!(
        keys.iter().map(|key| key.at_ms).collect::<Vec<_>>(),
        vec![0, 500]
    );
    assert_eq!(timeline.overlay_track(100), video);
    timeline.validate().unwrap();

    timeline.overlays.clear();
    assert!(timeline.validate().is_err());
    timeline.repair_tracks_fx();
    assert!(timeline.overlay_tracks.is_empty());
    assert!(timeline.visual_fx.is_empty());
    timeline.validate().unwrap();
}

#[test]
fn validation_rejects_dangling_lanes_and_effects_on_non_overlay_items() {
    let mut timeline = Timeline::default();
    let base_id = timeline.append_video(media("clip.mp4", 400)).unwrap();
    timeline.overlays.push(overlay(10, 0, 100));
    timeline.audio.push(audio(11, 99, 0, 100));
    assert!(timeline.validate().is_err());
    timeline.audio[0].track = 0;
    timeline.overlay_tracks.insert(10, 99);
    assert!(timeline.validate().is_err());
    timeline.overlay_tracks.clear();
    timeline.visual_fx.insert(base_id, VisualFx::default());
    assert!(timeline.validate().is_err());
    timeline.visual_fx.clear();
    timeline.video_tracks.push(timeline.video_tracks[0].clone());
    assert!(timeline.validate().is_err());
    timeline.video_tracks.clear();
    assert!(timeline.validate().is_err());
}

#[test]
fn v2_persists_unmodified_and_migrates_to_v7_tracks_and_effect_fields() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("v2.kadrs");
    let new = dir.path().join("v6.kadrs");
    let mut original = Timeline::default();
    original.append_video(media("source.mp4", 1_100)).unwrap();
    original.overlays.push(overlay(10, 200, 300));
    original.audio.push(audio(11, 1, 100, 200));
    let bytes = serde_json::to_vec(&json!({
        "version": 2,
        "timeline": {
            "base": original.base,
            "overlays": original.overlays,
            "audio": original.audio,
        }
    }))
    .unwrap();
    fs::write(&old, &bytes).unwrap();

    let mut migrated = Timeline::load(&old).unwrap();
    assert_eq!(migrated, original);
    assert_eq!(migrated.overlay_track(10), 0);
    assert!(migrated.is_track_enabled(TrackKind::Audio, 1));
    assert_eq!(fs::read(&old).unwrap(), bytes);

    let video = migrated
        .add_track(TrackKind::Video, "Боевой фон".into())
        .unwrap();
    let music = migrated
        .add_track(TrackKind::Audio, "Музыка".into())
        .unwrap();
    migrated.set_overlay_track(10, video).unwrap();
    migrated.audio[0].track = music;
    migrated
        .set_track_enabled(TrackKind::Video, video, false)
        .unwrap();
    migrated.visual_fx.insert(10, VisualFx::default());
    migrated.save(&new).unwrap();

    let v7: serde_json::Value = serde_json::from_slice(&fs::read(&new).unwrap()).unwrap();
    assert_eq!(v7["version"], 10);
    assert_eq!(v7["timeline"]["overlay_tracks"]["10"], video);
    assert_eq!(v7["timeline"]["video_tracks"][1]["enabled"], false);
    assert!(v7["timeline"]["visual_fx"].get("10").is_some());
    assert_eq!(Timeline::load(&new).unwrap(), migrated);
}
