use kadrs::grade::ColorGrade;
use kadrs::model::Media;
use kadrs::motion_blur::{BlurQuality, MotionBlur};
use kadrs::speed_curve::{CurveEase, SpeedCurve, SpeedKey};
use kadrs::timeline::{Overlay, Timeline};
use serde_json::json;
use std::fs;

fn media(file: &str, duration_ms: u64) -> Media {
    Media {
        path: std::env::current_dir().unwrap().join(file),
        duration_ms,
        has_audio: true,
    }
}

fn base() -> (Timeline, u64) {
    let mut timeline = Timeline::default();
    let id = timeline.append_video(media("v1.mp4", 1_000)).unwrap();
    (timeline, id)
}

fn overlay(id: u64) -> Overlay {
    Overlay {
        id,
        media: media("layer.mp4", 450),
        start_ms: 425,
        in_ms: 0,
        out_ms: 450,
        x: 0.1,
        y: 0.2,
        width: 0.4,
        opacity: 0.85,
    }
}

fn active() -> MotionBlur {
    MotionBlur {
        amount: 80,
        shutter_degrees: 220,
        quality: BlurQuality::High,
    }
}

#[test]
fn defaults_and_boundaries_are_explicit() {
    let default = MotionBlur::default();
    assert_eq!(
        default,
        MotionBlur {
            amount: 0,
            shutter_degrees: 180,
            quality: BlurQuality::Balanced
        }
    );
    assert!(!default.is_active());
    default.validate().unwrap();
    for quality in [BlurQuality::Fast, BlurQuality::Balanced, BlurQuality::High] {
        let minimum = MotionBlur {
            amount: 1,
            shutter_degrees: 1,
            quality,
        };
        let maximum = MotionBlur {
            amount: 100,
            shutter_degrees: 360,
            quality,
        };
        minimum.validate().unwrap();
        maximum.validate().unwrap();
        assert!(minimum.is_active());
        assert!(maximum.is_active());
    }
    for bad in [
        MotionBlur {
            amount: 101,
            ..default
        },
        MotionBlur {
            shutter_degrees: 0,
            ..default
        },
        MotionBlur {
            shutter_degrees: 361,
            ..default
        },
    ] {
        assert!(bad.validate().is_err());
    }
}

#[test]
fn setting_is_v1_only_and_never_toggles_the_legacy_motion_trail() {
    let (mut timeline, id) = base();
    timeline.base.clips[0].blur_frames = 4;
    timeline.overlays.push(overlay(30));
    let spans = timeline.video_spans();
    let duration = timeline.duration_ms();
    timeline.set_motion_blur(id, Some(active())).unwrap();
    assert_eq!(timeline.motion_blur(id), Some(&active()));
    assert_eq!(timeline.base.clips[0].blur_frames, 4);
    assert_eq!(timeline.video_spans(), spans);
    assert_eq!(timeline.duration_ms(), duration);
    let unchanged = timeline.clone();

    assert!(timeline.set_motion_blur(30, Some(active())).is_err());
    assert!(timeline.set_motion_blur(999, None).is_err());
    assert!(timeline
        .set_motion_blur(
            id,
            Some(MotionBlur {
                amount: 101,
                ..active()
            })
        )
        .is_err());
    assert!(timeline
        .set_motion_blur(
            id,
            Some(MotionBlur {
                amount: 0,
                shutter_degrees: 0,
                ..active()
            })
        )
        .is_err());
    assert_eq!(timeline, unchanged);
    timeline.validate().unwrap();

    timeline
        .set_motion_blur(id, Some(MotionBlur::default()))
        .unwrap();
    assert!(!timeline.motion_blurs.contains_key(&id));
    assert!(timeline.motion_blur(id).is_none());
    timeline.set_motion_blur(id, Some(active())).unwrap();
    timeline.set_motion_blur(id, None).unwrap();
    assert!(timeline.motion_blurs.is_empty());
    assert_eq!(timeline.base.clips[0].blur_frames, 4);
    timeline.validate().unwrap();
}

#[test]
fn split_copies_settings_to_each_clip_id_and_deletion_clears_the_effect() {
    let (mut timeline, left) = base();
    timeline.base.clips[0].blur_frames = 3;
    timeline.set_motion_blur(left, Some(active())).unwrap();
    let right = timeline.split_video(0, 420).unwrap();
    assert_ne!(left, right);
    assert_eq!(timeline.motion_blur(left), Some(&active()));
    assert_eq!(timeline.motion_blur(right), Some(&active()));
    assert_eq!(timeline.base.clips[0].blur_frames, 3);
    assert_eq!(timeline.base.clips[1].blur_frames, 3);
    assert_eq!(timeline.duration_ms(), 1_000);

    let new_right = MotionBlur {
        amount: 30,
        shutter_degrees: 90,
        quality: BlurQuality::Fast,
    };
    timeline.set_motion_blur(right, Some(new_right)).unwrap();
    assert_eq!(timeline.motion_blur(left), Some(&active()));
    assert_eq!(timeline.motion_blur(right), Some(&new_right));
    timeline.base.remove(1).unwrap();
    assert!(timeline.validate().is_err());
    timeline.repair_tracks_fx();
    assert_eq!(timeline.motion_blur(left), Some(&active()));
    assert!(timeline.motion_blur(right).is_none());

    let reused = timeline
        .append_video(media("replacement.mp4", 700))
        .unwrap();
    assert_eq!(reused, right);
    assert!(timeline.motion_blur(reused).is_none());
    timeline.set_motion_blur(reused, Some(active())).unwrap();
    timeline.base.remove(1).unwrap();
    // Even if adding immediately after module-level removal, reuse is clean.
    let reused_again = timeline.append_video(media("another.mp4", 700)).unwrap();
    assert_eq!(reused_again, right);
    assert!(timeline.motion_blur(reused_again).is_none());
    timeline.validate().unwrap();
}

#[test]
fn v6_is_unchanged_and_v7_roundtrips_motion_blur_with_older_effects() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("v6.kadrs");
    let new = dir.path().join("v7.kadrs");
    let (mut original, id) = base();
    original.base.clips[0].blur_frames = 5;
    original
        .set_speed_curve(
            id,
            Some(SpeedCurve {
                keys: vec![SpeedKey {
                    source_ms: 0,
                    speed: 1.5,
                    ease: CurveEase::Hold,
                }],
            }),
        )
        .unwrap();
    original
        .set_color_grade(
            id,
            ColorGrade {
                saturation: 0.82,
                ..ColorGrade::default()
            },
        )
        .unwrap();
    let mut fixture = json!({"version":6,"timeline":original});
    fixture["timeline"]
        .as_object_mut()
        .unwrap()
        .remove("motion_blurs");
    let bytes = serde_json::to_vec(&fixture).unwrap();
    fs::write(&old, &bytes).unwrap();

    let mut migrated = Timeline::load(&old).unwrap();
    assert_eq!(migrated, original);
    assert_eq!(fs::read(&old).unwrap(), bytes);
    assert!(migrated.motion_blurs.is_empty());
    let duration = migrated.duration_ms();
    migrated.set_motion_blur(id, Some(active())).unwrap();
    assert_eq!(migrated.duration_ms(), duration);
    migrated.save(&new).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&new).unwrap()).unwrap();
    assert_eq!(saved["version"], 10);
    let settings = &saved["timeline"]["motion_blurs"][id.to_string()];
    assert_eq!(settings["amount"], 80);
    assert_eq!(settings["shutter_degrees"], 220);
    assert_eq!(settings["quality"], "High");
    assert_eq!(saved["timeline"]["base"]["clips"][0]["blur_frames"], 5);
    assert_eq!(Timeline::load(&new).unwrap(), migrated);
}

#[test]
fn hand_edited_disabled_settings_are_canonical_but_malformed_values_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let edited = dir.path().join("edited.kadrs");
    let canonical = dir.path().join("canonical.kadrs");
    let (timeline, id) = base();
    let mut fixture = json!({"version":7,"timeline":timeline});
    let key = id.to_string();
    fixture["timeline"]["motion_blurs"] = json!({});
    fixture["timeline"]["motion_blurs"][key.as_str()] = json!(MotionBlur::default());
    fs::write(&edited, serde_json::to_vec(&fixture).unwrap()).unwrap();
    let loaded = Timeline::load(&edited).unwrap();
    assert!(loaded.motion_blurs.is_empty());

    let mut raw = timeline.clone();
    raw.motion_blurs.insert(id, MotionBlur::default());
    assert!(raw.motion_blur(id).is_none());
    raw.save(&canonical).unwrap();
    assert_eq!(Timeline::load(&canonical).unwrap(), timeline);
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&canonical).unwrap()).unwrap();
    assert_eq!(saved["timeline"]["motion_blurs"], json!({}));

    fixture["timeline"]["motion_blurs"][key.as_str()]["shutter_degrees"] = json!(0);
    fs::write(&edited, serde_json::to_vec(&fixture).unwrap()).unwrap();
    let error = format!("{:#}", Timeline::load(&edited).unwrap_err());
    assert!(error.contains("shutter angle"), "{error}");

    fixture["timeline"]["motion_blurs"] = json!({"999": MotionBlur::default()});
    fs::write(&edited, serde_json::to_vec(&fixture).unwrap()).unwrap();
    let error = format!("{:#}", Timeline::load(&edited).unwrap_err());
    assert!(error.contains("missing V1 clip 999"), "{error}");
}
