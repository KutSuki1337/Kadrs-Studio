//! Model and actual source-witness tests; render/video IDs/PCM run separately.
use anyhow::{ensure, Result};
use kadrs::{
    cue_draft::SourceSeal,
    event_markers::EventMarker,
    grade::ColorGrade,
    impact::ImpactPulse,
    killfeed_source::Stamp,
    media::{command, MediaTools},
    model::{Clip, Media},
    native_v1::{NativeClip, NativeSpan, NativeV1},
    rhythm::BeatMarker,
    three_point::{OverwriteOutcome, OverwritePlan},
    three_point_source::SourceProof,
    timeline::{AudioClip, Timeline, Title},
};
use serde_json::Value;
use std::{fs, path::Path, sync::atomic::AtomicBool};

const TARGET: u64 = 40;

fn synthetic_path(dir: &Path, name: &str, duration_ms: u64, has_audio: bool) -> Media {
    Media {
        path: dir.join(name),
        duration_ms,
        has_audio,
    }
}

fn as_base(id: u64, media: Media, volume: f32) -> Clip {
    Clip {
        id,
        in_ms: 0,
        out_ms: media.duration_ms,
        media,
        volume,
        blur_frames: 0,
    }
}

fn cut(dir: &Path, target: Media, fps: u32) -> Result<Timeline> {
    let mut t = Timeline::default();
    t.base.fps = fps;
    t.base.width = 96;
    t.base.height = 64;
    let neighbor = synthetic_path(dir, "unchanged-neighbors.mp4", 5_000, false);
    t.base.clips = vec![
        as_base(10, neighbor.clone(), 1.0),
        as_base(TARGET, target, 0.42),
        as_base(41, neighbor, 1.25),
    ];
    let native = NativeV1 {
        fps,
        clips: vec![
            NativeClip {
                id: 10,
                gap: 0,
                source_in: 5,
                source_out: 27,
            },
            NativeClip {
                id: TARGET,
                gap: 3,
                source_in: 7,
                source_out: 83,
            },
            NativeClip {
                id: 41,
                gap: 5,
                source_in: 19,
                source_out: 37,
            },
        ],
    };
    native.apply_projection(&mut t)?;
    t.native_v1 = Some(native);
    t.v1_gaps.insert(10, 0); // lawful explicit shadow, not to be silently erased
    t.audio.push(AudioClip {
        id: 500,
        path: dir.join("independent-stem.wav"),
        source_duration_ms: 2_000,
        in_ms: 50,
        out_ms: 740,
        start_ms: 80,
        gain: 0.6,
        track: 0,
    });
    t.color_grades.insert(
        41,
        ColorGrade {
            contrast: 1.15,
            ..Default::default()
        },
    );
    t.set_beat_markers(vec![BeatMarker {
        id: 78,
        sample: 10_000,
    }])?;
    t.validate()?;
    Ok(t)
}

#[test]
fn plans_only_strict_interior_without_rounding_at_24_60_120_or_implicit_mode_switch() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let target = synthetic_path(root.path(), "target.mp4", 4_000, true);
    let incoming = synthetic_path(root.path(), "incoming.mp4", 4_000, false);
    for fps in [24, 60, 120] {
        let t = cut(root.path(), target.clone(), fps)?;
        let p = OverwritePlan::new(&t, TARGET, &incoming, 9, 10, 37)?;
        assert_eq!(p.fps(), fps);
        assert_eq!(p.target_media(), &target);
        assert_eq!(p.incoming_media(), &incoming);
        assert_eq!(p.target_range(), 25..101);
        assert_eq!(p.source_range(), 9..10);
        assert_eq!(p.program_range(), 37..38);
        assert_eq!(p, OverwritePlan::new(&t, TARGET, &incoming, 9, 10, 37)?);
        assert_eq!(t.native_v1.as_ref().unwrap().spans()?[1].source_in, 7);
        // Program range is exactly half-open. Cutting on either boundary
        // is not this Overwrite, even if the nominal duration is known.
        for (src_in, src_out, program_in) in [
            (9, 10, 22),
            (9, 10, 24),
            (9, 10, 25),
            (9, 10, 100),
            (9, 10, 101),
            (9, 10, 103),
            (9, 9, 37),
            (10, 9, 37),
            (9, 11, u64::MAX),
            (9, u64::MAX, 37),
        ] {
            assert!(
                OverwritePlan::new(&t, TARGET, &incoming, src_in, src_out, program_in).is_err()
            );
        }
        let one_from_end = OverwritePlan::new(&t, TARGET, &incoming, 0, 1, 99)?;
        assert_eq!(one_from_end.program_range(), 99..100);
        let mut legacy = t.clone();
        legacy.native_v1 = None;
        assert!(OverwritePlan::new(&legacy, TARGET, &incoming, 9, 10, 37).is_err());
        assert!(OverwritePlan::new(&t, 500, &incoming, 9, 10, 37).is_err());
        assert!(OverwritePlan::new(&t, TARGET, &target, 9, 10, 37).is_err());
        let mut other = t.clone();
        other.audio[0].gain = 0.61;
        assert_ne!(
            p,
            OverwritePlan::new(&other, TARGET, &incoming, 9, 10, 37)?,
            "unrelated authored changes must invalidate the checked plan"
        );
    }
    assert!(
        OverwritePlan::new(&cut(root.path(), target, 30)?, TARGET, &incoming, 9, 10, 37).is_err()
    );
    Ok(())
}

#[test]
fn model_refuses_locked_synchronized_or_composed_edits_without_mutating_current_state() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let original = synthetic_path(dir.path(), "target.mp4", 5_000, true);
    let incoming = synthetic_path(dir.path(), "incoming.mp4", 5_000, false);
    let base = cut(dir.path(), original, 60)?;
    let reject = |candidate: Timeline| {
        let exact = candidate.clone();
        assert!(OverwritePlan::new(&candidate, TARGET, &incoming, 9, 16, 37).is_err());
        assert_eq!(candidate, exact);
    };
    let mut v1 = base.clone();
    v1.track_locks.v1_edit = true;
    reject(v1);
    let mut sync = base.clone();
    sync.track_locks.audio_sync.insert(1); // Empty A2 is still explicitly protected.
    reject(sync);
    let mut active_grade = base.clone();
    active_grade.color_grades.insert(
        TARGET,
        ColorGrade {
            brightness: 0.1,
            ..Default::default()
        },
    );
    reject(active_grade);
    let mut authored_identity = base.clone();
    authored_identity
        .color_grades
        .insert(TARGET, Default::default());
    reject(authored_identity);
    let mut active_title = base.clone();
    active_title.titles.push(Title {
        id: 501,
        text: "Opaque authored number".into(),
        start_ms: 20,
        end_ms: 120,
        x: 0.1,
        y: 0.1,
        size: 0.3,
        color: [255; 3],
    });
    reject(active_title);
    let mut impact = base.clone();
    impact.set_impact_pulses(vec![ImpactPulse {
        id: 1,
        peak_sample: 12_000,
        attack_samples: 500,
        hold_samples: 100,
        decay_samples: 600,
        intensity: 0.7,
        flash: 0.5,
        duck: 0.5,
    }])?;
    reject(impact);
    let mut reused = base.clone();
    reused.audio[0].id = u64::MAX - 1;
    reject(reused); // only one ID available, not two.
    Ok(())
}

#[test]
fn count_and_redecoded_prefix_caps_refuse_in_preview_not_after_commit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let target = synthetic_path(dir.path(), "target.mp4", 110_000, false);
    let incoming = synthetic_path(dir.path(), "incoming.mp4", 110_000, false);
    let mut long = Timeline::default();
    long.base.fps = 120;
    long.base.clips.push(as_base(TARGET, target.clone(), 0.45));
    let native = NativeV1 {
        fps: 120,
        clips: vec![NativeClip {
            id: TARGET,
            gap: 0,
            source_in: 0,
            source_out: 10_000,
        }],
    };
    native.apply_projection(&mut long)?;
    long.native_v1 = Some(native);
    long.validate()?;
    let exact = long.clone();
    // Old prefix 10000 + left prefix 5000 + just 1 retained new picture.
    // 2999 extra prefix would fit; 3001 pushes the actual total past 18000.
    assert!(OverwritePlan::new(&long, TARGET, &incoming, 2_998, 2_999, 5_000).is_ok());
    let err = OverwritePlan::new(&long, TARGET, &incoming, 3_000, 3_001, 5_000).unwrap_err();
    assert!(format!("{err:#}").contains("18000"), "{err:#}");
    assert_eq!(long, exact);

    let mut many = Timeline::default();
    many.base.fps = 60;
    let mut native = NativeV1 {
        fps: 60,
        clips: Vec::new(),
    };
    for id in 1..=7 {
        native.clips.push(NativeClip {
            id,
            gap: 0,
            source_in: 0,
            source_out: 22,
        });
        many.base.clips.push(as_base(id, target.clone(), 1.0));
    }
    native.apply_projection(&mut many)?;
    many.native_v1 = Some(native);
    let error = OverwritePlan::new(&many, 1, &incoming, 9, 10, 3).unwrap_err();
    assert!(format!("{error:#}").contains("8"), "{error:#}");
    Ok(())
}

fn make_video(tools: &MediaTools, into: &Path, audio: bool, dark: bool) -> Result<()> {
    let mut ff = command(tools.ffmpeg());
    let signal = if dark {
        "color=c=gray:s=96x64:r=60:d=2"
    } else {
        "testsrc2=s=96x64:r=60:d=2"
    };
    ff.args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", signal]);
    if audio {
        ff.args([
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=0.15*sin(2*PI*317*t)|0.1*sin(2*PI*639*t):s=48000:d=2",
        ]);
    }
    ff.args(["-map", "0:v:0"]);
    if audio {
        ff.args(["-map", "1:a:0", "-c:a", "aac"]);
    }
    let output = ff
        .args([
            "-vf",
            "setsar=1",
            "-c:v",
            "libx264",
            "-preset",
            "fast",
            "-threads:v",
            "1",
            "-bf",
            "3",
            "-pix_fmt",
            "yuv420p",
            "-video_track_timescale",
            "120000",
        ])
        .arg(into)
        .output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn actual_h264_proofs_commit_once_both_exact_original_fragments_or_refuse_stale_alias() -> Result<()>
{
    let tools = MediaTools::discover()?;
    let root = tempfile::tempdir()?;
    let a_path = root.path().join("old-audible.mp4");
    let b_path = root.path().join("new-silent.mp4");
    make_video(&tools, &a_path, true, false)?;
    make_video(&tools, &b_path, false, true)?;
    let old_data = fs::read(&a_path)?;
    let new_data = fs::read(&b_path)?;
    let media_a = tools.probe(&a_path)?;
    let media_b = tools.probe(&b_path)?;
    assert!(media_a.has_audio && !media_b.has_audio);
    let cancel = AtomicBool::new(false);
    let proof_a = SourceProof::verify(&tools, &media_a, 60, &cancel)?;
    let proof_b = SourceProof::verify(&tools, &media_b, 60, &cancel)?;
    assert_eq!(proof_a.frame_count(), 120);
    assert_eq!(proof_b.frame_count(), 120);
    let first = cut(root.path(), media_a.clone(), 60)?;
    let scene = root.path().join("base-native.kadrs");
    first.save(&scene)?;
    let base_wire = serde_json::from_slice::<Value>(&fs::read(&scene)?)?;
    assert_eq!(base_wire["version"], 18);

    let mut t = first;
    t.insert_event_markers(&[EventMarker {
        frame: 33,
        fps: 60,
        source: SourceSeal {
            bytes: 52_113,
            sha256: "5f".repeat(32),
        },
        stamp: Stamp {
            ordinal: 23,
            pts: 46_000,
            num: 1,
            den: 120_000,
        },
    }])?;
    let checked = t.clone();
    let plan = OverwritePlan::new(&t, TARGET, &media_b, 113, 120, 37)?; // Exact EOF is the exclusive bound.
    assert_eq!(plan.program_range(), 37..44);
    assert_eq!(plan.source_range(), 113..120);
    let mut changed = t.clone();
    changed.audio[0].gain = 0.36;
    let other = changed.clone();
    assert!(plan.apply(&mut changed, &proof_b, &proof_a).is_err());
    assert_eq!(changed, other);
    let mut wrong_proof = t.clone();
    assert!(plan.apply(&mut wrong_proof, &proof_a, &proof_b).is_err());
    assert_eq!(wrong_proof, checked);
    #[cfg(unix)]
    {
        let alias = root.path().join("same-target-file.mp4");
        fs::hard_link(&a_path, &alias)?;
        let alias_media = tools.probe(&alias)?;
        // Both actual file proofs are built after making the alias: the
        // expected refusal is not an accidental stale-ctime error.
        let original = SourceProof::verify(&tools, &media_a, 60, &cancel)?;
        let other = SourceProof::verify(&tools, &alias_media, 60, &cancel)?;
        assert!(other.same_file(&original)?);
        let same = OverwritePlan::new(&t, TARGET, &alias_media, 113, 120, 37)?;
        let error = same.apply(&mut t, &other, &original).unwrap_err();
        assert!(
            format!("{error:#}").contains("другой исходный файл"),
            "{error:#}"
        );
        assert_eq!(t, checked);
        fs::remove_file(alias)?;
    }
    let proof_a = SourceProof::verify(&tools, &media_a, 60, &cancel)?;
    let result = plan.apply(&mut t, &proof_b, &proof_a)?;
    assert_eq!(
        result,
        OverwriteOutcome {
            left_id: TARGET,
            replacement_id: 501,
            right_id: 502
        }
    );
    assert_eq!(t.duration_ms(), checked.duration_ms());
    assert_eq!(t.audio, checked.audio);
    assert_eq!(t.beat_markers, checked.beat_markers);
    assert_eq!(t.event_markers(), checked.event_markers());
    assert_eq!(t.color_grades, checked.color_grades);
    assert_eq!(t.v1_gaps, checked.v1_gaps);
    let spans = t.native_v1.as_ref().unwrap().spans()?;
    assert_eq!(
        spans,
        [
            NativeSpan {
                id: 10,
                start: 0,
                end: 22,
                source_in: 5,
                source_out: 27
            },
            NativeSpan {
                id: TARGET,
                start: 25,
                end: 37,
                source_in: 7,
                source_out: 19
            },
            NativeSpan {
                id: 501,
                start: 37,
                end: 44,
                source_in: 113,
                source_out: 120
            },
            NativeSpan {
                id: 502,
                start: 44,
                end: 101,
                source_in: 26,
                source_out: 83
            },
            NativeSpan {
                id: 41,
                start: 106,
                end: 124,
                source_in: 19,
                source_out: 37
            },
        ]
    );
    assert_eq!(t.base.clips[0], checked.base.clips[0]);
    assert_eq!(t.base.clips[4], checked.base.clips[2]);
    assert_eq!(t.base.clips[1].media, media_a);
    assert_eq!(t.base.clips[2].media, media_b);
    assert_eq!(t.base.clips[3].media, media_a);
    assert_eq!(t.base.clips[1].volume.to_bits(), 0.42_f32.to_bits());
    assert_eq!(t.base.clips[2].volume.to_bits(), 1.0_f32.to_bits());
    assert_eq!(t.base.clips[3].volume.to_bits(), 0.42_f32.to_bits());
    for (sp, c) in spans.iter().zip(&t.base.clips) {
        let projected_len = ((sp.end * 1000 + 30) / 60) - ((sp.start * 1000 + 30) / 60);
        assert_eq!(c.in_ms, sp.source_in * 1000 / 60);
        assert_eq!(c.out_ms, c.in_ms + projected_len);
    }
    let committed = t.clone();
    assert!(plan.apply(&mut t, &proof_b, &proof_a).is_err());
    assert_eq!(
        t, committed,
        "already-consumed plan must not splice a second time"
    );
    t.save(&scene)?;
    let wire = serde_json::from_slice::<Value>(&fs::read(&scene)?)?;
    assert_eq!(wire["version"], 34); // Existing Event plus Native sidecar, no new format.
    assert_eq!(Timeline::load(&scene)?, t);
    assert_eq!(fs::read(&a_path)?, old_data);
    assert_eq!(fs::read(&b_path)?, new_data);

    let mut stale = checked.clone();
    let replacement = root.path().join("same-bytes-new-inode.mp4");
    fs::copy(&b_path, &replacement)?;
    fs::rename(&replacement, &b_path)?;
    assert_eq!(fs::read(&b_path)?, new_data);
    assert!(plan.apply(&mut stale, &proof_b, &proof_a).is_err());
    assert_eq!(stale, checked);
    Ok(())
}
