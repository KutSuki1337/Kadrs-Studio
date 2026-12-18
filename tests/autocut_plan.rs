use anyhow::Result;
use kadrs::autocut::{
    plan_autocut, AutoCutOptions, MAX_AUTOCUT_DECISIONS, MAX_AUTOCUT_DURATION_MS,
};
use kadrs::autocut_grid::AutoCutGrid;
use kadrs::branches::BranchStore;
use kadrs::model::Media;
use kadrs::retime::Retime;
use kadrs::timeline::{AudioClip, Timeline, Title, TrackKind, TransitionKind};
use serde_json::Value;
use std::fs;
use std::path::Path;

const RATE: u64 = 48_000;
const STRIDE: u64 = 24_000;
const AUDIO_START_MS: u64 = 701;
const SOURCE_AUDIO_IN_MS: u64 = 1_333;
const LEAD_MS: u64 = 900;

fn fixture(dir: &Path) -> Result<(Timeline, [u64; 3], u64)> {
    let mut t = Timeline::default();
    t.base.width = 352;
    t.base.height = 198;
    t.base.fps = 29;
    let mut video = [0; 3];
    for (i, id) in video.iter_mut().enumerate() {
        let path = dir.join(format!("Исходник #{i}.mp4"));
        fs::write(&path, format!("no decode, fixture {i}"))?;
        *id = t.append_video(Media {
            path,
            duration_ms: 30_000,
            has_audio: true,
        })?;
        t.trim_video(i, 600 + i as u64 * 700, 25_100 + i as u64 * 700)?;
        t.base.clips[i].blur_frames = 4;
        t.base.clips[i].volume = 0.63;
    }
    t.set_gap_before(video[0], 350)?;
    let audio_id = t.fresh_id()?;
    let path = dir.join("Аудио #1.wav");
    fs::write(&path, b"no decode, chosen track")?;
    t.audio.push(AudioClip {
        id: audio_id,
        path,
        source_duration_ms: 60_000,
        in_ms: SOURCE_AUDIO_IN_MS,
        out_ms: 54_000,
        start_ms: AUDIO_START_MS,
        gain: 0.74,
        track: 1,
    });
    let unrelated = t.fresh_id()?;
    t.audio.push(AudioClip {
        id: unrelated,
        path: dir.join("unrelated.wav"),
        source_duration_ms: 20_000,
        in_ms: 1_100,
        out_ms: 12_000,
        start_ms: 1_500,
        gain: 1.8,
        track: 0,
    });
    t.titles.push(Title {
        id: t.fresh_id()?,
        text: "Не переносится".into(),
        start_ms: 0,
        end_ms: 1_500,
        x: 0.2,
        y: 0.2,
        size: 0.1,
        color: [250, 250, 250],
    });
    t.validate()?;
    Ok((t, video, audio_id))
}

fn grid(audio_id: u64, count: u64, anchor_fraction: u64) -> AutoCutGrid {
    let jitter = [0_i64, 183, -107, 241, -172, 37, 81, -251];
    let head = (AUDIO_START_MS + LEAD_MS) * 48 + anchor_fraction;
    AutoCutGrid {
        audio_id,
        samples: (0..count)
            .map(|i| {
                (head + i * STRIDE)
                    .checked_add_signed(jitter[(i % 8) as usize])
                    .unwrap()
            })
            .collect(),
        confidence: None,
    }
}

fn options(every_beats: u8, min_clip_ms: u64) -> AutoCutOptions {
    AutoCutOptions {
        every_beats,
        min_clip_ms,
    }
}

// Independent integer oracle: exhaustive nearest point in the small
// neighborhood, preferring the later index for exact ties.
fn closest(cost: impl Fn(u64) -> u64, center: u64) -> u64 {
    let hi = center + 2;
    (center.saturating_sub(2)..=hi)
        .min_by_key(|&n| (cost(n), hi - n))
        .unwrap()
}

#[test]
fn native_frames_and_selected_audio_clock_are_exact_without_mutating_authored_state() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let (mut original, [a, b, _], audio) = fixture(dir.path())?;
    for (fps, fraction) in [(24, 23), (29, 24), (60, 25), (119, 17), (120, 1), (240, 24)] {
        original.base.fps = fps;
        let before = original.clone();
        let authored_bytes = serde_json::to_vec(&original)?;
        let grid = grid(audio, 11, fraction);
        grid.validate()?;
        let plan = plan_autocut(&original, &grid, &[b, a], &[], options(2, 400))?;
        assert_eq!(
            plan,
            plan_autocut(&original, &grid, &[b, a], &[], options(2, 400))?
        );
        assert_eq!(original, before);
        assert_eq!(serde_json::to_vec(&original)?, authored_bytes);

        let out = plan.timeline;
        let decisions = plan.decisions;
        assert_eq!(decisions.len(), 5);
        assert_eq!(
            (out.base.width, out.base.height, out.base.fps),
            (352, 198, fps)
        );
        assert_eq!(out.audio.len(), 1);
        assert_eq!(
            (out.audio[0].start_ms, out.audio[0].gain, out.audio[0].track),
            (0, 0.74, 0)
        );
        assert_eq!(out.audio[0].path, original.audio[0].path);
        assert_eq!(out.audio[0].source_duration_ms, 60_000);
        assert!(out.titles.is_empty() && out.transitions.is_empty() && out.v1_gaps.is_empty());
        assert!(out.detached_audio.is_empty());

        let anchor = grid.samples[0];
        let anchor_ms = closest(|ms| (ms * 48).abs_diff(anchor), anchor / 48);
        assert_eq!(
            out.audio[0].in_ms,
            SOURCE_AUDIO_IN_MS + anchor_ms - AUDIO_START_MS
        );
        assert_eq!(out.audio[0].duration_ms(), out.duration_ms());
        assert!((anchor_ms * 48).abs_diff(anchor) <= 24);
        assert_eq!(
            decisions[0].error_samples,
            if fraction < 24 {
                -(fraction as i64)
            } else {
                (48 - fraction) as i64
            }
        );
        let fps = u64::from(fps);
        let span = out.video_spans();
        let mut next_in = [original.base.clips[1].in_ms, original.base.clips[0].in_ms];
        for (i, d) in decisions.iter().enumerate() {
            let at = grid.samples[i * 2];
            let title_end = grid.samples[(i + 1) * 2];
            let scaled = (at - anchor) * fps;
            let f = closest(|f| (f * RATE).abs_diff(scaled), scaled / RATE);
            let scaled_end = (title_end - anchor) * fps;
            let f_end = closest(|f| (f * RATE).abs_diff(scaled_end), scaled_end / RATE);
            let first = closest(|ms| (ms * fps).abs_diff(f * 1000), f * 1000 / fps);
            let end = closest(|ms| (ms * fps).abs_diff(f_end * 1000), f_end * 1000 / fps);
            let exact = closest(|s| (s * fps).abs_diff(f * RATE), f * RATE / fps);
            let pick = i % 2;
            assert_eq!(d.source_id, [b, a][pick]);
            assert_eq!(d.source_in_ms, next_in[pick]);
            next_in[pick] += end - first;
            assert_eq!(d.source_out_ms, next_in[pick]);
            assert_eq!(
                (d.beat_sample, d.frame, d.start_ms, d.end_ms),
                (at, f, first, end)
            );
            assert_eq!(d.error_samples, (anchor_ms * 48 + exact) as i64 - at as i64);
            assert!(d.error_samples.unsigned_abs() <= RATE.div_ceil(fps * 2) + 24);
            assert_eq!((span[i].start_ms, span[i].end_ms), (first, end));
            assert_eq!(
                (out.base.clips[i].volume, out.base.clips[i].blur_frames),
                (0.0, 0)
            );
        }
        let expected_guides: Vec<_> = grid
            .samples
            .iter()
            .map(|s| s.saturating_sub(anchor_ms * 48))
            .take_while(|&s| s <= out.duration_ms() * 48)
            .collect();
        assert_eq!(
            out.beat_markers
                .iter()
                .map(|b| b.sample)
                .collect::<Vec<_>>(),
            expected_guides
        );
        out.validate()?;
    }
    Ok(())
}

#[test]
fn exact_tie_prefers_later_frame_and_short_final_stride_keeps_tail() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut t, [a, b, _], audio) = fixture(dir.path())?;
    t.base.fps = 29; // one 500 ms beat is exactly 14.5 project frames
    let head = (AUDIO_START_MS + LEAD_MS) * 48;
    let grid = AutoCutGrid {
        audio_id: audio,
        samples: (0..8).map(|i| head + i * STRIDE).collect(),
        confidence: Some(0.9),
    };
    let p = plan_autocut(&t, &grid, &[a, b], &[], options(3, 400))?;
    assert_eq!(
        p.decisions.iter().map(|d| d.frame).collect::<Vec<_>>(),
        [0, 44, 87]
    );
    assert_eq!(
        p.decisions
            .iter()
            .map(|d| d.beat_sample)
            .collect::<Vec<_>>(),
        [head, head + 3 * STRIDE, head + 6 * STRIDE]
    );
    // Final 0.5 s remains an authored section, even though cadence is 3 beats.
    assert_eq!(p.timeline.duration_ms(), 3517);
    assert_eq!(p.decisions[1].error_samples, 828);
    Ok(())
}

#[test]
fn exclusions_recompute_exact_starts_and_do_not_delete_rhythm_guides() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (t, [a, b, c], audio) = fixture(dir.path())?;
    let grid = grid(audio, 11, 0);
    let initial = plan_autocut(&t, &grid, &[a, b, c], &[], options(2, 400))?;
    let omitted = grid.samples[4];
    let after = plan_autocut(&t, &grid, &[a, b, c], &[omitted], options(2, 400))?;
    let beat_guide = omitted - grid.samples[0];
    assert_eq!(initial.timeline.beat_markers, after.timeline.beat_markers);
    assert!(after
        .timeline
        .beat_markers
        .iter()
        .any(|b| b.sample == beat_guide));
    assert_eq!(after.decisions.len(), initial.decisions.len() - 1);
    let uses: Vec<_> = after.decisions.iter().map(|d| d.source_id).collect();
    assert_eq!(uses, [a, b, c, a]);
    assert_eq!(
        after.decisions[0].source_out_ms,
        after.decisions[3].source_in_ms
    );
    assert_eq!(after.decisions[1].start_ms, initial.decisions[1].start_ms);
    assert_eq!(after.decisions[1].end_ms, initial.decisions[2].end_ms);
    assert_eq!(after.timeline.duration_ms(), initial.timeline.duration_ms());
    assert!(!after.decisions.iter().any(|d| d.beat_sample == omitted));
    for exclusions in [
        vec![grid.samples[0]],
        vec![*grid.samples.last().unwrap()],
        vec![grid.samples[3]],
        vec![omitted, omitted],
        vec![omitted + 1],
    ] {
        assert!(plan_autocut(&t, &grid, &[a, b, c], &exclusions, options(2, 400)).is_err());
    }
    assert!(plan_autocut(
        &t,
        &grid,
        &[a, b, c],
        &[grid.samples[2], omitted, grid.samples[6]],
        options(2, 400)
    )
    .is_err());
    Ok(())
}

#[test]
fn refuses_policy_or_handle_conflicts_instead_of_skipping_or_reusing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut t, [a, b, c], audio) = fixture(dir.path())?;
    let grid = grid(audio, 11, 0);
    let o = options(2, 400);
    for ids in [vec![a], vec![a, a], vec![a, 7000]] {
        assert!(plan_autocut(&t, &grid, &ids, &[], o).is_err());
    }
    for bad in [
        options(0, 400),
        options(5, 400),
        options(2, 249),
        options(2, 3_001),
    ] {
        assert!(plan_autocut(&t, &grid, &[a, b], &[], bad).is_err());
    }
    let fail = plan_autocut(&t, &grid, &[a, b], &[], options(2, 1400)).unwrap_err();
    assert!(fail.to_string().contains("короче"));
    let frame_collision = {
        let mut low = t.clone();
        low.base.fps = 1;
        plan_autocut(&low, &grid, &[a, b], &[], options(1, 250)).unwrap_err()
    };
    assert!(frame_collision.to_string().contains("короче"));
    t.trim_video(0, 600, 2_100)?; // first pick fits, its next insufficient (no looping).
    let fail = plan_autocut(&t, &grid, &[a, b], &[], o).unwrap_err();
    assert!(fail.to_string().contains("доступно"));

    t.trim_video(0, 600, 25_100)?;
    t.set_primary_retime(a, Retime::Forward { speed: 0.5 })?;
    assert!(plan_autocut(&t, &grid, &[a, b], &[], o).is_err());
    t.set_primary_retime(a, Retime::default())?;
    t.set_transition(a, Some((TransitionKind::Dissolve, 150)))?;
    assert!(plan_autocut(&t, &grid, &[a, c], &[], o).is_err());
    assert!(plan_autocut(&t, &grid, &[b, c], &[], o).is_err());
    t.set_transition(a, None)?;

    let lane = t.detach_source_audio(c, 1, 0)?;
    assert!(plan_autocut(&t, &grid, &[a, c], &[], o).is_err());
    let mut detached_grid = grid.clone();
    detached_grid.audio_id = lane;
    assert!(plan_autocut(&t, &detached_grid, &[a, b], &[], o).is_err());
    t.restore_source_audio(lane)?;
    t.audio[0].gain = 0.0;
    assert!(plan_autocut(&t, &grid, &[a, b], &[], o)
        .unwrap_err()
        .to_string()
        .contains("выше нуля"));
    t.audio[0].gain = 0.74;
    t.set_track_enabled(TrackKind::Audio, 1, false)?;
    assert!(plan_autocut(&t, &grid, &[a, b], &[], o).is_err());
    Ok(())
}

#[test]
fn caps_decisions_and_refuses_tail_that_would_borrow_selected_audio_handles() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut t, [a, b, _], audio) = fixture(dir.path())?;
    let mut long = grid(audio, 91, 0);
    // The chosen range is exactly 45 s (final jitter is adjusted below).
    let final_beat = long.samples[0] + MAX_AUTOCUT_DURATION_MS * 48;
    *long.samples.last_mut().unwrap() = final_beat;
    let mut too_many = long.clone();
    too_many.samples.truncate(20);
    assert!(plan_autocut(&t, &too_many, &[a, b], &[], options(1, 250))
        .unwrap_err()
        .to_string()
        .contains("отрезков"));
    let cap = plan_autocut(&t, &long, &[a, b], &[], options(4, 250));
    // 91 beats, every fourth is still >18 cuts, so the full selection must fail,
    // not silently shorten the exported sound or switch to another cadence.
    assert!(cap.is_err());
    // An exact 18-cut plan must work when the source handles can cover it.
    too_many.samples.truncate(MAX_AUTOCUT_DECISIONS + 1);
    let plan = plan_autocut(&t, &too_many, &[a, b], &[], options(1, 250))?;
    assert_eq!(plan.decisions.len(), MAX_AUTOCUT_DECISIONS);

    t.base.fps = 24;
    let head = (AUDIO_START_MS + LEAD_MS) * 48;
    let full = AutoCutGrid {
        audio_id: audio,
        samples: (0..5).map(|i| head + i * 24_300).collect(), // 2025 ms, rounds to 49 frames
        confidence: None,
    };
    t.audio[0].out_ms = SOURCE_AUDIO_IN_MS + LEAD_MS + 2_026;
    assert!(plan_autocut(&t, &full, &[a, b], &[], options(1, 400))
        .unwrap_err()
        .to_string()
        .contains("последний кадр"));
    let mut wrong = full;
    wrong.samples = wrong.samples.iter().map(|s| s + (1_000 * 48)).collect();
    assert!(plan_autocut(&t, &wrong, &[a, b], &[], options(1, 400))
        .unwrap_err()
        .to_string()
        .contains("Сетка выходит"));
    Ok(())
}

#[test]
fn candidate_round_trips_as_an_ordinary_branch_without_replacing_main_project() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (t, [a, b, _], audio) = fixture(dir.path())?;
    let project = dir.path().join("original.kadrs");
    t.save(&project)?;
    let main = fs::read(&project)?;
    let p = plan_autocut(&t, &grid(audio, 11, 24), &[b, a], &[], options(2, 400))?;
    let store = BranchStore::for_project(&project)?;
    let snapshot = store.snapshot("Авточерновик", &p.timeline)?;
    assert_eq!(store.load(snapshot.id)?.1, p.timeline);
    assert_eq!(fs::read(&project)?, main);
    assert_eq!(Timeline::load(&project)?, t);

    let independent = dir.path().join("candidate.kadrs");
    p.timeline.save(&independent)?;
    let doc: Value = serde_json::from_slice(&fs::read(&independent)?)?;
    assert_eq!(doc["version"], 12); // normal project with existing Rhythm guides
    assert_eq!(Timeline::load(&independent)?, p.timeline);
    Ok(())
}
