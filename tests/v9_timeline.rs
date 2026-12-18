use kadrs::caption_model::{
    CaptionCue, CaptionText, TitleDecoration, TitleFont, TitleStyle, MAX_CAPTION_CUES,
    MAX_CAPTION_END_MS, MAX_CAPTION_TEXT_BYTES,
};
use kadrs::model::Media;
use kadrs::motion_blur::{BlurQuality, MotionBlur};
use kadrs::projection_settings::{ProjectionDirection, ProjectionEase, TransitionProjection};
use kadrs::timeline::{Timeline, Title, TransitionKind};
use serde_json::json;
use std::fs;

fn caption(start_ms: u64, end_ms: u64, text: &str) -> CaptionText {
    CaptionText {
        start_ms,
        end_ms,
        text: text.into(),
    }
}

fn title(id: u64) -> Title {
    Title {
        id,
        text: "Старый титр".into(),
        start_ms: 20,
        end_ms: 200,
        x: 0.1,
        y: 0.2,
        size: 0.06,
        color: [230, 240, 250],
    }
}

fn media(file: &str) -> Media {
    Media {
        path: std::env::current_dir().unwrap().join(file),
        duration_ms: 1_000,
        has_audio: true,
    }
}

fn styled() -> TitleStyle {
    TitleStyle {
        font: TitleFont::Mono,
        decoration: TitleDecoration::Outline,
        decoration_color: [12, 21, 100],
    }
}

#[test]
fn captions_validate_time_utf8_bytes_and_controls_without_trimming_text() {
    let utf8 = "я".repeat(MAX_CAPTION_TEXT_BYTES / 2);
    assert_eq!(utf8.len(), MAX_CAPTION_TEXT_BYTES);
    caption(MAX_CAPTION_END_MS - 1, MAX_CAPTION_END_MS, &utf8)
        .validate()
        .unwrap();
    caption(0, 1, " \tПривет \r\n\r\n  мир  \n")
        .validate()
        .unwrap();
    for invalid in [
        caption(0, 0, "same"),
        caption(10, 4, "inverted"),
        caption(99, MAX_CAPTION_END_MS + 1, "too late"),
        caption(50, 100, ""),
        caption(50, 100, " \n \r\n\t "),
        caption(50, 100, "Привет\0"),
        caption(50, 100, "Привет\rмир"),
        caption(50, 100, "A\x01B"),
        caption(50, 100, "A\u{007f}B"),
        caption(50, 100, "A\u{0085}B"),
        caption(50, 100, &(utf8 + "x")),
    ] {
        assert!(invalid.validate().is_err(), "{invalid:?}");
    }
}

#[test]
fn caption_edits_keep_ids_tie_order_overlaps_duration_and_exact_whitespace() {
    let mut timeline = Timeline::default();
    let v1 = timeline.append_video(media("v1.mp4")).unwrap();
    let title_id = timeline.fresh_id().unwrap();
    timeline.titles.push(title(title_id));
    let late = timeline
        .add_caption(caption(900, 1_500, "  финал \t "))
        .unwrap();
    let first = timeline
        .add_caption(caption(650, 950, " первая\r\nвторая "))
        .unwrap();
    let second = timeline
        .add_caption(caption(650, 1_250, " \t третий \n "))
        .unwrap();
    assert_eq!((v1, title_id, late, first, second), (1, 2, 3, 4, 5));
    assert_eq!(
        timeline
            .captions
            .iter()
            .map(|cue| (cue.id, cue.start_ms, cue.end_ms, cue.text.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (first, 650, 950, " первая\nвторая "),
            (second, 650, 1_250, " \t третий \n "),
            (late, 900, 1_500, "  финал \t "),
        ]
    );
    timeline
        .update_caption(late, caption(650, 1_700, " новее "))
        .unwrap();
    assert_eq!(
        timeline
            .captions
            .iter()
            .map(|cue| cue.id)
            .collect::<Vec<_>>(),
        vec![first, second, late]
    );
    let unchanged = timeline.clone();
    assert!(timeline
        .update_caption(first, caption(800, 700, "broken"))
        .is_err());
    assert!(timeline.remove_caption(999).is_err());
    assert_eq!(timeline, unchanged);
    assert_eq!(timeline.duration_ms(), 1_700);
    assert!(timeline.captions_visible);
    timeline.captions_visible = false;
    assert_eq!(timeline.duration_ms(), 1_700);
    assert_eq!(timeline.snap_start(1_247, 0, None, 2_500, 5), 1_250);
    assert_eq!(timeline.snap_start(1_247, 0, Some(second), 2_500, 5), 1_247);
    assert_eq!(
        CaptionText::from(&timeline.captions[1]),
        caption(650, 1_250, " \t третий \n ")
    );

    timeline.remove_caption(late).unwrap();
    assert_eq!(timeline.duration_ms(), 1_250);
    assert_eq!(timeline.fresh_id().unwrap(), 6);
    timeline.validate().unwrap();
}

#[test]
fn import_is_atomic_at_limits_and_uses_fresh_unique_ids() {
    let mut timeline = Timeline::default();
    timeline.append_video(media("v1.mp4")).unwrap();
    let old = timeline.add_caption(caption(700, 1_100, "старый")).unwrap();
    timeline.captions_visible = false;
    let unchanged = timeline.clone();
    assert!(timeline
        .replace_captions(vec![caption(0, 200, "valid"), caption(50, 200, " \n ")])
        .is_err());
    assert!(timeline
        .replace_captions(vec![caption(0, 200, "many"); MAX_CAPTION_CUES + 1])
        .is_err());
    assert_eq!(timeline, unchanged);

    timeline
        .replace_captions(vec![
            caption(900, 1_200, "later"),
            caption(550, 940, "tie one"),
            caption(550, 620, "tie two"),
        ])
        .unwrap();
    assert_eq!(
        timeline
            .captions
            .iter()
            .map(|cue| (cue.id, cue.text.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (old + 2, "tie one"),
            (old + 3, "tie two"),
            (old + 1, "later")
        ]
    );
    assert!(!timeline.captions_visible);
    assert_eq!(timeline.base.clips.len(), 1);

    timeline
        .replace_captions(vec![caption(0, 2, "same"); MAX_CAPTION_CUES])
        .unwrap();
    assert_eq!(timeline.captions.len(), MAX_CAPTION_CUES);
    assert!(timeline.add_caption(caption(10, 20, "over cap")).is_err());
    timeline.validate().unwrap();
    timeline.replace_captions(Vec::new()).unwrap();
    assert!(timeline.captions.is_empty());
    assert!(!timeline.captions_visible);

    let mut full = Timeline::default();
    full.titles.push(title(u64::MAX - 2));
    full.add_caption(caption(10, 20, "existing")).unwrap();
    let unchanged = full.clone();
    assert!(full
        .replace_captions(vec![caption(0, 1, "one"), caption(0, 1, "two")])
        .is_err());
    assert_eq!(full, unchanged);
    full.replace_captions(Vec::new()).unwrap();
    assert!(full.captions.is_empty());
}

#[test]
fn title_sidecar_is_optional_bound_to_titles_and_does_not_change_title_literals() {
    let mut timeline = Timeline::default();
    let video = timeline.append_video(media("v1.mp4")).unwrap();
    let id = timeline.fresh_id().unwrap();
    let old_title = title(id);
    timeline.titles.push(old_title.clone());
    let cue = timeline.add_caption(caption(0, 400, "не титр")).unwrap();

    assert_eq!(
        TitleStyle::default(),
        TitleStyle {
            font: TitleFont::Sans,
            decoration: TitleDecoration::None,
            decoration_color: [0; 3],
        }
    );
    assert_eq!(timeline.title_style(id), TitleStyle::default());
    timeline.set_title_style(id, styled()).unwrap();
    assert_eq!(timeline.title_style(id), styled());
    assert!(timeline.set_title_style(video, styled()).is_err());
    assert!(timeline.set_title_style(cue, styled()).is_err());
    assert_eq!(timeline.titles[0], old_title);
    let literal = serde_json::to_value(&timeline.titles[0]).unwrap();
    assert_eq!(literal.as_object().unwrap().len(), 8);
    assert!(literal.get("style").is_none());

    timeline.set_title_style(id, TitleStyle::default()).unwrap();
    assert!(timeline.title_styles.is_empty());
    timeline
        .set_title_style(
            id,
            TitleStyle {
                font: TitleFont::Sans,
                decoration: TitleDecoration::Box,
                decoration_color: [255; 3],
            },
        )
        .unwrap();
    timeline.titles.clear();
    assert!(timeline.validate().is_err());
    timeline.repair_tracks_fx();
    assert!(timeline.title_styles.is_empty());
    timeline.validate().unwrap();
}

#[test]
fn v8_migration_preserves_native_geometry_and_effects_and_v9_roundtrips_captions() {
    let dir = tempfile::tempdir().unwrap();
    let previous = dir.path().join("v8.kadrs");
    let new = dir.path().join("v9.kadrs");
    let mut original = Timeline::default();
    let a = original.append_video(media("old a.mp4")).unwrap();
    original.append_video(media("old b.mp4")).unwrap();
    let title_id = original.fresh_id().unwrap();
    original.titles.push(title(title_id));
    original
        .set_transition_with_projection(
            a,
            Some((
                TransitionKind::PerspectiveSwing,
                220,
                TransitionProjection {
                    direction: ProjectionDirection::Right,
                    ease: ProjectionEase::Linear,
                    strength: 91,
                },
            )),
        )
        .unwrap();
    original
        .set_motion_blur(
            a,
            Some(MotionBlur {
                amount: 72,
                shutter_degrees: 200,
                quality: BlurQuality::High,
            }),
        )
        .unwrap();
    original.base.clips[0].blur_frames = 4;
    let mut old = json!({"version":8,"timeline":original});
    let object = old["timeline"].as_object_mut().unwrap();
    object.remove("captions");
    object.remove("captions_visible");
    object.remove("title_styles");
    let bytes = serde_json::to_vec(&old).unwrap();
    fs::write(&previous, &bytes).unwrap();

    let mut migrated = Timeline::load(&previous).unwrap();
    assert_eq!(migrated, original);
    assert!(migrated.captions.is_empty());
    assert!(migrated.captions_visible);
    assert_eq!(migrated.title_style(title_id), TitleStyle::default());
    assert_eq!(fs::read(&previous).unwrap(), bytes);

    migrated.set_title_style(title_id, styled()).unwrap();
    migrated
        .add_caption(caption(1_900, 2_500, "  кириллица  \r\n\tмир  "))
        .unwrap();
    migrated.captions_visible = false;
    migrated.save(&new).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&new).unwrap()).unwrap();
    assert_eq!(saved["version"], 10);
    assert_eq!(saved["timeline"]["captions_visible"], false);
    assert_eq!(
        saved["timeline"]["captions"][0]["text"],
        "  кириллица  \n\tмир  "
    );
    assert_eq!(
        saved["timeline"]["title_styles"][title_id.to_string()]["font"],
        "Mono"
    );
    assert_eq!(
        saved["timeline"]["title_styles"][title_id.to_string()]["decoration"],
        "Outline"
    );
    assert_eq!(Timeline::load(&new).unwrap(), migrated);
    assert_eq!(migrated.duration_ms(), 2_500);
}

#[test]
fn loader_sorts_hand_edited_cues_and_cleans_dead_styles_but_rejects_bad_ids_or_text() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("manual.kadrs");
    let mut raw = Timeline::default();
    let base_id = raw.append_video(media("v1.mp4")).unwrap();
    raw.captions = vec![
        CaptionCue {
            id: 8,
            start_ms: 200,
            end_ms: 400,
            text: "later".into(),
        },
        CaptionCue {
            id: 6,
            start_ms: 100,
            end_ms: 300,
            text: " line\r\nnext ".into(),
        },
        CaptionCue {
            id: 4,
            start_ms: 100,
            end_ms: 250,
            text: "same start".into(),
        },
    ];
    raw.title_styles.insert(99, styled());
    assert!(raw.validate().is_err());
    fs::write(
        &file,
        serde_json::to_vec(&json!({"version":9,"timeline":raw})).unwrap(),
    )
    .unwrap();
    let loaded = Timeline::load(&file).unwrap();
    assert!(loaded.title_styles.is_empty());
    assert_eq!(
        loaded.captions.iter().map(|cue| cue.id).collect::<Vec<_>>(),
        vec![6, 4, 8]
    );
    assert_eq!(loaded.captions[0].text, " line\nnext ");

    raw.captions[0].id = base_id;
    fs::write(
        &file,
        serde_json::to_vec(&json!({"version":9,"timeline":raw})).unwrap(),
    )
    .unwrap();
    let error = format!("{:#}", Timeline::load(&file).unwrap_err());
    assert!(error.contains("Duplicate timeline item ID"), "{error}");

    raw.captions[0].id = 8;
    raw.captions[0].text = "\0invalid".into();
    fs::write(
        &file,
        serde_json::to_vec(&json!({"version":9,"timeline":raw})).unwrap(),
    )
    .unwrap();
    let error = format!("{:#}", Timeline::load(&file).unwrap_err());
    assert!(error.contains("control character"), "{error}");
}
