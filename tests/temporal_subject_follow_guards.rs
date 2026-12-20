//! Test existing picture/time authority and the v29 Follow serializer. Fixture
//! motion is integer-authored with a physically decoded opposite-motion patch.
//! No adoption, fit or donor expectations are taken from the new API.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    media::{command, MediaTools},
    model::Media,
    motion_dna::MotionQuality,
    motion_dna_roi::{SubjectRoi, SubjectRoiAnchor},
    motion_transition::SourceStamp,
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    temporal_follow::{request_for, TemporalFollow, MIN_TEMPORAL_FOLLOW_CONFIDENCE},
    temporal_follow_fit::{
        analyze_temporal_follow, analyze_temporal_follow_subject,
        load_temporal_follow_subject_anchor,
    },
    timeline::Timeline,
    track_locks::Lane,
};
use serde_json::{json, Value};
use std::{
    fs::{self, File, FileTimes, OpenOptions},
    io::{Seek, SeekFrom, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const WIDTH: usize = 320;
const HEIGHT: usize = 180;
const FRAMES: usize = 48;
const FPS: u32 = 24;
const STROKE: u64 = 74;
const REFERENCE: u64 = 1000;
const FREEZE: TemporalMode = TemporalMode::Freeze { anchor_ms: 500 };
const DELAY: TemporalMode = TemporalMode::Delay { delay_ms: 250 };
const PICK: SubjectRoi = SubjectRoi {
    x0: 154,
    y0: 65,
    x1: 190,
    y1: 99,
};
const SMALL: SubjectRoi = SubjectRoi { x1: 177, ..PICK };
const WEAK: SubjectRoi = SubjectRoi {
    x0: 26,
    y0: 126,
    x1: 62,
    y1: 160,
};
static RUN: AtomicBool = AtomicBool::new(false);
static CANCEL: AtomicBool = AtomicBool::new(true);

fn point(x: i32, y: i32, salt: u32) -> i32 {
    let a = (x as u32).wrapping_mul(0x9e37_7151) ^ (y as u32).wrapping_mul(0x9bdc_57a5) ^ salt;
    let b = (a ^ (a >> 16)).wrapping_mul(0xf81d_4ef9);
    ((b ^ (b >> 13)) & 255) as i32
}

fn cloth(x: i32, y: i32, step: i32, salt: u32) -> i32 {
    let (a, b) = (x.div_euclid(step), y.div_euclid(step));
    let (dx, dy) = (x.rem_euclid(step), y.rem_euclid(step));
    let up = point(a, b, salt) * (step - dx) + point(a + 1, b, salt) * dx;
    let down = point(a, b + 1, salt) * (step - dx) + point(a + 1, b + 1, salt) * dx;
    (up * (step - dy) + down * dy + step * step / 2) / (step * step)
}

fn written_luma(x: i32, y: i32, frame: i32, lost: bool) -> u8 {
    let (sx, sy) = (149 - frame, 54);
    if lost
        && frame >= 22
        && (sx - 28..sx + 58 + 28).contains(&x)
        && (sy - 28..sy + 56 + 28).contains(&y)
    {
        return 119;
    }
    let (u, v) = (x - sx, y - sy);
    if (0..58).contains(&u) && (0..56).contains(&v) {
        let a = point(u.div_euclid(2), v.div_euclid(2), 0x1346_19ca);
        let b = point(u, v, 0x91aa_249f);
        return (26 + (3 * a + b) * 3 / 16) as u8;
    }
    if (18..79).contains(&x) && (118..169).contains(&y) {
        return 114;
    }
    let (u, v) = (x - frame, y);
    let coarse = cloth(u, v, 5, 0x017a_39e6);
    let middle = cloth(u, v, 3, 0xc13e_5bb2);
    let broad = cloth(u, v, 11, 0x0301_b719);
    (32 + (7 * coarse + 4 * middle + 2 * broad) / 17) as u8
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut c = command(tools.ffmpeg());
    c.args([
        "-nostdin",
        "-v",
        "error",
        "-filter_threads",
        "1",
        "-threads",
        "1",
    ]);
    c
}

fn checked(c: &mut Command) -> Result<Vec<u8>> {
    let out = c.output().with_context(|| format!("run {c:?}"))?;
    ensure!(
        out.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn source(tools: &MediaTools, path: &Path, lost: bool) -> Result<Media> {
    let mut child = ffmpeg(tools)
        .args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "gray",
            "-video_size",
            "320x180",
            "-framerate",
            "24",
            "-i",
            "pipe:0",
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=0.15*sin(2*PI*431*t)|0.10*sin(2*PI*797*t):s=48000:d=2:c=stereo",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-vf",
            "setsar=1",
            "-c:v",
            "libx264",
            "-qp",
            "0",
            "-preset",
            "ultrafast",
            "-bf",
            "0",
            "-threads:v",
            "1",
            "-pix_fmt",
            "yuv420p",
            "-video_track_timescale",
            "24000",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let writing = (|| -> Result<()> {
        let mut input = child.stdin.take().context("raw source stdin")?;
        let mut image = vec![0_u8; WIDTH * HEIGHT];
        for index in 0..FRAMES {
            for (p, value) in image.iter_mut().enumerate() {
                *value = written_luma((p % WIDTH) as i32, (p / WIDTH) as i32, index as i32, lost);
            }
            input.write_all(&image)?;
        }
        Ok(())
    })();
    let done = child.wait_with_output()?;
    ensure!(
        done.status.success(),
        "encode original: {}",
        String::from_utf8_lossy(&done.stderr)
    );
    writing?;
    // Deliberate valid QuickTime free box. Only its sampled last payload byte
    // will change in one negative; no decoder damage is needed to make it stale.
    OpenOptions::new()
        .append(true)
        .open(path)?
        .write_all(b"\0\0\0\x10freeguard-v1")?;
    let media = tools.probe(path)?;
    assert_eq!(media.duration_ms, 2000);
    assert!(media.has_audio);
    Ok(media)
}

fn source_gray(tools: &MediaTools, media: &Media) -> Result<Vec<u8>> {
    let sibling = tools.ffmpeg().with_file_name("ffprobe");
    let probe = if sibling.is_file() {
        sibling.as_path()
    } else {
        Path::new("ffprobe")
    };
    let report: Value = serde_json::from_slice(&checked(
        command(probe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_frames",
                "-show_streams",
                "-show_entries",
                "stream=time_base:frame=pts",
                "-of",
                "json",
            ])
            .arg(&media.path),
    )?)?;
    assert_eq!(report["streams"][0]["time_base"], "1/24000");
    let frames = report["frames"]
        .as_array()
        .context("decoded original PTS")?;
    assert_eq!(frames.len(), FRAMES);
    for (n, frame) in frames.iter().enumerate() {
        assert_eq!(frame["pts"].as_u64(), Some(n as u64 * 1000));
    }
    let bits = checked(ffmpeg(tools).arg("-i").arg(&media.path).args([
        "-map",
        "0:v:0",
        "-frames:v",
        "48",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "gray",
        "-threads:v",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?;
    assert_eq!(bits.len(), FRAMES * WIDTH * HEIGHT);
    Ok(bits)
}

fn image(gray: &[u8], ordinal: usize) -> &[u8] {
    &gray[ordinal * WIDTH * HEIGHT..(ordinal + 1) * WIDTH * HEIGHT]
}

fn patch(gray: &[u8], ordinal: usize, x: usize, y: usize, w: usize, h: usize) -> Vec<u8> {
    let row = image(gray, ordinal);
    (y..y + h)
        .flat_map(|i| row[i * WIDTH + x..i * WIDTH + x + w].iter().copied())
        .collect()
}

fn stroke(mode: TemporalMode) -> TemporalStroke {
    TemporalStroke {
        id: STROKE,
        start_ms: 750,
        end_ms: 1250,
        mode,
        points: vec![
            BrushPoint { x: 0.47, y: 0.44 },
            BrushPoint { x: 0.49, y: 0.56 },
        ],
        radius: 0.125,
        feather: 0.3,
        strength: 0.8,
    }
}

fn cut(media: &Media, mode: TemporalMode) -> Result<(Timeline, u64)> {
    let mut timeline = Timeline::default();
    (timeline.base.width, timeline.base.height, timeline.base.fps) = (320, 180, FPS);
    let id = timeline.append_video(media.clone())?;
    timeline.trim_video(0, 0, 1750)?;
    timeline.set_temporal_strokes(id, vec![stroke(mode)])?;
    timeline.validate()?;
    Ok((timeline, id))
}

fn anchor(tools: &MediaTools, t: &Timeline, clip: u64) -> Result<SubjectRoiAnchor> {
    load_temporal_follow_subject_anchor(tools, t, clip, STROKE, REFERENCE, &RUN)
}

fn follow(
    tools: &MediaTools,
    t: &Timeline,
    clip: u64,
    seed: &SubjectRoiAnchor,
    roi: SubjectRoi,
) -> Result<TemporalFollow> {
    analyze_temporal_follow_subject(tools, t, clip, STROKE, REFERENCE, seed, roi, &RUN)
}

fn refuse<T>(result: Result<T>, reason: &str) -> Result<()> {
    let msg = format!("{:#}", result.err().context("unexpected verified result")?);
    assert!(msg.contains(reason), "expected {reason:?}: {msg}");
    Ok(())
}

fn expected_x(f: &TemporalFollow, at: u64, x: f64) -> Result<()> {
    let p = f
        .source_offset_at_ms(at)
        .with_context(|| format!("missing measured position at {at}ms"))?;
    let got = [p[0] * WIDTH as f64, p[1] * HEIGHT as f64];
    assert!(
        (got[0] - x).abs() <= 1.25 && got[1].abs() <= 1.25,
        "at {at}ms: {got:?}, expected {x}"
    );
    Ok(())
}

fn assert_attach_refused(timeline: &Timeline, clip: u64, track: &TemporalFollow) -> Result<()> {
    let mut shadow = timeline.clone();
    let before = serde_json::to_vec(&shadow)?;
    assert!(shadow
        .set_temporal_follow(clip, STROKE, Some(track.clone()))
        .is_err());
    assert_eq!(serde_json::to_vec(&shadow)?, before);
    Ok(())
}

fn atomically_replace_equal(path: &Path) -> Result<()> {
    let before = fs::metadata(path)?;
    let retired = path.with_extension("withheld");
    fs::rename(path, &retired)?;
    fs::copy(&retired, path)?;
    File::open(path)?.set_times(FileTimes::new().set_modified(before.modified()?))?;
    let after = fs::metadata(path)?;
    assert_ne!(before.ino(), after.ino());
    assert_eq!(
        (after.len(), after.modified()?),
        (before.len(), before.modified()?)
    );
    assert_eq!(fs::read(path)?, fs::read(retired)?);
    Ok(())
}

#[test]
fn no_roi_or_pending_schema_and_existing_global_modes_survive_verified_subject_guards() -> Result<()>
{
    let tools = MediaTools::discover().context("FFmpeg/FFprobe for guarded Temporal Follow")?;
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let good = source(&tools, &dir.join("Opposing texture.mov"), false)?;
    let lost = source(&tools, &dir.join("Occluded seed.mov"), true)?;
    let good_bytes = fs::read(&good.path)?;
    let lost_bytes = fs::read(&lost.path)?;
    let base_pixels = source_gray(&tools, &good)?;
    let loss_pixels = source_gray(&tools, &lost)?;

    // The physical source itself, not just the generator or the tracker:
    // exterior +16px and subject -16px between physical #6 and #22.
    let bg = patch(&base_pixels, 6, 40, 35, 29, 27);
    let subject = patch(&base_pixels, 6, 154, 65, 36, 34);
    assert_eq!(bg, patch(&base_pixels, 22, 56, 35, 29, 27));
    assert_eq!(bg, patch(&loss_pixels, 22, 56, 35, 29, 27));
    assert_eq!(subject, patch(&base_pixels, 22, 138, 65, 36, 34));
    assert_eq!(subject, patch(&loss_pixels, 6, 154, 65, 36, 34));
    assert!(bg.windows(2).any(|p| p[0].abs_diff(p[1]) > 10));
    assert!(subject.windows(2).any(|p| p[0].abs_diff(p[1]) > 80));
    assert_ne!(subject, patch(&base_pixels, 22, 154, 65, 36, 34));
    for values in [
        patch(&base_pixels, 6, 26, 126, 36, 34),
        patch(&loss_pixels, 22, 112, 45, 80, 72),
    ] {
        assert!(
            values.iter().all(|v| *v == values[0]),
            "negative physical plate is not flat"
        );
    }

    let (timeline, clip) = cut(&good, FREEZE)?;
    let path = dir.join("Original authoring.kadrs");
    timeline.save(&path)?;
    let before = fs::read(&path)?;
    let wire13: Value = serde_json::from_slice(&before)?;
    assert_eq!(wire13["version"], 13);
    let untouched = serde_json::to_vec(&timeline)?;

    let request = request_for(&timeline, clip, STROKE, REFERENCE)?;
    assert_eq!((request.seek_ms, request.window_ms), (250, 1242));
    let mut seed = anchor(&tools, &timeline, clip)?;
    assert_eq!((seed.width, seed.height, seed.pts), (320, 180, 0));
    assert_eq!(
        seed.pixels.as_slice(),
        image(&base_pixels, 6),
        "real first scoped grayscale image"
    );

    refuse(follow(&tools, &timeline, clip, &seed, SMALL), "at least 24")?;
    refuse(follow(&tools, &timeline, clip, &seed, WEAK), "rich texture")?;
    let (occupied, other) = cut(&lost, FREEZE)?;
    let lost_seed = anchor(&tools, &occupied, other)?;
    assert_eq!(
        seed.pixels, lost_seed.pixels,
        "same textured original appearance before physical loss"
    );
    refuse(
        follow(&tools, &occupied, other, &lost_seed, PICK),
        "lost reliable texture",
    )?;
    refuse(
        follow(&tools, &occupied, other, &seed, PICK),
        "другому исходнику или диапазону",
    )?;

    let mut alias = good.clone();
    alias.path = dir.join(".").join(good.path.file_name().unwrap());
    assert_eq!(alias.path, good.path);
    assert_ne!(alias.path.as_os_str(), good.path.as_os_str());
    let (same_path_spelling, other) = cut(&alias, FREEZE)?;
    refuse(
        follow(&tools, &same_path_spelling, other, &seed, PICK),
        "другому исходнику или диапазону",
    )?;
    let (new_window, changed_id) = cut(&good, TemporalMode::Freeze { anchor_ms: 375 })?;
    assert_ne!(
        request_for(&new_window, changed_id, STROKE, REFERENCE)?.seek_ms,
        request.seek_ms
    );
    refuse(
        follow(&tools, &new_window, changed_id, &seed, PICK),
        "другому исходнику или диапазону",
    )?;
    refuse(
        load_temporal_follow_subject_anchor(&tools, &timeline, clip, STROKE, 1250, &RUN),
        "half-open brush interval",
    )?;
    assert!(load_temporal_follow_subject_anchor(
        &tools,
        &timeline,
        clip + 70,
        STROKE,
        REFERENCE,
        &RUN
    )
    .is_err());
    assert!(load_temporal_follow_subject_anchor(
        &tools,
        &timeline,
        clip,
        STROKE + 1,
        REFERENCE,
        &RUN
    )
    .is_err());
    assert!(load_temporal_follow_subject_anchor(
        &tools, &timeline, clip, STROKE, REFERENCE, &CANCEL
    )
    .is_err());
    assert!(analyze_temporal_follow_subject(
        &tools, &timeline, clip, STROKE, REFERENCE, &seed, PICK, &CANCEL
    )
    .is_err());
    let bad_pixel = PICK.y0 as usize * WIDTH + PICK.x0 as usize;
    seed.pixels[bad_pixel] ^= 1;
    refuse(
        follow(&tools, &timeline, clip, &seed, PICK),
        "больше не совпадает с выделением",
    )?;
    seed.pixels[bad_pixel] ^= 1;

    let delayed = cut(&good, DELAY)?.0;
    refuse(
        anchor(&tools, &delayed, clip),
        "только для обычного мазка Freeze",
    )?;
    refuse(
        follow(&tools, &delayed, clip, &seed, PICK),
        "только для обычного мазка Freeze",
    )?;
    for (existing, mode) in [(&timeline, FREEZE), (&delayed, DELAY)] {
        let global = analyze_temporal_follow(&tools, existing, clip, STROKE, REFERENCE, &RUN)?;
        assert_eq!(global.mode, mode);
        assert!(global.matches_timeline(existing, clip, STROKE));
        assert_eq!(global.source_offset_at_ms(REFERENCE), Some([0.0, 0.0]));
        expected_x(&global, 1125, 3.0)?;
        expected_x(&global, 500, -12.0)?;
        let mut with_global = existing.clone();
        with_global.set_temporal_follow(clip, STROKE, Some(global.clone()))?;
        let global_path = dir.join(if mode == FREEZE {
            "Old Global Freeze.kadrs"
        } else {
            "Old Global Delay.kadrs"
        });
        with_global.save(&global_path)?;
        let wire: Value = serde_json::from_slice(&fs::read(&global_path)?)?;
        assert_eq!(wire["version"], 29);
        assert_eq!(
            Timeline::load(&global_path)?.temporal_follow(clip, STROKE),
            Some(&global)
        );
    }

    let measured = follow(&tools, &timeline, clip, &seed, PICK)?;
    measured.validate()?;
    assert!(measured.matches_timeline(&timeline, clip, STROKE));
    assert_eq!(
        (measured.mode, measured.strength, measured.reference_ms),
        (FREEZE, 1.0, REFERENCE)
    );
    assert_eq!(
        (
            measured.seek_ms,
            measured.window_ms,
            measured.fit_width,
            measured.fit_height
        ),
        (250, 1242, 320, 180)
    );
    assert_eq!(measured.source_offset_at_ms(REFERENCE), Some([0.0, 0.0]));
    assert_eq!(measured.source_offset_at_ms(0), None);
    expected_x(&measured, 1125, -3.0)?;
    expected_x(&measured, 500, 12.0)?;
    let similarity = measured.profile.similarity.as_ref().unwrap();
    assert!(similarity.translation_enabled && !similarity.zoom_enabled && !similarity.roll_enabled);
    assert!(similarity
        .samples
        .iter()
        .all(|q| q.log2_zoom == 0.0 && q.roll_deg == 0.0));
    let clock = similarity.source_clock.as_ref().unwrap();
    assert_eq!(clock.first_pts, 0);
    assert!(clock.ticks.len() >= 5);
    for (i, tick) in clock.ticks.iter().copied().enumerate() {
        assert_eq!(
            tick * u64::from(clock.time_base_num) * 12,
            i as u64 * u64::from(clock.time_base_den)
        );
    }
    assert!(measured
        .profile
        .samples
        .iter()
        .skip(1)
        .all(|s| s.quality == MotionQuality::Measured
            && s.confidence >= MIN_TEMPORAL_FOLLOW_CONFIDENCE));

    assert_eq!(serde_json::to_vec(&timeline)?, untouched);
    assert!(timeline.temporal_follow(clip, STROKE).is_none());
    assert_eq!(fs::read(&path)?, before);
    assert_eq!(fs::read(&good.path)?, good_bytes);
    assert_eq!(fs::read(&lost.path)?, lost_bytes);
    let mut locked = timeline.clone();
    locked.set_edit_lock(Lane::V1, true)?;
    assert_attach_refused(&locked, clip, &measured)?;
    let mut newer = timeline.clone();
    newer.trim_video(0, 125, 1750)?;
    assert_attach_refused(&newer, clip, &measured)?;
    let mut untrusted = measured.clone();
    for sample in untrusted.profile.samples.iter_mut().skip(1) {
        sample.confidence = 0.57;
    }
    assert_attach_refused(&timeline, clip, &untrusted)?;

    let mut applied = timeline.clone();
    applied.set_temporal_follow(clip, STROKE, Some(measured.clone()))?;
    assert_eq!(applied.base, timeline.base);
    assert_eq!(
        applied.temporal_strokes_for(clip),
        timeline.temporal_strokes_for(clip)
    );
    assert_eq!(
        fs::read(&path)?,
        before,
        "only an explicit Save writes the project"
    );
    let saved = dir.join("Applied existing v29.kadrs");
    applied.save(&saved)?;
    let bytes29 = fs::read(&saved)?;
    let wire: Value = serde_json::from_slice(&bytes29)?;
    let (uid, bid) = (clip.to_string(), STROKE.to_string());
    let (uid, bid) = (uid.as_str(), bid.as_str());
    let mut expected = wire13;
    expected["version"] = json!(29);
    expected["timeline"]["temporal_follows"] = json!({});
    expected["timeline"]["temporal_follows"][uid] = json!({});
    // Compare the wire decimals, not an f32 promoted to a JSON Value's f64.
    expected["timeline"]["temporal_follows"][uid][bid] =
        serde_json::from_slice::<Value>(&serde_json::to_vec(&measured)?)?;
    assert_eq!(
        wire, expected,
        "only the existing wire block is added, never rectangle/ROI kind"
    );
    let mut reopened = Timeline::load(&saved)?;
    assert_eq!(reopened, applied);
    assert_eq!(reopened.temporal_follow(clip, STROKE), Some(&measured));
    reopened.save(&saved)?;
    assert_eq!(fs::read(&saved)?, bytes29);
    let mut forged = wire.clone();
    forged["timeline"]["temporal_follows"][uid][bid]["subject_roi"] = json!([154, 65, 190, 99]);
    let invalid = dir.join("No stored seed.kadrs");
    fs::write(&invalid, serde_json::to_vec(&forged)?)?;
    assert!(Timeline::load(&invalid).is_err());
    reopened.set_temporal_follow(clip, STROKE, None)?;
    let cleared = dir.join("Cleared existing v13.kadrs");
    reopened.save(&cleared)?;
    assert_eq!(fs::read(&cleared)?, before);

    let original_stamp = SourceStamp::read(&good.path)?;
    atomically_replace_equal(&good.path)?;
    assert_eq!(
        SourceStamp::read(&good.path)?,
        original_stamp,
        "stored sample identity permits unchanged content relocation"
    );
    refuse(
        follow(&tools, &timeline, clip, &seed, PICK),
        "физическое удостоверение",
    )?;
    assert!(measured.sources_match(&timeline.base.clips[0]));
    let live_seed = anchor(&tools, &timeline, clip)?;
    assert_eq!(live_seed.pixels, seed.pixels);

    let old = fs::metadata(&good.path)?;
    let mut write = OpenOptions::new().write(true).open(&good.path)?;
    write.seek(SeekFrom::End(-1))?;
    write.write_all(b"2")?;
    write.set_times(FileTimes::new().set_modified(old.modified()?))?;
    drop(write);
    let after = fs::metadata(&good.path)?;
    assert_eq!(
        (after.ino(), after.len(), after.modified()?),
        (old.ino(), old.len(), old.modified()?)
    );
    assert_ne!(
        SourceStamp::read(&good.path)?,
        original_stamp,
        "changed byte is inside sampled tail"
    );
    assert_eq!(
        source_gray(&tools, &good)?,
        base_pixels,
        "not a decoder failure"
    );
    assert!(!measured.sources_match(&timeline.base.clips[0]));
    assert_attach_refused(&timeline, clip, &measured)?;
    assert!(follow(&tools, &timeline, clip, &live_seed, PICK).is_err());
    assert_eq!(
        Timeline::load(&saved)?.temporal_follow(clip, STROKE),
        Some(&measured),
        "old data stay readable; not silently restored for this file"
    );
    assert_eq!(fs::read(&saved)?, bytes29);
    assert_eq!(fs::read(&path)?, before);
    assert_eq!(fs::read(&lost.path)?, lost_bytes);
    Ok(())
}
