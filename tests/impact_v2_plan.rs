use kadrs::{
    impact::{self, ImpactPreset, ImpactPulse, MAX_IMPACT_PULSES},
    impact_v2::{
        plan_impact_from_beats, read_impact_preset_fx, write_impact_preset_fx_new,
        ImpactBeatRequest, ImpactChroma, ImpactChromaDirection, ImpactPresetFx,
    },
    model::Media,
    rhythm::BeatMarker,
    timeline::{AudioClip, Timeline, Title},
};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs};
use tempfile::tempdir;

fn timeline() -> Timeline {
    let mut t = Timeline::default();
    t.titles.push(Title {
        id: 1,
        text: "Точный таймлайн Impact".into(),
        start_ms: 0,
        end_ms: 3_000,
        x: 0.15,
        y: 0.25,
        size: 0.05,
        color: [230, 232, 221],
    });
    t
}

fn beats(t: &mut Timeline, samples: &[u64]) {
    t.set_beat_markers(
        samples
            .iter()
            .enumerate()
            .map(|(i, &sample)| BeatMarker {
                id: 10_000 + i as u64,
                sample,
            })
            .collect(),
    )
    .unwrap();
}

fn shape() -> ImpactPreset {
    ImpactPreset {
        attack_samples: 10,
        hold_samples: 0,
        decay_samples: 20,
        intensity: 0.75,
        flash: 0.5,
        duck: 0.25,
    }
}

fn chroma(offset_samples: i32) -> ImpactChroma {
    ImpactChroma {
        amount: 7,
        direction: ImpactChromaDirection::Left,
        offset_samples,
    }
}

fn request(start_sample: u64, end_sample: u64) -> ImpactBeatRequest {
    ImpactBeatRequest {
        start_sample,
        end_sample,
        stride: 1,
        preset: ImpactPresetFx {
            shape: shape(),
            chroma: None,
        },
    }
}

fn pulse(id: u64, peak: u64) -> ImpactPulse {
    ImpactPulse::from_preset(id, peak, shape()).unwrap()
}

fn deny(t: &Timeline, request: ImpactBeatRequest, needle: &str) {
    let before = t.clone();
    let failure = format!("{:#}", plan_impact_from_beats(t, request).unwrap_err());
    assert!(
        failure.contains(needle),
        "expected {needle:?}, found {failure:?}"
    );
    assert_eq!(*t, before);
}

#[test]
fn review_stride_half_open_peaks_and_atomic_apply_preserve_all_other_authored_state() {
    let dir = tempdir().unwrap();
    let video = dir.path().join("immutable.mp4");
    let audio = dir.path().join("unchanged.wav");
    let project = dir.path().join("stays-unmodified.kadrs");
    fs::write(&video, b"original video source").unwrap();
    fs::write(&audio, b"original independent audio source").unwrap();
    let mut original = timeline();
    original
        .base
        .append(Media {
            path: video.clone(),
            duration_ms: 2_500,
            has_audio: false,
        })
        .unwrap();
    original.titles[0].id = 2;
    original.audio.push(AudioClip {
        id: 77,
        path: audio.clone(),
        source_duration_ms: 4_000,
        in_ms: 729,
        out_ms: 2_076,
        start_ms: 100,
        gain: 0.65,
        track: 0,
    });
    let existing = pulse(47, 74_031);
    original
        .set_impact_state(vec![existing], BTreeMap::from([(47, chroma(-375))]))
        .unwrap();
    // Test that sorting is independent of insertion order. End is excluded.
    beats(
        &mut original,
        &[
            48_017, 17_503, 53_001, 59_990, 31_703, 24_001, 12_020, 60_001, 12_000,
        ],
    );
    let before = original.clone();
    original.save(&project).unwrap();
    let file = fs::read(&project).unwrap();

    let request = ImpactBeatRequest {
        start_sample: 12_001,
        end_sample: 60_001,
        stride: 2,
        preset: ImpactPresetFx {
            shape: ImpactPreset {
                attack_samples: 96,
                hold_samples: 48,
                decay_samples: 144,
                ..shape()
            },
            chroma: Some(chroma(125)),
        },
    };
    let draft = plan_impact_from_beats(&original, request).unwrap();
    assert_eq!(draft.picked_peaks, [24_001, 48_017]);
    assert_eq!(draft.in_range_count, 7);
    assert_eq!(draft.skipped_edges, 2);
    assert!(draft.picked_peaks.iter().all(|p| p % 48 != 0));

    let preview = draft.preview_timeline(&original).unwrap();
    assert_eq!(original, before);
    assert_eq!(preview.impact_pulses[2], existing);
    assert_eq!(preview.impact_chroma.get(&47), Some(&chroma(-375)));
    let first = existing.id + 1;
    for (i, peak) in [24_001, 48_017].into_iter().enumerate() {
        let id = first + i as u64;
        assert_eq!(
            preview.impact_pulses[i],
            ImpactPulse::from_preset(id, peak, request.preset.shape).unwrap()
        );
        assert_eq!(
            preview.impact_chroma.get(&id),
            request.preset.chroma.as_ref()
        );
    }
    let mut only_impact = before.clone();
    only_impact.impact_pulses = preview.impact_pulses.clone();
    only_impact.impact_chroma = preview.impact_chroma.clone();
    assert_eq!(preview, only_impact);
    assert_eq!(preview.duration_ms(), before.duration_ms());
    assert_eq!(draft.apply(&mut original).unwrap(), 2);
    assert_eq!(original, preview);
    assert!(format!("{:#}", draft.apply(&mut original).unwrap_err()).contains("stale"));
    assert_eq!(original, preview);
    assert_eq!(fs::read(&project).unwrap(), file);
    assert_eq!(fs::read(&video).unwrap(), b"original video source");
    assert_eq!(
        fs::read(&audio).unwrap(),
        b"original independent audio source"
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
}

#[test]
fn nominal_windows_touch_but_never_overlap_repeat_or_ignore_signed_chroma() {
    let mut t = timeline();
    beats(&mut t, &[130, 100]);
    let accepted = plan_impact_from_beats(&t, request(90, 150)).unwrap();
    assert_eq!(accepted.picked_peaks, [100, 130]);
    assert_eq!(accepted.skipped_edges, 0);
    assert!(accepted
        .preview_timeline(&t)
        .unwrap()
        .impact_chroma
        .is_empty());

    beats(&mut t, &[100, 129]);
    deny(
        &t,
        request(0, 500),
        "sample 129 overlaps proposed Impact window at sample 100",
    );
    beats(&mut t, &[100]);
    t.set_impact_pulses(vec![pulse(9, 100)]).unwrap();
    deny(
        &t,
        request(0, 500),
        "sample 100 overlaps existing Impact window at sample 100",
    );

    // The old nominal window is [190,220). Only its negative chroma offset
    // interferes with the new [135,165) envelope.
    beats(&mut t, &[145]);
    t.set_impact_state(vec![pulse(9, 200)], BTreeMap::from([(9, chroma(-70))]))
        .unwrap();
    deny(
        &t,
        request(0, 500),
        "sample 145 overlaps existing Impact window at sample 200",
    );

    // Positive offset on proposed marker shifts it into the old window.
    t.set_impact_state(vec![pulse(9, 200)], BTreeMap::new())
        .unwrap();
    beats(&mut t, &[100]);
    let mut later = request(0, 500);
    later.preset.chroma = Some(chroma(90));
    deny(
        &t,
        later,
        "sample 100 overlaps existing Impact window at sample 200",
    );

    // A conservative window reserves even the space between base and
    // shifted sub-effects of the same event. This avoids double edits.
    beats(&mut t, &[145]);
    t.set_impact_state(vec![pulse(9, 200)], BTreeMap::from([(9, chroma(-120))]))
        .unwrap();
    deny(
        &t,
        request(0, 500),
        "sample 145 overlaps existing Impact window at sample 200",
    );

    // Earlier authored content remains present even if later trimmed out.
    beats(&mut t, &[143_950]);
    t.set_impact_state(vec![pulse(9, 144_050)], BTreeMap::from([(9, chroma(-200))]))
        .unwrap();
    deny(
        &t,
        request(0, 144_000),
        "sample 143950 overlaps existing Impact window at sample 144050",
    );
}

#[test]
fn invalid_ranges_empty_markers_edges_and_inactive_presets_are_explicit() {
    let mut t = timeline();
    deny(&t, request(0, 100), "No committed beat markers");
    beats(&mut t, &[20, 100, 250, 300, 144_000]);
    for (start, end) in [(0, 0), (400, 200), (0, 144_001), (0, u64::MAX)] {
        deny(&t, request(start, end), "within the programme canvas");
    }
    for invalid in [0, 17, u8::MAX] {
        deny(
            &t,
            ImpactBeatRequest {
                stride: invalid,
                ..request(0, 300)
            },
            "stride",
        );
    }
    let mut early = request(0, 300);
    early.preset.chroma = Some(chroma(-25));
    let draft = plan_impact_from_beats(&t, early).unwrap();
    assert_eq!(draft.picked_peaks, [100, 250]);
    assert_eq!(draft.in_range_count, 3);
    assert_eq!(draft.skipped_edges, 1);
    early.end_sample = 35;
    deny(&t, early, "1 edge skips");

    let mut delayed = request(250, 300);
    delayed.preset.chroma = Some(chroma(30));
    // At 250, the unshifted attack already lies before range start.
    deny(&t, delayed, "1 edge skips");
    delayed.start_sample = 240;
    assert_eq!(
        plan_impact_from_beats(&t, delayed).unwrap().picked_peaks,
        [250]
    );
    delayed.end_sample = 299;
    deny(&t, delayed, "1 edge skips");

    let mut off = request(0, 300);
    off.preset.shape.intensity = 0.0;
    off.preset.chroma = Some(chroma(0));
    deny(&t, off, "positive intensity");
    off.preset.shape.intensity = f32::NAN;
    deny(&t, off, "finite");

    let mut chroma_only = request(0, 300);
    chroma_only.preset.shape = ImpactPreset {
        intensity: 0.125,
        flash: 0.0,
        duck: 0.0,
        ..shape()
    };
    chroma_only.preset.chroma = Some(chroma(0));
    deny(&t, chroma_only, "cannot reach one chroma sample");
    chroma_only.preset.chroma.as_mut().unwrap().amount = 8;
    assert!(!plan_impact_from_beats(&t, chroma_only)
        .unwrap()
        .picked_peaks
        .is_empty());

    let mut broken = t.clone();
    broken.beat_markers.push(broken.beat_markers[0]);
    deny(&broken, request(0, 300), "Invalid edit beat markers");
}

#[test]
fn strict_budget_and_checked_id_allocation_are_all_or_nothing() {
    let mut t = timeline();
    let occupied: Vec<_> = (0..(MAX_IMPACT_PULSES as u64 - 1))
        .map(|i| pulse(i + 20, 10_000 + i * 1_000))
        .collect();
    t.set_impact_pulses(occupied.clone()).unwrap();
    beats(&mut t, &[50_007, 60_011]);
    deny(&t, request(0, 100_000), "16 Impact marker project budget");
    let candidate = plan_impact_from_beats(&t, request(0, 55_000))
        .unwrap()
        .preview_timeline(&t)
        .unwrap();
    assert_eq!(candidate.impact_pulses.len(), 16);
    assert_eq!(&candidate.impact_pulses[..15], &occupied);

    // A pulse may own the ordinary timeline allocator's next ID; the
    // independent Impact allocation must not produce that duplicate.
    let mut distinct = timeline();
    let collision = distinct.fresh_id().unwrap();
    distinct
        .set_impact_pulses(vec![pulse(collision, 70_007)])
        .unwrap();
    beats(&mut distinct, &[50_007]);
    let before = distinct.clone();
    let draft = plan_impact_from_beats(&distinct, request(0, 100_000)).unwrap();
    assert_eq!(draft.apply(&mut distinct).unwrap(), 1);
    assert_eq!(distinct.impact_pulses[0].id, collision + 1);
    assert_eq!(distinct.impact_pulses[1], before.impact_pulses[0]);

    let mut near = timeline();
    near.set_impact_pulses(vec![pulse(u64::MAX - 1, 70_007)])
        .unwrap();
    beats(&mut near, &[50_007, 60_011]);
    assert_eq!(
        plan_impact_from_beats(&near, request(0, 55_000))
            .unwrap()
            .preview_timeline(&near)
            .unwrap()
            .impact_pulses[0]
            .id,
        u64::MAX
    );
    deny(&near, request(0, 100_000), "No more Impact marker IDs");
}

#[test]
fn full_current_snapshot_rejects_stale_reviews_and_public_display_cannot_rewrite_peaks() {
    let mut t = timeline();
    beats(&mut t, &[24_001, 48_017]);
    let draft = plan_impact_from_beats(&t, request(0, 100_000)).unwrap();
    for changed in [
        {
            let mut c = t.clone();
            c.beat_markers[0].sample += 1;
            c
        },
        {
            let mut c = t.clone();
            c.titles[0].x += 0.01;
            c
        },
        {
            let mut c = t.clone();
            c.titles[0].end_ms += 1;
            c
        },
        {
            let mut c = t.clone();
            c.set_impact_pulses(vec![pulse(9, 70_009)]).unwrap();
            c
        },
    ] {
        let mut current = changed.clone();
        assert!(format!("{:#}", draft.preview_timeline(&current).unwrap_err()).contains("stale"));
        assert!(format!("{:#}", draft.apply(&mut current).unwrap_err()).contains("stale"));
        assert_eq!(current, changed);
    }
    let old = t.clone();
    let mut inconsistent = draft.clone();
    inconsistent.picked_peaks[0] += 1;
    assert!(format!("{:#}", inconsistent.apply(&mut t).unwrap_err()).contains("review peaks"));
    assert_eq!(t, old);
    // Dropping a review is a pure cancellation, not a hidden pending edit.
    drop(draft);
    assert_eq!(t, old);
}

#[test]
fn portable_preset_v1_is_identical_v2_is_strict_and_write_never_clobbers() {
    let dir = tempdir().unwrap();
    let old = dir.path().join("legacy.kimpact");
    let compat = dir.path().join("compatible.KIMPACT");
    let new = dir.path().join("shift.kimpact");
    let legacy = ImpactPresetFx {
        shape: shape(),
        chroma: None,
    };
    impact::write_preset_new(&old, &legacy.shape).unwrap();
    write_impact_preset_fx_new(&compat, &legacy).unwrap();
    assert_eq!(fs::read(&old).unwrap(), fs::read(&compat).unwrap());
    assert_eq!(read_impact_preset_fx(&old).unwrap(), legacy);
    assert_eq!(impact::read_preset(&compat).unwrap(), legacy.shape);

    let extended = ImpactPresetFx {
        chroma: Some(chroma(-9_600)),
        ..legacy
    };
    write_impact_preset_fx_new(&new, &extended).unwrap();
    assert_eq!(read_impact_preset_fx(&new).unwrap(), extended);
    assert!(impact::read_preset(&new).is_err());
    let bytes = fs::read(&new).unwrap();
    let data: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(data["format"], "kadrs.impact");
    assert_eq!(data["version"], 2);
    assert_eq!(data["chroma"]["direction"], "left");
    assert_eq!(data["chroma"]["offset_samples"], -9_600);
    assert_eq!(data.as_object().unwrap().len(), 4);
    assert!(write_impact_preset_fx_new(&new, &legacy).is_err());
    assert!(write_impact_preset_fx_new(&new, &extended).is_err());
    assert_eq!(fs::read(&new).unwrap(), bytes);

    let malformed = dir.path().join("bad.kimpact");
    for value in [
        {
            let mut v = data.clone();
            v["version"] = json!(1);
            v
        },
        {
            let mut v = data.clone();
            v["version"] = json!(3);
            v
        },
        {
            let mut v = data.clone();
            v.as_object_mut().unwrap().remove("chroma");
            v
        },
        {
            let mut v = data.clone();
            v["chroma"] = Value::Null;
            v
        },
        {
            let mut v = data.clone();
            v["version"] = json!(1);
            v["chroma"] = Value::Null;
            v
        },
        {
            let mut v = data.clone();
            v["chroma"]["direction"] = json!("Left");
            v
        },
        {
            let mut v = data.clone();
            v["chroma"]["amount"] = json!(0);
            v
        },
        {
            let mut v = data.clone();
            v["chroma"]["amount"] = json!(13);
            v
        },
        {
            let mut v = data.clone();
            v["chroma"]["offset_samples"] = json!(-9_601);
            v
        },
        {
            let mut v = data.clone();
            v["chroma"]["offset_samples"] = json!(i32::MIN);
            v
        },
        {
            let mut v = data.clone();
            v["peak_sample"] = json!(14);
            v
        },
        {
            let mut v = data.clone();
            v["chroma"]["image_path"] = json!("file.png");
            v
        },
        {
            let mut v = data.clone();
            v["shape"]["id"] = json!(123);
            v
        },
    ] {
        fs::write(&malformed, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(
            read_impact_preset_fx(&malformed).is_err(),
            "unexpected read of {value}"
        );
    }
    let serialized = serde_json::to_string(&data).unwrap();
    let duplicate = format!("{{\"chroma\":{},{}", data["chroma"], &serialized[1..]);
    fs::write(&malformed, duplicate).unwrap();
    assert!(
        format!("{:#}", read_impact_preset_fx(&malformed).unwrap_err()).contains("duplicate field")
    );
    fs::write(&malformed, vec![b' '; 4 * 1024 + 1]).unwrap();
    assert!(read_impact_preset_fx(&malformed).is_err());
    let invalid = dir.path().join("no-output.kimpact");
    let out_of_bounds = ImpactPresetFx {
        chroma: Some(chroma(9_601)),
        ..extended
    };
    assert!(write_impact_preset_fx_new(&invalid, &out_of_bounds).is_err());
    assert!(!invalid.exists());
    assert!(write_impact_preset_fx_new(&dir.path().join("wrong.json"), &extended).is_err());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 4);
}

#[cfg(unix)]
#[test]
fn preset_links_are_not_read_or_replaced() {
    let dir = tempdir().unwrap();
    let original = dir.path().join("original.kimpact");
    let link = dir.path().join("link.kimpact");
    let preset = ImpactPresetFx {
        chroma: Some(chroma(0)),
        ..ImpactPresetFx::default()
    };
    write_impact_preset_fx_new(&original, &preset).unwrap();
    let before = fs::read(&original).unwrap();
    std::os::unix::fs::symlink(&original, &link).unwrap();
    assert!(read_impact_preset_fx(&link).is_err());
    assert!(write_impact_preset_fx_new(&link, &preset).is_err());
    assert_eq!(fs::read(&original).unwrap(), before);
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
}
