use kadrs::model::{Media, Project};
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

#[test]
fn empty_project_defaults_are_valid() {
    let project = Project::default();
    assert_eq!(
        (project.width, project.height, project.fps),
        (1920, 1080, 30)
    );
    assert_eq!(project.duration_ms(), 0);
    assert_eq!(project.locate(0), None);
    assert_eq!(project.locate(u64::MAX), None);
    project.validate().unwrap();
}

#[test]
fn timeline_uses_half_open_intervals_and_source_offsets() {
    let mut project = Project::default();
    let first = media("source-one.mp4", 1_500);
    let first_id = project.append(first.clone()).unwrap();
    let second_id = project.append(media("source-two.mp4", 3_000)).unwrap();
    assert_ne!(first_id, second_id);
    assert_eq!(project.clips[0].media, first);
    assert_eq!(project.clips[0].id, first_id);
    assert_eq!(project.clips[0].duration_ms(), 1_500);
    assert_eq!(project.clips[0].blur_frames, 0);
    assert_eq!(project.clips[0].volume, 1.0);

    project.trim(0, 200, 1_200).unwrap();
    project.trim(1, 770, 820).unwrap();
    assert_eq!(project.duration_ms(), 1_050);
    assert_eq!(project.locate(0), Some((0, 200)));
    assert_eq!(project.locate(999), Some((0, 1_199)));
    assert_eq!(project.locate(1_000), Some((1, 770)));
    assert_eq!(project.locate(1_049), Some((1, 819)));
    assert_eq!(project.locate(1_050), None);
    assert_eq!(project.locate(u64::MAX), None);
    project.validate().unwrap();
}

#[test]
fn split_retains_media_and_effects_without_changing_the_timeline() {
    let mut project = Project::default();
    let left_id = project.append(media("source.mp4", 2_000)).unwrap();
    let last_id = project.append(media("neighbor.mp4", 800)).unwrap();
    project.trim(0, 100, 1_600).unwrap();
    project.clips[0].blur_frames = 10;
    project.clips[0].volume = 0.65;
    let before = project.clone();

    let right_id = project.split(0, 733).unwrap();
    let left = &project.clips[0];
    let right = &project.clips[1];
    assert_eq!((left.id, left.in_ms, left.out_ms), (left_id, 100, 733));
    assert_eq!(
        (right.id, right.in_ms, right.out_ms),
        (right_id, 733, 1_600)
    );
    assert!(![left_id, last_id].contains(&right_id));
    assert_eq!(right.media, left.media);
    assert_eq!((right.blur_frames, right.volume), (10, 0.65));
    assert_eq!(project.clips[2].id, last_id);
    assert_eq!(project.duration_ms(), before.duration_ms());
    assert_eq!(project.locate(632), Some((0, 732)));
    assert_eq!(project.locate(633), Some((1, 733)));
    assert_eq!(project.locate(1_500), Some((2, 0)));
    project.validate().unwrap();
}

#[test]
fn moving_uses_final_index_and_removing_keeps_other_ids() {
    let mut project = Project::default();
    let a = project.append(media("a.mp4", 100)).unwrap();
    let b = project.append(media("b.mp4", 200)).unwrap();
    let c = project.append(media("c.mp4", 300)).unwrap();
    let ids = |p: &Project| p.clips.iter().map(|clip| clip.id).collect::<Vec<_>>();

    project.move_clip(0, 2).unwrap();
    assert_eq!(ids(&project), vec![b, c, a]);
    project.move_clip(2, 0).unwrap();
    assert_eq!(ids(&project), vec![a, b, c]);
    project.move_clip(1, 1).unwrap();
    assert_eq!(ids(&project), vec![a, b, c]);
    project.remove(1).unwrap();
    assert_eq!(ids(&project), vec![a, c]);
    assert_eq!(project.duration_ms(), 400);
    assert_eq!(project.locate(100), Some((1, 0)));
}

#[test]
fn invalid_edits_do_not_mutate_the_project() {
    let mut project = Project::default();
    project.append(media("source.mp4", 1_000)).unwrap();
    project.trim(0, 100, 900).unwrap();
    let before = project.clone();

    assert!(project.trim(0, 0, 0).is_err());
    assert!(project.trim(0, 901, 900).is_err());
    assert!(project.trim(0, 0, 1_001).is_err());
    assert!(project.trim(1, 0, 500).is_err());
    for invalid_position in [99, 100, 900, 901] {
        assert!(project.split(0, invalid_position).is_err());
    }
    assert!(project.split(1, 500).is_err());
    assert!(project.move_clip(0, 1).is_err());
    assert!(project.move_clip(1, 0).is_err());
    assert!(project.remove(1).is_err());
    assert!(project.append(media("empty.mp4", 0)).is_err());

    let mut invalid_media = media("unused", 1);
    invalid_media.path = PathBuf::from("relative.mp4");
    assert!(project.append(invalid_media.clone()).is_err());
    invalid_media.path = PathBuf::new();
    assert!(project.append(invalid_media).is_err());
    assert_eq!(project, before);
}

#[test]
fn project_validation_rejects_bad_metadata() {
    let mut project = Project::default();
    project.append(media("one.mp4", 1_000)).unwrap();
    project.append(media("two.mp4", 500)).unwrap();

    for bad_width in [0, 1, 1919, 8193, 8194] {
        let mut bad = project.clone();
        bad.width = bad_width;
        assert!(bad.validate().is_err(), "width {bad_width}");
    }
    for bad_height in [0, 1, 1079, 8193, 8194] {
        let mut bad = project.clone();
        bad.height = bad_height;
        assert!(bad.validate().is_err(), "height {bad_height}");
    }
    for bad_fps in [0, 241] {
        let mut bad = project.clone();
        bad.fps = bad_fps;
        assert!(bad.validate().is_err(), "fps {bad_fps}");
    }
    for bad_blur in [1, 13, u8::MAX] {
        let mut bad = project.clone();
        bad.clips[0].blur_frames = bad_blur;
        assert!(bad.validate().is_err(), "blur frames {bad_blur}");
    }
    for bad_volume in [-0.01, 2.01, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let mut bad = project.clone();
        bad.clips[0].volume = bad_volume;
        assert!(bad.validate().is_err(), "volume {bad_volume}");
    }
    for bad_id in [0, project.clips[1].id] {
        let mut bad = project.clone();
        bad.clips[0].id = bad_id;
        assert!(bad.validate().is_err(), "id {bad_id}");
    }

    let mut bad = project.clone();
    bad.clips[0].out_ms = 1_001;
    assert!(bad.validate().is_err());
    let mut bad = project.clone();
    bad.clips[0].media.path = PathBuf::from("relative.mp4");
    assert!(bad.validate().is_err());

    project.width = 2;
    project.height = 8192;
    project.fps = 240;
    project.clips[0].blur_frames = 2;
    project.clips[0].volume = 0.0;
    project.clips[1].blur_frames = 12;
    project.clips[1].volume = 2.0;
    project.validate().unwrap();
}

#[test]
fn timeline_and_id_arithmetic_cannot_overflow() {
    let mut project = Project::default();
    project.append(media("long.mp4", u64::MAX)).unwrap();
    assert!(project.append(media("other.mp4", 1)).is_err());
    project.trim(0, 0, u64::MAX - 1).unwrap();
    project.append(media("other.mp4", 1)).unwrap();
    let original = project.clone();
    assert!(project.trim(0, 0, u64::MAX).is_err());
    assert_eq!(project, original);
    assert_eq!(project.duration_ms(), u64::MAX);
    assert_eq!(project.locate(u64::MAX - 1), Some((1, 0)));
    assert_eq!(project.locate(u64::MAX), None);
    project.validate().unwrap();

    project.clips[0].id = u64::MAX;
    let original = project.clone();
    assert!(project.split(0, 1).is_err());
    assert_eq!(project, original);

    project.clips[0].out_ms = u64::MAX;
    assert_eq!(project.duration_ms(), u64::MAX);
    assert!(project.validate().is_err());
}

#[test]
fn save_load_roundtrip_and_atomic_overwrite_preserve_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("монтаж.json");
    let source = dir.path().join("кадр # 1.mp4");
    fs::write(&source, b"source data").unwrap();
    let mut project = Project::default();
    project.fps = 60;
    project
        .append(Media {
            path: source.clone(),
            duration_ms: 2_000,
            has_audio: false,
        })
        .unwrap();
    project.trim(0, 341, 1_230).unwrap();
    project.clips[0].blur_frames = 3;
    project.clips[0].volume = 0.8;
    project.save(&path).unwrap();
    let first = fs::read(&path).unwrap();
    assert!(first.ends_with(b"\n"));
    let json: serde_json::Value = serde_json::from_slice(&first).unwrap();
    assert_eq!(json["version"], 1);
    assert_eq!(json["project"]["clips"][0]["in_ms"], 341);
    assert_eq!(Project::load(&path).unwrap(), project);
    assert_eq!(fs::read(&source).unwrap(), b"source data");

    project.clips[0].volume = f32::NAN;
    assert!(project.save(&path).is_err());
    assert_eq!(fs::read(&path).unwrap(), first);
    project.clips[0].volume = 1.25;
    project.save(&path).unwrap();
    assert_eq!(Project::load(&path).unwrap(), project);
    assert_ne!(fs::read(&path).unwrap(), first);
    assert!(project.save(&source).is_err());
    assert_eq!(fs::read(&source).unwrap(), b"source data");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn load_resolves_relative_sources_without_requiring_media_to_be_present() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("montage.json");
    let mut project = Project::default();
    project.append(media("source.mp4", 1_000)).unwrap();
    let mut json = json!({ "version": 1, "project": project });
    json["project"]["clips"][0]["media"]["path"] = json!("assets/not-present.mp4");
    fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();

    let project = Project::load(&path).unwrap();
    assert_eq!(
        project.clips[0].media.path,
        dir.path().join("assets").join("not-present.mp4")
    );
    project.validate().unwrap();
    project.save(&path).unwrap();
    assert_eq!(Project::load(&path).unwrap(), project);
}

#[test]
fn load_rejects_unsupported_versions_corrupt_json_and_invalid_project_content() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("montage.json");

    fs::write(&path, br#"{"version":99,"project":{}}"#).unwrap();
    let err = Project::load(&path).unwrap_err();
    assert!(err.to_string().contains("Unsupported project version 99"));

    fs::write(&path, b"{").unwrap();
    let err = Project::load(&path).unwrap_err();
    assert!(err.to_string().contains("Invalid project JSON"));

    let mut project = Project::default();
    project.append(media("source.mp4", 1_000)).unwrap();
    let mut json = json!({ "version": 1, "project": project });
    json["project"]["clips"][0]["media"]["path"] = json!("");
    fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
    assert!(Project::load(&path).is_err());

    json["project"]["clips"][0]["media"]["path"] = json!("source.mp4");
    json["project"]["clips"][0]["id"] = json!(0);
    fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
    assert!(format!("{:#}", Project::load(&path).unwrap_err()).contains("ID zero"));
}

#[cfg(unix)]
#[test]
fn save_refuses_to_replace_media_through_a_symlink_and_rejects_non_utf8_paths() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.mp4");
    let link = dir.path().join("montage.json");
    fs::write(&source, b"source data").unwrap();
    symlink(&source, &link).unwrap();
    let mut project = Project::default();
    project
        .append(Media {
            path: source.clone(),
            duration_ms: 100,
            has_audio: false,
        })
        .unwrap();

    assert!(project.save(&link).is_err());
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(fs::read(&source).unwrap(), b"source data");
    let invalid_path = dir.path().join(OsString::from_vec(vec![b'x', 0xFF]));
    assert!(project
        .append(Media {
            path: invalid_path,
            duration_ms: 100,
            has_audio: true,
        })
        .is_err());
}
