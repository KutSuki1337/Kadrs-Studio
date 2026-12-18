//! Independent workflow isolation: a candidate does not become an active edit
//! when inspected, rejected, or saved as a named revision.
use kadrs::{
    autocut::{plan_autocut, AutoCutOptions},
    autocut_grid::AutoCutGrid,
    branches::BranchStore,
    model::Media,
    rhythm::BeatMarker,
    timeline::{AudioClip, Timeline, Title},
};
use std::fs;

#[test]
fn edited_candidate_is_disposable_until_a_branch_and_checkout_keeps_original() {
    let dir = tempfile::tempdir().unwrap();
    let mut before = Timeline::default();
    before.base.fps = 120;
    let sources: Vec<u64> = (0..3)
        .map(|i| {
            let path = dir.path().join(format!("visual-{i}.mkv"));
            // Opaque local media stand-ins test metadata isolation only.
            // Separate FFmpeg oracles exercise actual source streams/frames.
            fs::write(&path, [i as u8; 23]).unwrap();
            before
                .append_video(Media {
                    path,
                    duration_ms: 8_000,
                    has_audio: true,
                })
                .unwrap()
        })
        .collect();
    let audio_path = dir.path().join("beat source.wav");
    fs::write(&audio_path, b"source bytes remain unchanged").unwrap();
    let audio_id = before.fresh_id().unwrap();
    before.audio.push(AudioClip {
        id: audio_id,
        path: audio_path.clone(),
        source_duration_ms: 9000,
        in_ms: 311,
        out_ms: 7311,
        start_ms: 251,
        gain: 0.83,
        track: 0,
    });
    let markers: Vec<u64> = (0..9).map(|i| 400 * 48 + i * 30_000).collect();
    before
        .set_beat_markers(
            markers
                .iter()
                .enumerate()
                .map(|(i, sample)| BeatMarker {
                    id: i as u64 + 1,
                    sample: *sample,
                })
                .collect(),
        )
        .unwrap();
    let title_id = before.fresh_id().unwrap();
    before.titles.push(Title {
        id: title_id,
        text: "Existing authored title - must not be overwritten".into(),
        start_ms: 45,
        end_ms: 1100,
        x: 0.2,
        y: 0.2,
        size: 0.1,
        color: [255; 3],
    });
    let project = dir.path().join("original.kadrs");
    before.save(&project).unwrap();
    let bytes = fs::read(&project).unwrap();
    let store = BranchStore::for_project(&project).unwrap();
    let grid = AutoCutGrid {
        audio_id,
        samples: markers.clone(),
        confidence: None,
    };
    let options = AutoCutOptions {
        every_beats: 2,
        min_clip_ms: 450,
    };
    let plan = plan_autocut(&before, &grid, &sources, &[], options).unwrap();
    assert_eq!(plan.decisions.len(), 4);
    assert!(plan.timeline.titles.is_empty());
    assert_eq!(plan.timeline.base.fps, before.base.fps);
    assert_eq!(plan.timeline.audio.len(), 1);
    assert_eq!(plan.timeline.audio[0].path, audio_path);
    assert_eq!(plan.timeline.audio[0].in_ms, 460);
    assert_eq!(plan.timeline.audio[0].gain, 0.83);
    assert!(plan.timeline.base.clips.iter().all(|v| v.volume == 0.0));
    // Rejection drops this preview candidate. It cannot create any revision.
    drop(plan);
    assert!(store.list().unwrap().is_empty());
    assert!(!store.directory().exists());
    assert_eq!(fs::read(&project).unwrap(), bytes);
    assert_eq!(Timeline::load(&project).unwrap(), before);

    let plan = plan_autocut(&before, &grid, &sources, &[markers[2]], options).unwrap();
    assert_eq!(plan.decisions.len(), 3);
    assert!(!plan
        .decisions
        .iter()
        .any(|decision| decision.beat_sample == markers[2]));
    let draft = plan.timeline;
    let accepted = store.snapshot("Prism Auto Cut", &draft).unwrap();
    assert_eq!(store.load(accepted.id).unwrap().1, draft);
    assert_eq!(fs::read(&project).unwrap(), bytes);
    assert_eq!(Timeline::load(&project).unwrap(), before);
    let restored = store.restore(accepted.id, &before).unwrap();
    assert_eq!(restored.timeline, draft);
    assert_eq!(
        store.load(restored.safety_revision.unwrap().id).unwrap().1,
        before
    );
    assert_eq!(fs::read(&project).unwrap(), bytes);
    assert_eq!(
        fs::read(&audio_path).unwrap(),
        b"source bytes remain unchanged"
    );
    let stored = dir.path().join("reopened draft.kadrs");
    draft.save(&stored).unwrap();
    assert_eq!(Timeline::load(&stored).unwrap(), draft);
    assert_eq!(
        before.titles[0].text,
        "Existing authored title - must not be overwritten"
    );
}
