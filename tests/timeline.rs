use kadrs::model::{Media, Project};
use kadrs::timeline::{
    AudioClip, Overlay, Timeline, Title, Transition, TransitionKind, VideoSpan, MAX_TITLE_CHARS,
    MAX_TRANSITION_MS,
};
use serde_json::json;
use std::fs;
use std::path::PathBuf;

fn media(name: &str, duration_ms: u64) -> Media {
    Media {
        path: std::env::current_dir().unwrap().join(name),
        duration_ms,
        has_audio: true,
    }
}

fn base(lengths: &[u64]) -> Timeline {
    let mut timeline = Timeline::default();
    for (index, &duration) in lengths.iter().enumerate() {
        timeline
            .append_video(media(&format!("source-{index}.mp4"), duration))
            .unwrap();
    }
    timeline
}

fn audio(id: u64, track: u8, start_ms: u64) -> AudioClip {
    AudioClip {
        id,
        path: media("a.mp3", 1_000).path,
        source_duration_ms: 1_000,
        in_ms: 150,
        out_ms: 750,
        start_ms,
        gain: 0.7,
        track,
    }
}

fn overlay(id: u64, start_ms: u64) -> Overlay {
    Overlay {
        id,
        media: media("overlay.mp4", 1_000),
        in_ms: 100,
        out_ms: 700,
        start_ms,
        x: 0.8,
        y: 0.1,
        width: 0.4,
        opacity: 0.75,
    }
}

fn title(id: u64, start_ms: u64, end_ms: u64) -> Title {
    Title {
        id,
        text: "Кадр % 2: \"снег\"\nЯпонский: 雪".into(),
        start_ms,
        end_ms,
        x: 0.2,
        y: 0.7,
        size: 0.1,
        color: [20, 200, 255],
    }
}

#[test]
fn active_transitions_overlap_video_spans_without_moving_independent_tracks() {
    let mut t = base(&[2_000, 2_000, 1_000]);
    let a = t.base.clips[0].id;
    let b = t.base.clips[1].id;
    t.set_transition(a, Some((TransitionKind::Dissolve, 500)))
        .unwrap();
    t.set_transition(b, Some((TransitionKind::WipeLeft, 200)))
        .unwrap();
    assert_eq!(
        t.video_spans(),
        vec![
            VideoSpan {
                index: 0,
                start_ms: 0,
                end_ms: 2_000,
            },
            VideoSpan {
                index: 1,
                start_ms: 1_500,
                end_ms: 3_500,
            },
            VideoSpan {
                index: 2,
                start_ms: 3_300,
                end_ms: 4_300,
            },
        ]
    );
    assert_eq!(t.duration_ms(), 4_300);
    t.audio.push(audio(10, 0, 5_000));
    t.audio.push(audio(11, 1, 200));
    t.audio.push(audio(12, 0, 5_100)); // Two sounds on one lane may mix.
    t.overlays.push(overlay(13, 4_500));
    t.titles.push(title(14, 6_000, 6_200));
    assert_eq!(t.duration_ms(), 6_200);
    assert_eq!(t.audio[0].duration_ms(), 600);
    assert_eq!(t.audio[0].end_ms(), 5_600);
    assert_eq!(t.overlays[0].duration_ms(), 600);
    assert_eq!(t.overlays[0].end_ms(), 5_100);
    t.validate().unwrap();
}

#[test]
fn tracks_can_exist_without_base_video_and_keep_gaps() {
    let mut t = Timeline::default();
    t.audio.push(audio(1, 0, 3_000));
    assert_eq!(t.duration_ms(), 3_600);
    t.overlays.push(overlay(2, 4_000));
    assert_eq!(t.duration_ms(), 4_600);
    t.titles.push(title(3, 10_000, 11_000));
    assert_eq!(t.duration_ms(), 11_000);
    assert!(t.video_spans().is_empty());
    t.validate().unwrap();
}

#[test]
fn reserve_one_output_frame_and_never_stack_two_transitions() {
    let mut t = base(&[1000, 102, 800]);
    let a = t.base.clips[0].id;
    let b = t.base.clips[1].id;
    let last = t.base.clips[2].id;
    assert_eq!(t.min_transition_ms(), 34);
    assert_eq!(t.max_transition_ms(a), Some(68));
    assert_eq!(t.max_transition_ms(last), None);
    assert!(t
        .set_transition(a, Some((TransitionKind::Dissolve, 33)))
        .is_err());
    assert!(t
        .set_transition(a, Some((TransitionKind::Dissolve, 69)))
        .is_err());
    assert!(t
        .set_transition(last, Some((TransitionKind::Dissolve, 34)))
        .is_err());
    assert!(t
        .set_transition(9999, Some((TransitionKind::Dissolve, 34)))
        .is_err());

    t.set_transition(a, Some((TransitionKind::DipToBlack, 34)))
        .unwrap();
    assert_eq!(t.max_transition_ms(b), Some(34));
    t.set_transition(b, Some((TransitionKind::SlideLeft, 34)))
        .unwrap();
    assert_eq!(t.video_spans()[1].start_ms, 966);
    assert_eq!(t.video_spans()[2].start_ms, 1_034);
    let unchanged = t.clone();
    assert!(t
        .set_transition(b, Some((TransitionKind::WipeLeft, 35)))
        .is_err());
    assert!(t
        .set_transition(a, Some((TransitionKind::WipeLeft, 35)))
        .is_err());
    assert_eq!(t, unchanged);
    t.validate().unwrap();

    t.set_transition(a, None).unwrap();
    t.set_transition(a, None).unwrap();
    assert_eq!(t.max_transition_ms(b), Some(68));
    assert_eq!(t.duration_ms(), 1_868);
}

#[test]
fn repair_prioritizes_earlier_seams_then_removes_orphans_and_too_short_transitions() {
    let mut t = base(&[1_000, 300, 1_000]);
    let a = t.base.clips[0].id;
    let b = t.base.clips[1].id;
    t.set_transition(b, Some((TransitionKind::SlideLeft, 100)))
        .unwrap();
    t.set_transition(a, Some((TransitionKind::WipeLeft, 100)))
        .unwrap();
    t.base.trim(1, 0, 180).unwrap();
    assert!(t.validate().is_err());
    // Preview spans use the same safe effective transitions before the caller repairs.
    let safe_spans = t.video_spans();
    t.repair_transitions();
    assert_eq!(t.video_spans(), safe_spans);
    assert_eq!(
        t.transitions,
        vec![
            Transition {
                after_id: a,
                kind: TransitionKind::WipeLeft,
                duration_ms: 100,
            },
            Transition {
                after_id: b,
                kind: TransitionKind::SlideLeft,
                duration_ms: 46,
            },
        ]
    );
    t.validate().unwrap();
    t.base.trim(1, 0, 165).unwrap();
    t.repair_transitions();
    assert_eq!(t.transitions.len(), 1);
    assert_eq!(t.transitions[0].duration_ms, 100);
    t.base.remove(0).unwrap();
    t.repair_transitions();
    assert!(t.transitions.is_empty());
    t.validate().unwrap();
}

#[test]
fn explicit_transition_limit_and_duplicate_repair() {
    let mut t = base(&[70_000, 70_000]);
    let a = t.base.clips[0].id;
    assert_eq!(t.max_transition_ms(a), Some(MAX_TRANSITION_MS));
    assert!(t
        .set_transition(a, Some((TransitionKind::Dissolve, MAX_TRANSITION_MS + 1)))
        .is_err());
    t.set_transition(a, Some((TransitionKind::SlideLeft, MAX_TRANSITION_MS)))
        .unwrap();
    t.transitions.push(Transition {
        after_id: a,
        kind: TransitionKind::Dissolve,
        duration_ms: 1_000,
    });
    assert!(t
        .validate()
        .unwrap_err()
        .to_string()
        .contains("Duplicate transition"));
    t.repair_transitions();
    assert_eq!(t.transitions.len(), 1);
    assert_eq!(t.transitions[0].kind, TransitionKind::SlideLeft);
    assert_eq!(t.duration_ms(), 80_000);
    t.validate().unwrap();
}

#[test]
fn split_retains_the_original_transition_seam_and_uses_global_ids() {
    let mut t = base(&[1_000, 1_000]);
    let a = t.base.clips[0].id;
    t.audio.push(audio(3, 0, 0));
    t.overlays.push(overlay(12, 100));
    t.titles.push(title(20, 0, 500));
    t.set_transition(a, Some((TransitionKind::Dissolve, 100)))
        .unwrap();
    assert_eq!(t.fresh_id().unwrap(), 21);
    let right = t.split_video(0, 450).unwrap();
    assert_eq!(right, 21);
    assert_eq!(t.base.clips[0].id, a);
    assert_eq!(t.base.clips[1].id, right);
    assert_eq!(t.transitions[0].after_id, right);
    assert_eq!(t.duration_ms(), 1_900);
    assert_eq!(t.append_video(media("new.mp4", 500)).unwrap(), 22);
    assert_eq!(t.duration_ms(), 2_400);
    t.validate().unwrap();

    t.audio[0].id = u64::MAX;
    let unchanged = t.clone();
    assert!(t.fresh_id().is_err());
    assert!(t.append_video(media("new.mp4", 500)).is_err());
    assert!(t.split_video(0, 300).is_err());
    assert_eq!(t, unchanged);
}

#[test]
fn invalid_track_metadata_and_overflow_are_rejected() {
    let mut t = base(&[500]);
    t.audio.push(audio(2, 1, 10));
    t.overlays.push(overlay(3, 20));
    t.titles.push(title(4, 30, 50));
    t.validate().unwrap();

    let mut bad = t.clone();
    bad.audio[0].id = bad.base.clips[0].id;
    assert!(bad.validate().is_err());

    let mut bad = t.clone();
    bad.titles[0].id = 0;
    assert!(bad.validate().is_err());

    let mut bad = t.clone();
    bad.audio[0].track = 2;
    assert!(bad.validate().is_err());

    let mut bad = t.clone();
    bad.audio[0].gain = f32::NAN;
    assert!(bad.validate().is_err());

    let mut bad = t.clone();
    bad.audio[0].start_ms = u64::MAX;
    assert_eq!(bad.duration_ms(), u64::MAX);
    assert!(bad.validate().is_err());

    let mut bad = t.clone();
    bad.audio[0].path = PathBuf::from("music.mp3");
    assert!(bad.validate().is_err());

    let mut bad = t.clone();
    bad.overlays[0].out_ms = 1_001;
    assert!(bad.validate().is_err());

    let mut bad = t.clone();
    bad.overlays[0].width = 0.0;
    assert!(bad.validate().is_err());

    let mut bad = t.clone();
    bad.overlays[0].opacity = 1.01;
    assert!(bad.validate().is_err());

    let mut bad = t.clone();
    bad.overlays[0].x = f32::INFINITY;
    assert!(bad.validate().is_err());

    let mut bad = t.clone();
    bad.titles[0].end_ms = bad.titles[0].start_ms;
    assert!(bad.validate().is_err());

    let mut bad = t.clone();
    bad.titles[0].text = "a".repeat(MAX_TITLE_CHARS + 1);
    assert!(bad.validate().is_err());

    let mut bad = t.clone();
    bad.titles[0].text = "a\0b".into();
    assert!(bad.validate().is_err());

    let mut bad = t.clone();
    bad.titles[0].size = -0.5;
    assert!(bad.validate().is_err());
}

#[test]
fn v1_migrates_in_memory_and_save_writes_v7_with_all_tracks() {
    let dir = tempfile::tempdir().unwrap();
    let v1_path = dir.path().join("v1.kadrs");
    let v7_path = dir.path().join("v7.kadrs");
    let mut project = Project::default();
    project.append(media("legacy.mp4", 2_000)).unwrap();
    project.trim(0, 400, 1_200).unwrap();
    project.clips[0].blur_frames = 4;
    project.clips[0].volume = 0.5;
    project.save(&v1_path).unwrap();
    let v1_bytes = fs::read(&v1_path).unwrap();

    let mut t = Timeline::load(&v1_path).unwrap();
    assert_eq!(t.base, project);
    assert_eq!(t.duration_ms(), 800);
    assert!(t.transitions.is_empty());
    assert!(t.audio.is_empty());
    assert!(t.overlays.is_empty());
    assert!(t.titles.is_empty());
    assert_eq!(fs::read(&v1_path).unwrap(), v1_bytes);

    let second = t.append_video(media("second.mp4", 2_000)).unwrap();
    t.set_transition(project.clips[0].id, Some((TransitionKind::DipToBlack, 300)))
        .unwrap();
    t.audio.push(audio(second + 1, 1, 100));
    t.overlays.push(overlay(second + 2, 350));
    t.titles.push(title(second + 3, 500, 700));
    t.save(&v7_path).unwrap();
    let bytes = fs::read(&v7_path).unwrap();
    let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(parsed["version"], 10);
    assert_eq!(parsed["timeline"]["base"]["clips"][0]["in_ms"], 400);
    assert_eq!(parsed["timeline"]["transitions"][0]["kind"], "DipToBlack");
    assert_eq!(parsed["timeline"]["audio"][0]["track"], 1);
    assert_eq!(Timeline::load(&v7_path).unwrap(), t);

    t.overlays[0].opacity = f32::NAN;
    assert!(t.save(&v7_path).is_err());
    assert_eq!(fs::read(&v7_path).unwrap(), bytes);
    t.overlays[0].opacity = 0.25;
    t.save(&v7_path).unwrap();
    assert_eq!(Timeline::load(&v7_path).unwrap(), t);
}

#[test]
fn project_relative_sources_are_resolved_in_v1_and_all_v2_media_tracks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("project.kadrs");
    let mut t = base(&[500]);
    t.audio.push(audio(2, 0, 50));
    t.overlays.push(overlay(3, 50));

    let mut fixture = json!({"version":1,"project":t.base});
    fixture["project"]["clips"][0]["media"]["path"] = json!("assets/input.mp4");
    fs::write(&path, serde_json::to_vec(&fixture).unwrap()).unwrap();
    assert_eq!(
        Timeline::load(&path).unwrap().base.clips[0].media.path,
        dir.path().join("assets").join("input.mp4")
    );

    let mut fixture = json!({"version":2,"timeline":t});
    fixture["timeline"]["base"]["clips"][0]["media"]["path"] = json!("assets/input.mp4");
    fixture["timeline"]["audio"][0]["path"] = json!("assets/audio.mp3");
    fixture["timeline"]["overlays"][0]["media"]["path"] = json!("assets/overlay.mp4");
    fs::write(&path, serde_json::to_vec(&fixture).unwrap()).unwrap();
    let t = Timeline::load(&path).unwrap();
    let assets = dir.path().join("assets");
    assert_eq!(t.base.clips[0].media.path, assets.join("input.mp4"));
    assert_eq!(t.audio[0].path, assets.join("audio.mp3"));
    assert_eq!(t.overlays[0].media.path, assets.join("overlay.mp4"));
    t.validate().unwrap();
}

#[test]
fn future_versions_and_malformed_envelopes_fail_without_touching_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("project.kadrs");
    let future = br#"{"version":4294967295,"timeline":{"unknown":[1,2,3]}}"#;
    fs::write(&path, future).unwrap();
    assert!(Timeline::load(&path)
        .unwrap_err()
        .to_string()
        .contains(&format!("Unsupported project version {}", u32::MAX)));
    assert_eq!(fs::read(&path).unwrap(), future);

    fs::write(&path, br#"{"version":2,"project":{}}"#).unwrap();
    assert!(Timeline::load(&path)
        .unwrap_err()
        .to_string()
        .contains("Missing v2 timeline data"));

    fs::write(&path, b"{").unwrap();
    assert!(Timeline::load(&path).is_err());

    let directory = dir.path().join("not-a-file.kadrs");
    fs::create_dir(&directory).unwrap();
    assert!(Timeline::load(&directory)
        .unwrap_err()
        .to_string()
        .contains("not a regular file"));
    assert!(Timeline::default()
        .save(&directory)
        .unwrap_err()
        .to_string()
        .contains("not a regular file"));
    assert!(directory.is_dir());
}

#[test]
fn save_never_replaces_any_source_or_a_hardlink_to_it() {
    let dir = tempfile::tempdir().unwrap();
    let video_source = dir.path().join("video source.mp4");
    let audio_source = dir.path().join("audio source.mp3");
    let overlay_source = dir.path().join("overlay source.mp4");
    for path in [&video_source, &audio_source, &overlay_source] {
        fs::write(path, b"immutable source bytes").unwrap();
    }
    let mut t = base(&[500]);
    t.base.clips[0].media.path.clone_from(&video_source);
    let mut music = audio(2, 0, 0);
    music.path.clone_from(&audio_source);
    t.audio.push(music);
    let mut layer = overlay(3, 0);
    layer.media.path.clone_from(&overlay_source);
    t.overlays.push(layer);

    for (name, source) in [
        ("v", &video_source),
        ("a", &audio_source),
        ("o", &overlay_source),
    ] {
        let link = dir.path().join(format!("{name}.kadrs"));
        fs::hard_link(source, &link).unwrap();
        assert!(t.save(source).is_err());
        assert!(t.save(&link).is_err());
        assert_eq!(fs::read(source).unwrap(), b"immutable source bytes");
        assert_eq!(fs::read(&link).unwrap(), b"immutable source bytes");
    }
}

#[cfg(unix)]
#[test]
fn save_rejects_source_aliases_in_both_symlink_directions() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("video.mp4");
    let link = dir.path().join("alias.kadrs");
    fs::write(&source, b"source").unwrap();
    symlink(&source, &link).unwrap();
    let mut t = base(&[1_000]);
    t.base.clips[0].media.path.clone_from(&source);
    assert!(t.save(&link).is_err());
    t.base.clips[0].media.path.clone_from(&link);
    assert!(t.save(&source).is_err());
    assert_eq!(fs::read(&source).unwrap(), b"source");
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
}
