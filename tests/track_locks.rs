use anyhow::Result;
use kadrs::branches::BranchStore;
use kadrs::caption_model::CaptionText;
use kadrs::grade::ColorGrade;
use kadrs::model::Media;
use kadrs::recovery::RecoveryStore;
use kadrs::timeline::{AudioClip, Overlay, Timeline, Title, TrackKind, TransitionKind};
use kadrs::track_locks::{authorize_edit, Lane, TrackLocks};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

fn fixture(dir: &Path) -> Result<(Timeline, [u64; 2], u64, u64, u8)> {
    let mut t = Timeline::default();
    t.base.fps = 24;
    let mut videos = [0; 2];
    for (i, id) in videos.iter_mut().enumerate() {
        let path = dir.join(format!("Video {i}.mp4"));
        fs::write(&path, format!("model fixture {i}"))?;
        *id = t.append_video(Media {
            path,
            duration_ms: 3_000,
            has_audio: true,
        })?;
        t.trim_video(i, 500, 2_000)?;
    }
    let audio_path = dir.join("Bed.wav");
    fs::write(&audio_path, b"model A1")?;
    let audio = t.fresh_id()?;
    t.audio.push(AudioClip {
        id: audio,
        path: audio_path,
        source_duration_ms: 3_000,
        start_ms: 300,
        in_ms: 100,
        out_ms: 1_300,
        gain: 0.6,
        track: 0,
    });
    let overlay_path = dir.join("Overlay.mp4");
    fs::write(&overlay_path, b"model V2")?;
    let lane = t.add_track(TrackKind::Video, "Верхний PiP".into())?;
    let overlay = t.fresh_id()?;
    t.overlays.push(Overlay {
        id: overlay,
        media: Media {
            path: overlay_path,
            duration_ms: 2_000,
            has_audio: false,
        },
        start_ms: 800,
        in_ms: 100,
        out_ms: 1_200,
        x: 0.2,
        y: 0.3,
        width: 0.4,
        opacity: 0.8,
    });
    t.set_overlay_track(overlay, lane)?;
    let title_id = t.fresh_id()?;
    t.titles.push(Title {
        id: title_id,
        start_ms: 12,
        end_ms: 310,
        text: "Открытый титр".into(),
        x: 0.2,
        y: 0.1,
        size: 0.1,
        color: [195, 216, 240],
    });
    t.add_caption(CaptionText {
        start_ms: 20,
        end_ms: 450,
        text: "Независимые субтитры".into(),
    })?;
    let scene = t.new_scene_3d("S1 без замка".into())?;
    t.add_scene_clip(scene, 450, 0, 500)?;
    t.validate()?;
    Ok((t, videos, audio, overlay, lane))
}

#[test]
fn metadata_only_lock_toggles_and_exact_no_ops_are_safe() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (t, _, _, _, lane) = fixture(dir.path())?;
    let mut locked = t.clone();
    locked.set_edit_lock(Lane::V1, true)?;
    locked.set_edit_lock(Lane::Video(lane), true)?;
    locked.set_edit_lock(Lane::Audio(0), true)?;
    locked.set_sync_lock(1, true)?;
    authorize_edit(&t, &locked)?;
    let expected = locked.clone();
    locked.set_edit_lock(Lane::V1, true)?;
    locked.set_edit_lock(Lane::Audio(0), true)?;
    locked.set_sync_lock(1, true)?;
    authorize_edit(&expected, &locked)?;
    assert_eq!(locked, expected);
    assert!(locked.set_edit_lock(Lane::Audio(99), false).is_err());
    assert!(locked.set_edit_lock(Lane::Video(99), true).is_err());
    assert!(locked.set_sync_lock(99, true).is_err());
    assert_eq!(locked, expected);

    let mut concealed = t.clone();
    concealed.set_edit_lock(Lane::V1, true)?;
    concealed.base.clips[0].volume = 0.1;
    concealed.validate()?;
    assert!(authorize_edit(&t, &concealed).is_err());
    let mut unlocked = locked.clone();
    unlocked.set_edit_lock(Lane::V1, false)?;
    // Clear Sync as its own pure checkbox in this candidate, then attempt
    // deletion. The working snapshot has not authorized either combination.
    unlocked.set_sync_lock(1, false)?;
    unlocked.remove_video(0)?;
    assert!(authorize_edit(&locked, &unlocked).is_err());
    let mut just_unlocked = locked.clone();
    just_unlocked.set_edit_lock(Lane::V1, false)?;
    authorize_edit(&locked, &just_unlocked)?;
    assert_eq!(locked, expected);
    Ok(())
}

#[test]
fn v1_edit_lock_protects_clock_picture_streams_and_owned_effects_only() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut t, [a, b], _, overlay, lane) = fixture(dir.path())?;
    t.set_transition(a, Some((TransitionKind::Dissolve, 250)))?;
    t.set_edit_lock(Lane::V1, true)?;
    let original = t.clone();
    assert!(t.trim_video(0, 600, 1_900).is_err());
    assert!(t.append_video(t.base.clips[0].media.clone()).is_err());
    assert!(t.reorder_video(0, 1).is_err());
    assert!(t.split_video(0, 1_200).is_err());
    assert!(t.set_gap_before(a, 250).is_err());
    assert!(t.set_transition(a, None).is_err());
    assert!(t
        .set_color_grade(
            b,
            ColorGrade {
                brightness: 0.2,
                ..ColorGrade::default()
            }
        )
        .is_err());
    assert_eq!(t, original);

    for mutate in [
        |x: &mut Timeline| x.base.fps = 30,
        |x: &mut Timeline| x.base.clips[0].volume = 0.2,
        |x: &mut Timeline| x.base.clips[0].media.has_audio = false,
        |x: &mut Timeline| x.base.clips[0].in_ms = 600,
        |x: &mut Timeline| {
            x.transitions.clear();
        },
        |x: &mut Timeline| {
            x.color_grades.insert(
                x.base.clips[0].id,
                ColorGrade {
                    brightness: 0.2,
                    ..ColorGrade::default()
                },
            );
        },
    ] {
        let mut candidate = t.clone();
        mutate(&mut candidate);
        candidate.validate()?;
        assert!(authorize_edit(&t, &candidate).is_err());
    }

    let mut independent = t.clone();
    independent.base.width = 1280;
    independent.audio[0].gain = 0.9;
    independent.overlays[0].x = 0.6;
    independent.set_color_grade(
        overlay,
        ColorGrade {
            brightness: 0.1,
            ..ColorGrade::default()
        },
    )?;
    independent.set_track_enabled(TrackKind::Video, lane, false)?;
    independent.set_track_enabled(TrackKind::Audio, 0, false)?;
    independent.titles[0].text = "Остаётся редактируемым".into();
    independent.captions_visible = false;
    let scene_clip = independent.scene_clips[0].id;
    independent.edit_scene_clip(scene_clip, 600, 0, 500)?;
    independent.validate()?;
    authorize_edit(&original, &independent)?;
    assert_eq!(t, original);
    Ok(())
}

#[test]
fn secondary_locks_protect_membership_look_name_order_and_gain_but_not_mute() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut t, _, audio, overlay, locked_video) = fixture(dir.path())?;
    let upper = t.add_track(TrackKind::Video, "Сверху".into())?;
    let highest = t.add_track(TrackKind::Video, "Выше".into())?;
    let upper_audio = t.add_track(TrackKind::Audio, "Звуки".into())?;
    t.set_edit_lock(Lane::Video(locked_video), true)?;
    t.set_edit_lock(Lane::Audio(0), true)?;
    let start = t.clone();

    assert!(t.set_overlay_track(overlay, upper).is_err());
    assert!(t
        .rename_track(TrackKind::Video, locked_video, "Иное имя".into())
        .is_err());
    assert!(t.reorder_track(TrackKind::Video, upper, 0).is_err()); // crosses protected lane
    assert!(t.reorder_track(TrackKind::Audio, upper_audio, 0).is_err());
    assert!(t
        .set_color_grade(
            overlay,
            ColorGrade {
                brightness: 0.12,
                ..ColorGrade::default()
            }
        )
        .is_err());
    assert_eq!(t, start);

    let mut video_edit = t.clone();
    video_edit.overlays[0].start_ms += 1;
    assert!(authorize_edit(&t, &video_edit).is_err());
    let mut audio_edit = t.clone();
    audio_edit
        .audio
        .iter_mut()
        .find(|c| c.id == audio)
        .unwrap()
        .gain = 0.3;
    assert!(authorize_edit(&t, &audio_edit).is_err());
    let mut move_audio = t.clone();
    move_audio
        .audio
        .iter_mut()
        .find(|c| c.id == audio)
        .unwrap()
        .track = 1;
    assert!(authorize_edit(&t, &move_audio).is_err());

    let mut allowed = t.clone();
    allowed.reorder_track(TrackKind::Video, highest, 2)?;
    allowed.remove_track(TrackKind::Video, 0)?; // unrelated empty lane, no survivor crossed
    allowed.set_track_enabled(TrackKind::Video, locked_video, false)?;
    allowed.set_track_enabled(TrackKind::Audio, 0, false)?;
    allowed.rename_track(TrackKind::Audio, upper_audio, "Новые звуки".into())?;
    authorize_edit(&t, &allowed)?;
    assert_eq!(allowed.overlay_track(overlay), locked_video);
    assert_eq!(allowed.audio[0].track, 0);
    assert_eq!(t, start);
    Ok(())
}

#[test]
fn low_level_detach_restore_and_linked_edits_respect_both_locks() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut t, [a, b], _, _, _) = fixture(dir.path())?;
    t.set_edit_lock(Lane::Audio(1), true)?;
    let locked = t.clone();
    assert!(t.detach_source_audio(b, 1, 1).is_err());
    assert_eq!(t, locked);
    t.set_edit_lock(Lane::Audio(1), false)?;
    let link = t.detach_source_audio(b, 1, 1)?;
    let item = t.audio.iter().find(|clip| clip.id == link).unwrap().clone();
    t.set_edit_lock(Lane::Audio(1), true)?;
    let locked = t.clone();
    assert!(t.restore_source_audio(link).is_err());
    assert!(t
        .update_detached_audio(link, item.in_ms, item.out_ms, item.start_ms, 0.2)
        .is_err());
    assert_eq!(t, locked);

    t.set_edit_lock(Lane::Audio(1), false)?;
    t.set_edit_lock(Lane::V1, true)?;
    let locked = t.clone();
    t.update_detached_audio(link, item.in_ms, item.out_ms, item.start_ms, 0.2)?;
    authorize_edit(&locked, &t)?; // detached audio gain isn't V1's own live volume
    assert_eq!(t.base.clips, locked.base.clips);
    assert!(t.restore_source_audio(link).is_err());
    assert!(t.detach_source_audio(a, 1, 1).is_err());
    assert_eq!(t.linked_audio_for_video(b), Some(link));
    Ok(())
}

#[test]
fn v19_round_trips_and_mistagged_duplicate_or_unknown_locks_fail() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("Проект.kadrs");
    let (mut t, _, _, _, lane) = fixture(dir.path())?;
    t.save(&path)?;
    let old_bytes = fs::read(&path)?;
    let old_doc: Value = serde_json::from_slice(&old_bytes)?;
    assert_eq!(old_doc["version"], 16);
    assert!(old_doc["timeline"].get("track_locks").is_none());
    assert!(Timeline::load(&path)?.track_locks.is_empty());
    t.set_edit_lock(Lane::V1, true)?;
    t.set_edit_lock(Lane::Video(lane), true)?;
    t.set_edit_lock(Lane::Audio(0), true)?;
    t.set_sync_lock(1, true)?;
    let store = BranchStore::for_project(&path)?;
    let branch = store.snapshot("Замки", &t)?;
    assert_eq!(store.load(branch.id)?.1, t);
    let recovery = RecoveryStore::for_project(&path)?;
    recovery.snapshot(&t)?;
    assert_eq!(recovery.load()?.unwrap(), t);
    assert_eq!(fs::read(&path)?, old_bytes);

    t.save(&path)?;
    let good: Value = serde_json::from_slice(&fs::read(&path)?)?;
    assert_eq!(good["version"], 19);
    assert_eq!(good["timeline"]["track_locks"]["audio_sync"], json!([1]));
    assert_eq!(Timeline::load(&path)?, t);
    for version in [2, 10, 14, 16, 17, 18] {
        let mut old = good.clone();
        old["version"] = json!(version);
        fs::write(&path, serde_json::to_vec(&old)?)?;
        assert!(format!("{:#}", Timeline::load(&path).unwrap_err())
            .contains("Track Locks are not supported"));
    }
    for flags in [
        json!({}),
        json!({"audio_edit":[0,0]}),
        json!({"audio_edit":[250]}),
        json!({"audio_sync":[0,0]}),
        json!({"video_edit":[lane,lane]}),
        json!({"sync":true}),
        json!({"v1_edit":"yes"}),
        json!({"audio_edit":(0_u8..17).collect::<Vec<_>>()}),
    ] {
        let mut bad = good.clone();
        bad["timeline"]["track_locks"] = flags;
        fs::write(&path, serde_json::to_vec(&bad)?)?;
        assert!(Timeline::load(&path).is_err());
    }
    let duplicate = r#"{"v1_edit":true,"v1_edit":false}"#;
    assert!(serde_json::from_str::<TrackLocks>(duplicate).is_err());
    let mut legacy = json!({"version":1,"project":t.base});
    legacy["project"]["track_locks"] = json!({"v1_edit":true});
    fs::write(&path, serde_json::to_vec(&legacy)?)?;
    assert!(format!("{:#}", Timeline::load(&path).unwrap_err()).contains("timeline version 1"));
    t.set_edit_lock(Lane::V1, false)?;
    t.set_edit_lock(Lane::Video(lane), false)?;
    t.set_edit_lock(Lane::Audio(0), false)?;
    t.set_sync_lock(1, false)?;
    t.save(&path)?;
    assert_eq!(fs::read(&path)?, old_bytes);
    Ok(())
}

#[test]
fn low_level_timing_edits_use_sync_authorization_even_when_protected_audio_is_muted() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let (mut t, [a, _], _, _, _) = fixture(dir.path())?;
    t.set_sync_lock(0, true)?;
    t.set_track_enabled(TrackKind::Audio, 0, false)?;
    let before = t.clone();
    assert!(t.set_gap_before(a, 125).is_err());
    assert!(t.trim_video(0, 625, 2_125).is_err());
    assert_eq!(t, before);
    t.append_video(before.base.clips[0].media.clone())?; // after the protected interval
    assert_eq!(t.audio, before.audio);
    assert_eq!(t.track_locks, before.track_locks);
    assert_eq!(t.base.clips.len(), before.base.clips.len() + 1);
    Ok(())
}

#[test]
fn native_v18_is_restored_exactly_after_pure_unlock() -> Result<()> {
    use kadrs::precision_edit::{plan_native, Operation};
    let dir = tempfile::tempdir()?;
    let (t, [a, _], _, _, _) = fixture(dir.path())?;
    let mut native = plan_native(&t, a, Operation::Slip, 1, false)?
        .unwrap()
        .timeline;
    let path = dir.path().join("native.kadrs");
    native.save(&path)?;
    let before = fs::read(&path)?;
    assert_eq!(serde_json::from_slice::<Value>(&before)?["version"], 18);
    native.set_edit_lock(Lane::V1, true)?;
    native.save(&path)?;
    let locked: Value = serde_json::from_slice(&fs::read(&path)?)?;
    assert_eq!(locked["version"], 19);
    assert!(locked["timeline"]["native_v1"].is_object());
    assert!(plan_native(&native, a, Operation::Slip, 1, false).is_err());
    assert_eq!(Timeline::load(&path)?, native);
    native.set_edit_lock(Lane::V1, false)?;
    native.save(&path)?;
    assert_eq!(fs::read(&path)?, before);
    Ok(())
}
