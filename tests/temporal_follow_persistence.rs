use anyhow::Result;
use kadrs::{
    branches::BranchStore,
    branches_compare::{MergeKey, MergePlan, MergeStatus},
    catalog_portable::{verify_portable_copy, write_portable_copy},
    model::Media,
    motion_dna::{
        MotionProfile, MotionQuality, MotionSample, MotionSimilarity, MotionSourceClock,
        SimilaritySample,
    },
    motion_transition::SourceStamp,
    recovery::RecoveryStore,
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    temporal_follow::{request_for, TemporalFollow},
    timeline::Timeline,
    track_locks::Lane,
};
use serde_json::Value;
use std::{fs, path::Path, sync::atomic::AtomicBool};

const STROKE: u64 = 2;
const REFERENCE: u64 = 1150;

// Storage exercise only; actual decoded motion and drawing tests use separately
// authored deterministic video/audio fixtures in the fit/render/native suites.
fn fixture(path: &Path) -> Result<(Timeline, u64)> {
    let file = path.join("Оригинал clip.mp4");
    fs::write(&file, vec![31u8; 4096])?;
    let mut t = Timeline::default();
    t.base.fps = 24;
    t.base.width = 640;
    t.base.height = 360;
    let clip = t.append_video(Media {
        path: file,
        duration_ms: 3000,
        has_audio: true,
    })?;
    t.trim_video(0, 333, 2600)?;
    t.set_temporal_strokes(
        clip,
        vec![TemporalStroke {
            id: STROKE,
            start_ms: 950,
            end_ms: 1850,
            mode: TemporalMode::Freeze { anchor_ms: 648 },
            points: vec![
                BrushPoint { x: 0.39, y: 0.48 },
                BrushPoint { x: 0.43, y: 0.52 },
            ],
            radius: 0.08,
            feather: 0.4,
            strength: 0.85,
        }],
    )?;
    Ok((t, clip))
}

fn proof(t: &Timeline, clip: u64) -> Result<TemporalFollow> {
    let req = request_for(t, clip, STROKE, REFERENCE)?;
    let frames = (req.window_ms * 12).div_ceil(1000);
    // Ordered time after the seek: full native 12 Hz where observable.
    // At the outer edge there is no fake sample at the exclusive endpoint.
    let sample_count = frames as usize;
    let pts = (0..frames).map(|i| i * 2000).collect::<Vec<_>>();
    let samples = pts
        .iter()
        .enumerate()
        .map(|(i, n)| MotionSample {
            at_ms: ((n * 1000 + 12000) / 24000) as u32,
            x: i as f32 * 0.004,
            y: -((i as f32) * 0.002),
            confidence: if i == 0 { 1.0 } else { 0.94 },
            quality: if i == 0 {
                MotionQuality::Anchor
            } else {
                MotionQuality::Measured
            },
        })
        .collect();
    let profile = MotionProfile {
        samples,
        similarity: Some(MotionSimilarity {
            samples: vec![
                SimilaritySample {
                    log2_zoom: 0.0,
                    roll_deg: 0.0
                };
                sample_count
            ],
            translation_enabled: true,
            zoom_enabled: false,
            roll_enabled: false,
            source_clock: Some(MotionSourceClock {
                time_base_num: 1,
                time_base_den: 24_000,
                first_pts: 0,
                ticks: pts,
            }),
        }),
    };
    Ok(TemporalFollow {
        clip_id: clip,
        stroke_id: STROKE,
        trim_in_ms: req.clip.in_ms,
        trim_out_ms: req.clip.out_ms,
        stroke_start_ms: req.stroke.start_ms,
        stroke_end_ms: req.stroke.end_ms,
        mode: req.stroke.mode,
        reference_ms: req.reference_ms,
        seek_ms: req.seek_ms,
        window_ms: req.window_ms,
        fit_width: 320,
        fit_height: 180,
        profile,
        source: SourceStamp::read(&req.clip.media.path)?,
        strength: 0.68,
    })
}

#[test]
fn v29_sparse_block_is_backward_exact_and_refuses_forged_wire() -> Result<()> {
    let d = tempfile::tempdir()?;
    let (mut t, clip) = fixture(d.path())?;
    let path = d.path().join("Project.kadrs");
    t.save(&path)?;
    let baseline = fs::read(&path)?;
    let old: Value = serde_json::from_slice(&baseline)?;
    assert_eq!(old["version"], 13);
    assert!(old["timeline"].get("temporal_follows").is_none());
    let measured = proof(&t, clip)?;
    t.set_temporal_follow(clip, STROKE, Some(measured.clone()))?;
    t.save(&path)?;
    let known = fs::read(&path)?;
    let json: Value = serde_json::from_slice(&known)?;
    assert_eq!(json["version"], 29);
    assert_eq!(known, fs::read(&path)?);
    assert_eq!(Timeline::load(&path)?, t);
    assert_eq!(
        Timeline::load(&path)?.temporal_follow(clip, STROKE),
        Some(&measured)
    );
    let forged = d.path().join("Forged.kadrs");
    let mut older = json.clone();
    older["version"] = 28.into();
    fs::write(&forged, serde_json::to_vec(&older)?)?;
    assert!(format!("{:#}", Timeline::load(&forged).unwrap_err())
        .contains("requires timeline version 29"));
    let mut empty = old;
    empty["version"] = 29.into();
    fs::write(&forged, serde_json::to_vec(&empty)?)?;
    assert!(format!("{:#}", Timeline::load(&forged).unwrap_err()).contains("requires tracked"));
    let mut wrong = json.clone();
    wrong["timeline"]["temporal_follows"]["1"]["2"]["clip_id"] = 2.into();
    fs::write(&forged, serde_json::to_vec(&wrong)?)?;
    assert!(Timeline::load(&forged).is_err());
    let mut invalid_clock = json.clone();
    invalid_clock["timeline"]["temporal_follows"]["1"]["2"]["profile"]["similarity"]
        ["source_clock"]["ticks"][2] = 1.into();
    fs::write(&forged, serde_json::to_vec(&invalid_clock)?)?;
    assert!(Timeline::load(&forged).is_err());
    let raw = String::from_utf8(known)?;
    let marker = "\"temporal_follows\": {";
    assert_eq!(raw.matches(marker).count(), 1);
    let inner = serde_json::to_string(&json["timeline"]["temporal_follows"]["1"])?;
    fs::write(
        &forged,
        raw.replacen(marker, &format!(r#"{marker}"1":{inner},"#), 1),
    )?;
    assert!(format!("{:#}", Timeline::load(&forged).unwrap_err()).contains("duplicate"));
    t.set_temporal_follow(clip, STROKE, None)?;
    t.save(&path)?;
    assert_eq!(fs::read(&path)?, baseline);
    Ok(())
}

#[test]
fn edits_can_retain_or_inactivate_but_not_silently_rebind() -> Result<()> {
    let d = tempfile::tempdir()?;
    let (mut t, clip) = fixture(d.path())?;
    let baseline = t.clone();
    let f = proof(&t, clip)?;
    let mut locked = t.clone();
    locked.set_edit_lock(Lane::V1, true)?;
    let locked_json = serde_json::to_vec(&locked)?;
    assert!(locked
        .set_temporal_follow(clip, STROKE, Some(f.clone()))
        .is_err());
    assert_eq!(serde_json::to_vec(&locked)?, locked_json);
    let mut malformed = f.clone();
    malformed.strength = f32::NAN;
    assert!(t
        .set_temporal_follow(clip, STROKE, Some(malformed))
        .is_err());
    assert_eq!(t, baseline);
    t.set_temporal_follow(clip, STROKE, Some(f.clone()))?;
    assert_eq!(t.video_spans(), baseline.video_spans());
    assert_eq!(t.temporal_strokes, baseline.temporal_strokes);
    assert_eq!(t.audio, baseline.audio);
    let mut changed = t.temporal_strokes_for(clip).to_vec();
    changed[0].points[0].x = 0.45;
    t.set_temporal_strokes(clip, changed.clone())?;
    assert!(f.matches_timeline(&t, clip, STROKE));
    changed[0].mode = TemporalMode::Delay { delay_ms: 240 };
    t.set_temporal_strokes(clip, changed)?;
    let stale = t.clone();
    t.validate()?;
    assert!(t.temporal_follow(clip, STROKE).is_some());
    assert!(!f.matches_timeline(&t, clip, STROKE));
    assert!(t
        .set_temporal_follow(clip, STROKE, Some(f.clone()))
        .is_err());
    assert_eq!(t, stale);
    t.set_temporal_strokes(clip, baseline.temporal_strokes_for(clip).to_vec())?;
    t.trim_video(0, 334, 2600)?;
    assert!(!f.matches_timeline(&t, clip, STROKE));
    t.trim_video(0, 333, 2600)?;
    assert!(f.matches_timeline(&t, clip, STROKE));
    let src = &t.base.clips[0].media.path;
    fs::write(src, vec![37_u8; 4096])?;
    assert!(!f.sources_match(&t.base.clips[0]));
    let stale = t.clone();
    assert!(t.set_temporal_follow(clip, STROKE, Some(f)).is_err());
    assert_eq!(t, stale);
    t.set_temporal_strokes(clip, vec![])?;
    assert!(t.temporal_follow(clip, STROKE).is_none());
    t.validate()?;
    Ok(())
}

#[test]
fn branches_recovery_and_portable_preserve_profile_without_broad_merge() -> Result<()> {
    let d = tempfile::tempdir()?;
    let (t, clip) = fixture(d.path())?;
    let path = d.path().join("Brush history.kadrs");
    t.save(&path)?;
    let frozen = fs::read(&path)?;
    let store = BranchStore::for_project(&path)?;
    let original = store.snapshot("Legacy mask", &t)?;
    let mut attached = t.clone();
    let f = proof(&t, clip)?;
    attached.set_temporal_follow(clip, STROKE, Some(f.clone()))?;
    let fitted = store.snapshot("Tracked mask", &attached)?;
    assert_eq!(store.load(original.id)?.1, t);
    assert_eq!(store.load(fitted.id)?.1, attached);
    assert_eq!(store.restore(fitted.id, &t)?.timeline, attached);
    let merge = MergePlan::compare(Some(&t), &t, &attached)?;
    assert!(merge
        .rows()
        .iter()
        .any(|r| r.key == MergeKey::Other && r.status == MergeStatus::Unsupported));
    assert!(merge.apply(&t, &[MergeKey::Other]).is_err());
    let recovery = RecoveryStore::for_project(&path)?;
    recovery.snapshot(&attached)?;
    assert_eq!(recovery.load()?.unwrap(), attached);
    let moved = d.path().join("Portable");
    let noop = AtomicBool::new(false);
    let receipt = write_portable_copy(&attached, &moved, &noop)?;
    assert_eq!(verify_portable_copy(&moved, &noop)?, receipt);
    assert_eq!(receipt.assets, 1);
    fs::remove_file(&t.base.clips[0].media.path)?;
    let copy = Timeline::load(&receipt.project_file)?;
    assert_eq!(copy.temporal_follow(clip, STROKE), Some(&f));
    assert!(f.matches_timeline(&copy, clip, STROKE) && f.sources_match(&copy.base.clips[0]));
    assert_eq!(fs::read(&path)?, frozen);
    Ok(())
}
