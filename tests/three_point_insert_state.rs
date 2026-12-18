//! Exact Native V1 Insert model and local source proof tests. FFmpeg preview
//! and 24/60/120 physical export/presentation clocks have independent coverage.
use anyhow::{ensure, Result};
use kadrs::{
    cue_draft::SourceSeal,
    event_markers::EventMarker,
    grade::ColorGrade,
    killfeed_source::Stamp,
    media::{command, MediaTools},
    model::{Clip, Media},
    native_v1::{NativeClip, NativeSpan, NativeV1},
    rhythm::BeatMarker,
    three_point_insert::{InsertOutcome, InsertPlan, InsertShift},
    three_point_source::SourceProof,
    timeline::{AudioClip, Timeline, Title},
};
use serde_json::Value;
use std::{fs, path::Path, sync::atomic::AtomicBool};

const LEFT: u64 = 5;
const RIGHT: u64 = 7;
const LATER: u64 = 19;
const SEAM: u64 = 27;

fn asset(dir: &Path, name: &str, duration_ms: u64, has_audio: bool) -> Media {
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

fn with_clock(t: &mut Timeline, native: NativeV1) -> Result<()> {
    native.apply_projection(t)?;
    t.native_v1 = Some(native);
    t.validate()
}

fn cut(dir: &Path, l: Media, r: Media, fps: u32) -> Result<Timeline> {
    let mut t = Timeline::default();
    t.base.fps = fps;
    t.base.width = 96;
    t.base.height = 64;
    let suffix = asset(dir, "later.mp4", 4_000, false);
    t.base.clips = vec![
        as_base(LEFT, l, 0.42),
        as_base(RIGHT, r, 1.25),
        as_base(LATER, suffix, 0.8),
    ];
    let native = NativeV1 {
        fps,
        clips: vec![
            NativeClip {
                id: LEFT,
                gap: 2,
                source_in: 3,
                source_out: 28,
            },
            NativeClip {
                id: RIGHT,
                gap: 0,
                source_in: 7,
                source_out: 47,
            },
            NativeClip {
                id: LATER,
                gap: 5,
                source_in: 2,
                source_out: 29,
            },
        ],
    };
    with_clock(&mut t, native)?;
    t.v1_gaps.insert(RIGHT, 0);
    t.validate()?;
    Ok(t)
}

#[test]
fn plans_exact_existing_seam_at_24_60_120_and_reports_whole_right_suffix() -> Result<()> {
    let root = tempfile::tempdir()?;
    let l = asset(root.path(), "left.mp4", 4_000, true);
    let r = asset(root.path(), "right.mp4", 4_000, false);
    let incoming = asset(root.path(), "incoming.mp4", 4_000, false);
    for fps in [24, 60, 120] {
        let t = cut(root.path(), l.clone(), r.clone(), fps)?;
        let untouched = t.clone();
        let p = InsertPlan::new(&t, RIGHT, &incoming, 9, 10, SEAM)?;
        assert_eq!(p.fps(), fps);
        assert_eq!(p.left_media(), &l);
        assert_eq!(p.right_media(), &r);
        assert_eq!(p.incoming_media(), &incoming);
        assert_eq!(p.source_range(), 9..10);
        assert_eq!(p.program_range(), 27..28);
        assert_eq!(p.program_end_before(), 99);
        assert_eq!(p.program_end_after(), 100);
        assert_eq!(
            p.shifted(),
            &[
                InsertShift {
                    id: RIGHT,
                    before: 27..67,
                    after: 28..68
                },
                InsertShift {
                    id: LATER,
                    before: 72..99,
                    after: 73..100
                },
            ]
        );
        assert_eq!(p, InsertPlan::new(&t, RIGHT, &incoming, 9, 10, SEAM)?);
        assert_eq!(t, untouched);
        for (id, program_at) in [
            (LEFT, 0),
            (LEFT, 2),
            (LEFT, SEAM),
            (RIGHT, 26),
            (RIGHT, 28),
            (RIGHT, 67),
            (RIGHT, 99),
            (RIGHT, u64::MAX),
            (LATER, 67),
            (LATER, 72),
            (999, SEAM),
        ] {
            assert!(
                InsertPlan::new(&t, id, &incoming, 9, 10, program_at).is_err(),
                "{id}/{program_at}"
            );
        }
        for (lo, hi) in [(9, 9), (10, 9), (0, u64::MAX)] {
            assert!(InsertPlan::new(&t, RIGHT, &incoming, lo, hi, SEAM).is_err());
        }
        assert!(InsertPlan::new(&t, RIGHT, &l, 9, 10, SEAM).is_err());
        assert!(InsertPlan::new(&t, RIGHT, &r, 9, 10, SEAM).is_err());
        let mut legacy = t.clone();
        legacy.native_v1 = None;
        assert!(InsertPlan::new(&legacy, RIGHT, &incoming, 9, 10, SEAM).is_err());
        let mut different = t.clone();
        different.video_tracks[0].name.push('!');
        assert_ne!(
            p,
            InsertPlan::new(&different, RIGHT, &incoming, 9, 10, SEAM)?,
            "even unrelated authored settings invalidate the checked plan"
        );
    }
    assert!(InsertPlan::new(&cut(root.path(), l, r, 30)?, RIGHT, &incoming, 9, 10, SEAM).is_err());
    Ok(())
}

#[test]
fn refuses_nonempty_compositions_guides_independent_audio_and_locks_without_mutation() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let l = asset(dir.path(), "left.mp4", 4_000, true);
    let r = asset(dir.path(), "right.mp4", 4_000, false);
    let incoming = asset(dir.path(), "incoming.mp4", 4_000, false);
    let base = cut(dir.path(), l, r, 60)?;
    let reject = |candidate: Timeline, reason: &str| {
        let exact = candidate.clone();
        let err = InsertPlan::new(&candidate, RIGHT, &incoming, 9, 10, SEAM).unwrap_err();
        assert!(format!("{err:#}").contains(reason), "{err:#}");
        assert_eq!(candidate, exact);
    };
    let mut locked = base.clone();
    locked.track_locks.v1_edit = true;
    reject(locked, "блокировку V1");
    let mut sync = base.clone();
    sync.track_locks.audio_sync.insert(1);
    reject(sync, "защиту синхронизации");
    let mut grade = base.clone();
    grade.color_grades.insert(
        LATER,
        ColorGrade {
            brightness: 0.1,
            ..Default::default()
        },
    );
    reject(grade, "цветокоррекцию");
    let mut title = base.clone();
    title.titles.push(Title {
        id: 500,
        text: "Не сдвигать".into(),
        start_ms: 20,
        end_ms: 120,
        x: 0.1,
        y: 0.1,
        size: 0.3,
        color: [255; 3],
    });
    reject(title, "титры");
    let mut audio = base.clone();
    audio.audio.push(AudioClip {
        id: 500,
        path: dir.path().join("independent-stem.wav"),
        source_duration_ms: 2_000,
        in_ms: 50,
        out_ms: 740,
        start_ms: 80,
        gain: 0.6,
        track: 0,
    });
    audio.validate()?;
    reject(audio, "независимые аудиоклипы");
    let mut rhythm = base.clone();
    rhythm.set_beat_markers(vec![BeatMarker {
        id: 1,
        sample: 10_000,
    }])?;
    reject(rhythm, "Rhythm");
    let mut observed = base.clone();
    observed.insert_event_markers(&[EventMarker {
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
    reject(observed, "наблюдений");
    Ok(())
}

#[test]
fn enforces_project_clip_and_total_decoded_prefix_caps_before_any_proof() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let media = asset(dir.path(), "neighbors.mp4", 90_000, true);
    let incoming = asset(dir.path(), "incoming.mp4", 90_000, false);
    let mut t = Timeline::default();
    t.base.fps = 120;
    t.base.clips = vec![
        as_base(LEFT, media.clone(), 0.42),
        as_base(RIGHT, media.clone(), 1.25),
    ];
    with_clock(
        &mut t,
        NativeV1 {
            fps: 120,
            clips: vec![
                NativeClip {
                    id: LEFT,
                    gap: 0,
                    source_in: 6970,
                    source_out: 7000,
                },
                NativeClip {
                    id: RIGHT,
                    gap: 0,
                    source_in: 6460,
                    source_out: 6500,
                },
            ],
        },
    )?;
    let sentinel = t.clone();
    // Includes every discarded source prefix. 18000 is inclusive.
    assert!(InsertPlan::new(&t, RIGHT, &incoming, 4499, 4500, 30).is_ok());
    let err = InsertPlan::new(&t, RIGHT, &incoming, 4500, 4501, 30).unwrap_err();
    assert!(format!("{err:#}").contains("18000"), "{err:#}");
    assert_eq!(t, sentinel);

    let mut many = Timeline::default();
    many.base.fps = 120;
    let mut native = NativeV1 {
        fps: 120,
        clips: Vec::new(),
    };
    for id in 1..=7 {
        native.clips.push(NativeClip {
            id,
            gap: 0,
            source_in: 0,
            source_out: 22,
        });
        many.base.clips.push(as_base(id, media.clone(), 1.0));
    }
    with_clock(&mut many, native.clone())?;
    assert!(InsertPlan::new(&many, 2, &incoming, 9, 10, 22).is_ok());
    many.base.clips.push(as_base(8, media, 1.0));
    native.clips.push(NativeClip {
        id: 8,
        gap: 0,
        source_in: 0,
        source_out: 22,
    });
    with_clock(&mut many, native)?;
    assert!(InsertPlan::new(&many, 2, &incoming, 9, 10, 22).is_err());
    Ok(())
}

fn make_video(tools: &MediaTools, into: &Path, audible: bool) -> Result<()> {
    let mut ff = command(tools.ffmpeg());
    let video = if audible {
        "testsrc2=s=96x64:r=60:d=2"
    } else {
        "color=c=gray:s=96x64:r=60:d=2"
    };
    ff.args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", video]);
    if audible {
        ff.args([
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=0.15*sin(2*PI*317*t)|0.1*sin(2*PI*639*t):s=48000:d=2",
        ]);
    }
    ff.args(["-map", "0:v:0"]);
    if audible {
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
fn actual_h264_shared_neighbors_and_silent_eof_insert_reopen_while_stale_or_alias_cannot_apply(
) -> Result<()> {
    let tools = MediaTools::discover()?;
    let root = tempfile::tempdir()?;
    let old = root.path().join("existing-audible.mp4");
    let new = root.path().join("incoming-silent.mp4");
    make_video(&tools, &old, true)?;
    make_video(&tools, &new, false)?;
    let old_data = fs::read(&old)?;
    let new_data = fs::read(&new)?;
    let shared = tools.probe(&old)?;
    let silent = tools.probe(&new)?;
    assert!(shared.has_audio && !silent.has_audio);
    let cancel = AtomicBool::new(false);
    let fresh = || SourceProof::verify(&tools, &shared, 60, &cancel);
    let incoming = SourceProof::verify(&tools, &silent, 60, &cancel)?;
    assert_eq!(incoming.frame_count(), 120);
    let mut t = cut(root.path(), shared.clone(), shared.clone(), 60)?;
    let checked = t.clone();
    let plan = InsertPlan::new(&t, RIGHT, &silent, 119, 120, SEAM)?; // Exclusive EOF.
    #[cfg(unix)]
    {
        let alias = root.path().join("hardlinked-incoming.mp4");
        fs::hard_link(&old, &alias)?;
        let alias_media = tools.probe(&alias)?;
        let old_proof = fresh()?;
        let alias_proof = SourceProof::verify(&tools, &alias_media, 60, &cancel)?;
        assert!(alias_proof.same_file(&old_proof)?);
        let same = InsertPlan::new(&t, RIGHT, &alias_media, 119, 120, SEAM)?;
        let err = same
            .apply(&mut t, &alias_proof, &old_proof, &old_proof)
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("другой исходный файл"),
            "{err:#}"
        );
        assert_eq!(t, checked);
        fs::remove_file(alias)?;
    }
    let old_proof = fresh()?;
    let mut changed = t.clone();
    changed.base.clips[2].volume = 0.81;
    let stale_revision = changed.clone();
    assert!(plan
        .apply(&mut changed, &incoming, &old_proof, &old_proof)
        .is_err());
    assert_eq!(changed, stale_revision);
    assert!(plan
        .apply(&mut t, &old_proof, &incoming, &old_proof)
        .is_err());
    assert_eq!(t, checked);

    // Independent right original identity: exactly the same bytes and
    // media clock is not a reason to accept a replaced inode.
    let distinct_right = root.path().join("different-right-original.mp4");
    fs::copy(&old, &distinct_right)?;
    let right_media = tools.probe(&distinct_right)?;
    let right_proof = SourceProof::verify(&tools, &right_media, 60, &cancel)?;
    let mut distinct = cut(root.path(), shared.clone(), right_media, 60)?;
    let distinct_before = distinct.clone();
    let distinct_plan = InsertPlan::new(&distinct, RIGHT, &silent, 119, 120, SEAM)?;
    let swap = root.path().join("same-bytes-new-inode.mp4");
    fs::copy(&distinct_right, &swap)?;
    fs::rename(&swap, &distinct_right)?;
    assert_eq!(fs::read(&distinct_right)?, old_data);
    assert!(distinct_plan
        .apply(&mut distinct, &incoming, &old_proof, &right_proof)
        .is_err());
    assert_eq!(distinct, distinct_before);

    let path = root.path().join("project.kadrs");
    checked.save(&path)?;
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&path)?)?["version"],
        18
    );
    let outcome = plan.apply(&mut t, &incoming, &old_proof, &old_proof)?;
    assert_eq!(outcome, InsertOutcome { inserted_id: 20 });
    let spans = t.native_v1.as_ref().unwrap().spans()?;
    assert_eq!(
        spans,
        [
            NativeSpan {
                id: LEFT,
                start: 2,
                end: 27,
                source_in: 3,
                source_out: 28
            },
            NativeSpan {
                id: 20,
                start: 27,
                end: 28,
                source_in: 119,
                source_out: 120
            },
            NativeSpan {
                id: RIGHT,
                start: 28,
                end: 68,
                source_in: 7,
                source_out: 47
            },
            NativeSpan {
                id: LATER,
                start: 73,
                end: 100,
                source_in: 2,
                source_out: 29
            },
        ]
    );
    assert_eq!(t.base.clips[0], checked.base.clips[0]);
    assert_eq!(t.base.clips[1].media, silent);
    assert_eq!(t.base.clips[1].volume.to_bits(), 1.0_f32.to_bits());
    assert_eq!(t.base.clips[2].media, shared);
    assert_eq!(t.base.clips[2].volume.to_bits(), 1.25_f32.to_bits());
    assert_eq!(t.base.clips[3].volume.to_bits(), 0.8_f32.to_bits());
    assert_eq!(t.v1_gaps.get(&RIGHT), Some(&0));
    assert_eq!(t.audio, checked.audio);
    assert_eq!(
        t.base.clips[2].out_ms + 1,
        checked.base.clips[1].out_ms,
        "fractional-ms tail shadow is not the source clock"
    );
    assert_eq!(t.duration_ms(), 1667);
    let committed = t.clone();
    assert!(plan
        .apply(&mut t, &incoming, &old_proof, &old_proof)
        .is_err());
    assert_eq!(t, committed);

    t.save(&path)?;
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&path)?)?["version"],
        18
    );
    assert_eq!(Timeline::load(&path)?, t);
    assert_eq!(fs::read(&old)?, old_data);
    assert_eq!(fs::read(&new)?, new_data);
    Ok(())
}
