//! Physical positive oracle: a selected moving subject precedes an ordinary
//! Freeze brush, independently from an oppositely panning background.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    catalog_portable::{verify_portable_copy, write_portable_copy},
    compose::{render_original_draft_cancelable, render_with_settings},
    export_settings::{ExportSettings, VideoRate},
    media::{command, MediaTools},
    motion_dna::MotionQuality,
    motion_dna_roi::{SubjectRoi, SubjectRoiAnchor},
    temporal_brush::{BrushPoint, TemporalMode, TemporalStroke},
    temporal_follow::TemporalFollow,
    temporal_follow_fit::{
        analyze_temporal_follow, analyze_temporal_follow_subject,
        load_temporal_follow_subject_anchor,
    },
    timeline::Timeline,
};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const WIDTH: usize = 320;
const HEIGHT: usize = 180;
const AREA: usize = WIDTH * HEIGHT;
const FRAME: usize = AREA * 3 / 2;
const TIME_BASE: i64 = 120_000;
const STROKE: u64 = 7;
const TRIM_IN: u64 = 250;
const TRIM_OUT: u64 = 1_750;
const REFERENCE: u64 = 1_000;
// The inherited Follow result must cover every supported render grid,
// even though only 24/60/120 are exercised below. Anchoring at 500 ms
// inside a 250 ms trim gives 7 whole local frames on the 30p grid and
// integral 250 ms on the other grids. Thus the earliest donor is
// 250 ms + 7/30 s; the last active recipient is 250 ms + 119/120 s.
const FIRST_REQUIRED_TICK: i64 = 250 * (TIME_BASE / 1000) + 7 * (TIME_BASE / 30);
const LAST_REQUIRED_TICK: i64 = 250 * (TIME_BASE / 1000) + 119 * (TIME_BASE / 120);
// Both 250 ms padding sides fit in the two-second source. The upper
// bound includes the final fractional recipient and remains exclusive.
const SEEK: i64 = FIRST_REQUIRED_TICK / (TIME_BASE / 1000) - 250;
const WINDOW: i64 = (LAST_REQUIRED_TICK / (TIME_BASE / 1000) + 1 + 250) - SEEK;
const DONOR_TICK120: i32 = 60;
const SUBJECT_Y: i32 = 42;
const MARK_Y: i32 = 109;
const REFERENCE_X: i32 = 202;

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut c = command(tools.ffmpeg());
    c.args([
        "-nostdin",
        "-v",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    c
}

fn run(c: &mut Command) -> Result<Vec<u8>> {
    let out = c.output().with_context(|| format!("start {c:?}"))?;
    ensure!(
        out.status.success(),
        "{c:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn ffprobe(tools: &MediaTools, media: &Path, args: &[&str]) -> Result<Value> {
    let sibling = tools.ffmpeg().with_file_name("ffprobe");
    let probe = if sibling.is_file() {
        sibling.as_path()
    } else {
        Path::new("ffprobe")
    };
    Ok(serde_json::from_slice(&run(command(probe)
        .args(["-v", "error", "-of", "json"])
        .args(args)
        .arg(media))?)?)
}

fn number(v: &Value) -> Result<i64> {
    if let Some(number) = v.as_i64() {
        return Ok(number);
    }
    Ok(v.as_str()
        .context("missing physical integer clock")?
        .parse()?)
}

fn texture(x: i32, y: i32, seed: u32) -> u8 {
    // Smooth enough at a half-resolution aperture for the independent
    // drifting field, with irreducible fine texture for the picked subject.
    let mixed = |x: i32, y: i32, salt: u32| {
        let v = (x as u32).wrapping_mul(0x8e51_da6d) ^ (y as u32).wrapping_mul(0x9e37_79b9) ^ salt;
        let v = (v ^ (v >> 15)).wrapping_mul(0x7feb_352d);
        let v = (v ^ (v >> 16)).wrapping_mul(0x846c_a68b);
        ((v ^ (v >> 16)) & 255) as i32
    };
    (24 + (3 * mixed(x.div_euclid(3), y.div_euclid(3), seed) + mixed(x, y, seed ^ 0x86bd_2cfe)) / 5)
        as u8
}

fn subject_x(tick120: i32) -> i32 {
    48 + tick120
}

fn plate(tick120: i32) -> u8 {
    if tick120 == DONOR_TICK120 {
        213 // Distinguishable on exactly one real picture at each FPS.
    } else {
        (38 + (tick120 * 3 + 12).rem_euclid(69)) as u8
    }
}

fn expected_source_y(tick120: i32, x: i32, y: i32) -> u8 {
    let sx = x - subject_x(tick120);
    let sy = y - SUBJECT_Y;
    if (0..66).contains(&sx) && (0..83).contains(&sy) {
        if (16..53).contains(&sx) && (55..81).contains(&sy) {
            // Moving marker/swatch is below, and outside, the textured ROI.
            plate(tick120)
        } else {
            texture(sx + 17, sy + 5, 0x639a_32cf)
        }
    } else {
        // Subject moves +120 px/s. Independent background moves left at
        // 60 px/s with a known native-integer quantization.
        texture(x + tick120 / 2, y, 0xbe71_02d7)
    }
}

fn source_movie(tools: &MediaTools, path: &Path, fps: u32) -> Result<()> {
    let mut c = ffmpeg(tools);
    c.args([
        "-f",
        "rawvideo",
        "-pixel_format",
        "yuv420p",
        "-video_size",
        "320x180",
        "-framerate",
    ])
    .arg(fps.to_string())
    .args([
        "-i",
        "pipe:0",
        "-f",
        "lavfi",
        "-i",
        "aevalsrc=0.25*sin(2*PI*457*t)|0.1*sin(2*PI*737*t):s=48000:d=2:c=stereo",
        "-map",
        "0:v:0",
        "-map",
        "1:a:0",
        "-vf",
        "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
        "-pix_fmt",
        "yuv420p",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-qp",
        "0",
        "-bf",
        "0",
        "-threads:v",
        "1",
        "-colorspace",
        "bt709",
        "-color_range",
        "tv",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-video_track_timescale",
        "120000",
        "-movie_timescale",
        "48000",
        "-movflags",
        "+write_colr",
        "-c:a",
        "pcm_s16le",
    ])
    .arg(path)
    .stdin(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = c.spawn()?;
    let written = (|| -> Result<()> {
        let mut input = child.stdin.take().context("source raster pipe")?;
        let mut frame = vec![128u8; FRAME];
        for i in 0..2 * fps {
            let time = (i * 120 / fps) as i32;
            for (p, value) in frame[..AREA].iter_mut().enumerate() {
                *value = expected_source_y(time, (p % WIDTH) as i32, (p / WIDTH) as i32);
            }
            // These ordinal rails are far from both fixed and moving masks.
            for (top, code) in [(7, i), (164, 255 - i)] {
                for j in 0..10 {
                    let bright = match j {
                        0 => true,
                        1 => false,
                        _ => (code >> (j - 2)) & 1 == 1,
                    };
                    let x = 25 + j * 10;
                    for y in top..top + 8 {
                        frame[y * WIDTH + x..y * WIDTH + x + 8].fill(if bright { 213 } else { 23 });
                    }
                }
            }
            input.write_all(&frame)?;
        }
        Ok(())
    })();
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success(),
        "source paint: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    written
}

fn ordinal(frame: &[u8], y: usize, lossless: bool) -> usize {
    let cell = |b: usize| {
        let v = frame[y * WIDTH + 29 + b * 10];
        if lossless {
            assert!(matches!(v, 23 | 213), "physical rail code {v}");
        } else {
            assert!(v < 64 || v > 175, "ambiguous lossy ordinal {v}");
        }
        v > 125
    };
    assert!(cell(0));
    assert!(!cell(1));
    (0..8).fold(0, |code, b| code | (usize::from(cell(b + 2)) << b))
}

fn decode(tools: &MediaTools, path: &Path, count: usize) -> Result<Vec<u8>> {
    let pixels = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-fps_mode",
        "passthrough",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-pix_fmt",
        "yuv420p",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?;
    assert_eq!(pixels.len(), count * FRAME);
    Ok(pixels)
}

fn source_pts(
    tools: &MediaTools,
    path: &Path,
    fps: u32,
    count: usize,
    original: bool,
) -> Result<Vec<i64>> {
    let data = ffprobe(tools, path, &[
        "-select_streams", "v:0", "-show_streams", "-show_frames", "-show_entries",
        "stream=time_base,start_pts,duration_ts:frame=pts,best_effort_timestamp,duration,pkt_duration",
    ])?;
    let s = &data["streams"][0];
    let (a, b) = s["time_base"]
        .as_str()
        .and_then(|v| v.split_once('/'))
        .context("real video time base")?;
    let (a, b) = (a.parse::<i64>()?, b.parse::<i64>()?);
    assert!(a > 0 && b > 0);
    if original {
        assert_eq!((a, b), (1, TIME_BASE));
    }
    assert_eq!(number(&s["start_pts"])?, 0);
    let scale = a * i64::from(fps);
    assert_eq!(number(&s["duration_ts"])? * scale, count as i64 * b);
    let frames = data["frames"].as_array().context("real presented frames")?;
    assert_eq!(frames.len(), count);
    frames
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let p = number(&v["pts"])?;
            assert_eq!(p, number(&v["best_effort_timestamp"])?);
            assert_eq!(
                p * scale,
                b * i as i64,
                "{path:?} physical time at frame {i}"
            );
            assert_eq!(
                number(v.get("duration").unwrap_or(&v["pkt_duration"]))? * scale,
                b
            );
            Ok(p)
        })
        .collect()
}

fn clock_buckets(pts: &[i64]) -> Vec<i64> {
    // Independent integer half-open selection from all physical source
    // presentations, including exact seek offset, not a 12fps transcode.
    let offset = SEEK * TIME_BASE / 1000;
    let end = offset + WINDOW * TIME_BASE / 1000;
    let mut buckets = std::collections::BTreeMap::new();
    for &p in pts {
        if (offset..end).contains(&p) {
            buckets.entry((p - offset) * 12 / TIME_BASE).or_insert(p);
        }
    }
    let mut selected = Vec::new();
    for point in buckets.into_values() {
        if selected
            .last()
            .is_none_or(|&before| (point - before) * 24 >= TIME_BASE)
        {
            selected.push(point);
        }
    }
    selected
}

fn witness_trajectory(
    tools: &MediaTools,
    path: &Path,
    f: &TemporalFollow,
    anchor: &SubjectRoiAnchor,
    timestamps: &[i64],
    fps: u32,
) -> Result<()> {
    assert_eq!((f.seek_ms, f.window_ms), (SEEK as u64, WINDOW as u64));
    assert_eq!((f.fit_width, f.fit_height), (WIDTH as u32, HEIGHT as u32));
    assert_eq!((anchor.width, anchor.height), (WIDTH as u32, HEIGHT as u32));
    assert_eq!(
        (anchor.time_base_num, anchor.time_base_den),
        (1, TIME_BASE as u32)
    );
    let offset = SEEK * TIME_BASE / 1000;
    let expected_first_relative_pts = timestamps[0] - offset;
    assert!(expected_first_relative_pts > 0);
    assert_eq!(anchor.pts, expected_first_relative_pts);
    let anchor_real_index = timestamps[0] * i64::from(fps) / TIME_BASE;
    // Independent sequential single-picture decoding confirms that the
    // user's ROI is seeded on the actual first selected physical picture.
    let detector = format!("select='eq(n,{anchor_real_index})',format=gray");
    let gray = run(ffmpeg(tools).arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-vf",
        &detector,
        "-frames:v",
        "1",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-pix_fmt",
        "gray",
        "-f",
        "rawvideo",
        "pipe:1",
    ]))?;
    assert!(anchor.pixels == gray, "first physical ROI image differs");

    let c = f
        .profile
        .source_clock()
        .context("observed rather than invented motion clock")?;
    assert_eq!(
        (c.first_pts, c.time_base_num, c.time_base_den),
        (anchor.pts, 1, TIME_BASE as u32)
    );
    assert_eq!(c.ticks.len(), timestamps.len());
    assert_eq!(f.profile.samples.len(), timestamps.len());
    let native_step = TIME_BASE / i64::from(fps);
    let first_tick = timestamps[0] * 120 / TIME_BASE;
    for (i, ((sample, &tick), &pts)) in f
        .profile
        .samples
        .iter()
        .zip(&c.ticks)
        .zip(timestamps)
        .enumerate()
    {
        assert_eq!(pts % native_step, 0);
        assert_eq!(offset + anchor.pts + tick as i64, pts);
        let dx = (pts * 120 / TIME_BASE - first_tick) as f32;
        assert!(
            (sample.x * WIDTH as f32 - dx).abs() <= 0.01,
            "{fps}p tick {pts}: {sample:?} vs {dx}px"
        );
        assert!((sample.y * HEIGHT as f32).abs() <= 0.01);
        assert!(sample.confidence >= 0.58 && sample.confidence <= 1.0);
        assert_eq!(
            sample.quality,
            if i == 0 {
                MotionQuality::Anchor
            } else {
                MotionQuality::Measured
            }
        );
    }
    assert!(timestamps.len() > 5);
    Ok(())
}

#[derive(PartialEq, Eq)]
struct Audio {
    ledger: Value,
    pcm: Vec<u8>,
}

fn audio(tools: &MediaTools, media: &Path) -> Result<Audio> {
    let ledger = ffprobe(tools, media, &[
        "-select_streams", "a:0", "-show_streams", "-show_packets", "-show_data_hash", "sha256", "-show_entries",
        "stream=codec_name,channels,sample_rate,time_base,start_pts,duration_ts:packet=pts,dts,duration,size,data_hash,side_data_list:packet_side_data=side_data_type,skip_samples,discard_padding",
    ])?;
    let a = &ledger["streams"][0];
    assert_eq!(a["codec_name"], "aac");
    assert_eq!(number(&a["sample_rate"])?, 48_000);
    assert_eq!(number(&a["channels"])?, 2);
    assert_eq!(a["time_base"], "1/48000");
    assert_eq!(number(&a["start_pts"])?, 0);
    assert_eq!(number(&a["duration_ts"])?, 72_000);
    let packets = ledger["packets"].as_array().context("real AAC packets")?;
    assert_eq!(number(&packets[0]["pts"])?, -1024);
    assert_eq!(
        number(&packets[0]["side_data_list"][0]["skip_samples"])?,
        1024
    );
    for (i, p) in packets.iter().enumerate() {
        assert_eq!(number(&p["pts"])?, (i as i64 - 1) * 1024);
        assert_eq!(p["pts"], p["dts"]);
        assert!(p["data_hash"].as_str().is_some_and(|s| s.len() == 71));
    }
    let pcm = run(ffmpeg(tools).arg("-i").arg(media).args([
        "-map",
        "0:a:0",
        "-vn",
        "-c:a",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ]))?;
    assert_eq!(pcm.len() % 8, 0);
    assert!((72_000..73_024).contains(&(pcm.len() / 8)));
    assert!(pcm.chunks_exact(8).any(|s| {
        let l = f32::from_le_bytes(s[..4].try_into().unwrap());
        let r = f32::from_le_bytes(s[4..].try_into().unwrap());
        l.abs() > 0.1 && (l - r).abs() > 0.1
    }));
    Ok(Audio { ledger, pcm })
}

fn hard(x: i32, y: i32, center_x: i32) -> bool {
    // r=180/16=11.25 exactly. Integer center distances avoid invoking the
    // painter, geometry helpers, fitted curve or its accumulator.
    16 * ((x - center_x).pow(2) + (y - MARK_Y).pow(2)) <= 45_i32.pow(2)
}

fn paint_oracle(unpainted: &[u8], actual: &[u8], fps: u32, tracked: bool) -> usize {
    let rate = fps as usize;
    let offset = rate / 4;
    let donor = &unpainted[offset * FRAME..(offset + 1) * FRAME];
    let mut changes = 0;
    for (n, frame) in actual.chunks_exact(FRAME).enumerate() {
        let start = n * FRAME;
        let current = &unpainted[start..start + FRAME];
        let time120 = ((offset + n) * 120 / rate) as i32;
        assert_eq!(ordinal(frame, 10, true), offset + n);
        assert_eq!(ordinal(frame, 168, true), 255 - offset - n);
        if !(rate / 2..rate).contains(&n) {
            assert!(frame == current, "{fps}p outside half-open window #{n}");
            continue;
        }
        let center_x = if tracked {
            subject_x(time120) + 34
        } else {
            REFERENCE_X
        };
        let donor_dx = if tracked { DONOR_TICK120 - time120 } else { 0 };
        for (i, &v) in frame[..AREA].iter().enumerate() {
            let x = (i % WIDTH) as i32;
            let y = (i / WIDTH) as i32;
            let wanted = if hard(x, y, center_x) {
                donor[y as usize * WIDTH + (x + donor_dx) as usize]
            } else {
                current[i]
            };
            assert_eq!(
                v, wanted,
                "{fps}p frame {n} pixel ({x},{y}) tracked={tracked}"
            );
            changes += usize::from(v != current[i]);
        }
        assert!(
            frame[AREA..] == current[AREA..],
            "neutral encoded chroma changed"
        );
    }
    changes
}

fn export(tools: &MediaTools, cut: &Timeline, output: &Path) -> Result<()> {
    let mut s = ExportSettings::from_timeline(cut);
    s.video_rate = VideoRate::Crf(0);
    s.audio_kbps = 320;
    render_with_settings(tools, cut, output, &s, |_| {})
}

#[test]
fn measured_selected_subject_moves_the_existing_freeze_mask_and_donor() -> Result<()> {
    let tools = MediaTools::discover()?;
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let stop = AtomicBool::new(false);
    for fps in [24, 60, 120] {
        let stage = base.join(format!("Native-{fps}"));
        let live = stage.join("Original");
        fs::create_dir_all(&live)?;
        let file = live.join("Opposing physical layers.mov");
        source_movie(&tools, &file, fps)?;
        let bytes = fs::read(&file)?;
        let f = fps as usize;
        let count = f * 3 / 2;
        let input_pts = source_pts(&tools, &file, fps, 2 * f, true)?;
        let source = decode(&tools, &file, 2 * f)?;
        for (n, view) in source.chunks_exact(FRAME).enumerate() {
            let time = (n * 120 / f) as i32;
            assert_eq!(ordinal(view, 10, true), n);
            // This witness visits the whole two-second original, including
            // the tail where the swatch's center moves outside the raster.
            // Offset 26 stays within both the authored plateau and the frame.
            let x = subject_x(time) + 26;
            assert!(
                (0..WIDTH as i32).contains(&x),
                "{fps}p source frame {n}, tick {time}: swatch witness x={x} outside frame"
            );
            assert_eq!(
                view[MARK_Y as usize * WIDTH + x as usize],
                plate(time),
                "{fps}p source frame {n}, tick {time}, swatch witness x={x}"
            );
            assert!(view[AREA..].iter().all(|&x| x == 128));
        }
        let media = tools.probe(&file)?;
        assert_eq!(media.duration_ms, 2_000);
        assert!(media.has_audio);
        let mut dry = Timeline::default();
        (dry.base.width, dry.base.height, dry.base.fps) = (WIDTH as u32, HEIGHT as u32, fps);
        let clip = dry.append_video(media)?;
        dry.trim_video(0, TRIM_IN, TRIM_OUT)?;
        let mut fixed = dry.clone();
        let authored = TemporalStroke {
            id: STROKE,
            start_ms: 750,
            end_ms: 1_250,
            mode: TemporalMode::Freeze { anchor_ms: 500 },
            points: vec![BrushPoint {
                x: (REFERENCE_X as f32 + 0.5) / WIDTH as f32,
                y: (MARK_Y as f32 + 0.5) / HEIGHT as f32,
            }],
            radius: 0.0625,
            feather: 0.0,
            strength: 1.0,
        };
        fixed.set_temporal_strokes(clip, vec![authored.clone()])?;
        let old_project = stage.join("Existing ordinary Freeze.kadrs");
        fixed.save(&old_project)?;
        let old_bytes = fs::read(&old_project)?;
        let fixed = Timeline::load(&old_project)?;
        let snapshot = fixed.clone();

        let anchor =
            load_temporal_follow_subject_anchor(&tools, &fixed, clip, STROKE, REFERENCE, &stop)?;
        let expected = clock_buckets(&input_pts);
        let seed = *input_pts
            .iter()
            .find(|&&p| p >= SEEK * (TIME_BASE / 1000))
            .context("first physical original at the independently derived seek")?;
        assert_eq!(expected.first(), Some(&seed));
        // Seed is original ordinal 6/14/28 respectively on these three
        // physical CFR files, not a resampled frame at the 233 ms seek.
        assert_eq!(
            seed / (TIME_BASE / i64::from(fps)),
            match fps {
                24 => 6,
                60 => 14,
                120 => 28,
                _ => unreachable!("fixture covers 24/60/120"),
            }
        );
        let first = (seed * 120 / TIME_BASE) as i32;
        let left = subject_x(first) as u32;
        let roi = SubjectRoi {
            x0: left + 12,
            y0: 50,
            x1: left + 51,
            y1: 89,
        };
        let profile = analyze_temporal_follow_subject(
            &tools, &fixed, clip, STROKE, REFERENCE, &anchor, roi, &stop,
        )?;
        profile.validate()?;
        witness_trajectory(&tools, &file, &profile, &anchor, &expected, fps)?;
        assert_eq!(fixed, snapshot);
        assert_eq!(fs::read(&old_project)?, old_bytes);
        assert_eq!(fs::read(&file)?, bytes);
        let mut subject = fixed.clone();
        subject.set_temporal_follow(clip, STROKE, Some(profile.clone()))?;
        assert_eq!(subject.temporal_strokes_for(clip), &[authored]);
        let save = stage.join("Attached XY.kadrs");
        subject.save(&save)?;
        let wire: Value = serde_json::from_slice(&fs::read(&save)?)?;
        // This is the existing Timeline schema for ordinary tracked brush,
        // not a new rectangle, tracker or preset serialization.
        assert_eq!(wire["version"], 29);
        assert_eq!(
            wire["timeline"]["temporal_follows"][clip.to_string().as_str()]
                [STROKE.to_string().as_str()],
            serde_json::to_value(&profile)?
        );
        let copy = Timeline::load(&save)?;
        assert_eq!(copy, subject);

        let dry_file = stage.join("Dry.mp4");
        let fixed_file = stage.join("Prior static Freeze.mp4");
        let subject_file = stage.join("Local subject Freeze.mp4");
        for (timeline, output) in [
            (&dry, &dry_file),
            (&fixed, &fixed_file),
            (&copy, &subject_file),
        ] {
            export(&tools, timeline, output)?;
        }
        let baseline = decode(&tools, &dry_file, count)?;
        let physical = decode(&tools, &subject_file, count)?;
        assert!(
            baseline == source[(f / 4) * FRAME..(f / 4 + count) * FRAME],
            "dry path moved/re-quantized original pictures"
        );
        let fixed_pixels = decode(&tools, &fixed_file, count)?;
        assert!(paint_oracle(&baseline, &fixed_pixels, fps, false) > (f / 2) * 350);
        let changed = paint_oracle(&baseline, &physical, fps, true);
        assert!(changed > (f / 2) * 370, "no visible local switched swatch");
        let a = audio(&tools, &dry_file)?;
        let program_pts = source_pts(&tools, &dry_file, fps, count, false)?;
        for p in [&fixed_file, &subject_file] {
            assert_eq!(program_pts, source_pts(&tools, p, fps, count, false)?);
            assert!(
                a == audio(&tools, p)?,
                "unchanged original AAC/PCM was expected"
            );
        }
        let early = f / 2; // exact 750 ms physical recipient, before the reference
        let time = ((f / 4 + early) * 120 / f) as i32;
        let probe = (early * FRAME) + MARK_Y as usize * WIDTH + (subject_x(time) + 34) as usize;
        assert_eq!(physical[probe], 213);
        assert_eq!(baseline[probe], plate(time));
        assert_eq!(fixed_pixels[probe], baseline[probe]);

        // Old global remains independent. If its normal reliability gates
        // refuse this composite motion, do not claim a positive global track.
        match analyze_temporal_follow(&tools, &fixed, clip, STROKE, REFERENCE, &stop) {
            Ok(global) => {
                let [x, _] = global
                    .source_offset_at_frame(fps, early as u64)
                    .context("global source phase")?;
                assert!(
                    x > 8.0 / WIDTH as f64,
                    "{fps}p global should move left over time (positive at the earlier frame)"
                );
                let mut global_t = fixed.clone();
                global_t.set_temporal_follow(clip, STROKE, Some(global))?;
                let output = stage.join("Prior Global on opposing field.mp4");
                export(&tools, &global_t, &output)?;
                let global = decode(&tools, &output, count)?;
                assert_eq!(global[probe], baseline[probe]);
                assert!(global != physical);
                assert!(a == audio(&tools, &output)?);
                assert_eq!(program_pts, source_pts(&tools, &output, fps, count, false)?);
                eprintln!("{fps}p old Global active: physically different from selected subject");
            }
            Err(error) => {
                let chain = format!("{error:#}");
                ensure!(
                    chain.contains("trustworthy source coverage")
                        && (chain.contains("weak evidence")
                            || chain.contains("four contiguous")
                            || chain.contains("zoom or roll")),
                    "unexpected old Global failure: {chain}",
                );
                eprintln!("{fps}p old Global explicitly declined comparison: {chain}");
            }
        }

        // Real original Draft at the same authored low raster, normally
        // lossy: compare an interior swatch pixel and physical ordinal, not
        // pretend that a stock preview and CRF0 export are wholly bit-equal.
        let draft = stage.join("Original Draft.mp4");
        render_original_draft_cancelable(
            &tools,
            &copy,
            &draft,
            (WIDTH as u32, HEIGHT as u32),
            &stop,
            |_| {},
        )?;
        let shown = decode(&tools, &draft, count)?;
        assert_eq!(
            ordinal(&shown[early * FRAME..(early + 1) * FRAME], 10, false),
            f / 4 + early
        );
        assert!(
            shown[probe].abs_diff(213) <= 6,
            "{fps}p lossy Draft pixel {}",
            shown[probe]
        );
        assert_eq!(program_pts, source_pts(&tools, &draft, fps, count, false)?);

        let mut clear = copy.clone();
        clear.set_temporal_follow(clip, STROKE, None)?;
        assert_eq!(clear, fixed);
        if fps == 24 {
            let packed = stage.join("Portable original location");
            let r = write_portable_copy(&copy, &packed, &stop)?;
            assert_eq!(r.assets, 1);
            assert_eq!(verify_portable_copy(&packed, &stop)?, r);
            let moved = stage.join("Portable relocated");
            fs::rename(&packed, &moved)?;
            fs::rename(&live, stage.join("Original withheld"))?;
            assert!(!file.exists() && !packed.exists());

            let cold_tools = MediaTools::discover()?;
            let packed = verify_portable_copy(&moved, &stop)?;
            let cold_cut = Timeline::load(&packed.project_file)?;
            assert_eq!(cold_cut.temporal_follow(clip, STROKE), Some(&profile));
            let out = stage.join("Cold moved exact.mp4");
            export(&cold_tools, &cold_cut, &out)?;
            assert!(physical == decode(&cold_tools, &out, count)?);
            assert!(a == audio(&cold_tools, &out)?);
            assert_eq!(
                program_pts,
                source_pts(&cold_tools, &out, fps, count, false)?
            );

            let cleared_output = stage.join("Clear kept ordinary Freeze.mp4");
            let mut portable_clear = cold_cut.clone();
            portable_clear.set_temporal_follow(clip, STROKE, None)?;
            export(&cold_tools, &portable_clear, &cleared_output)?;
            assert!(fixed_pixels == decode(&cold_tools, &cleared_output, count)?);
            assert!(a == audio(&cold_tools, &cleared_output)?);
        }
        eprintln!("{fps}p: {} real fitted samples, {changed} exact changed Y codes; distinct normalized Freeze donor, no clock or audio drift", expected.len());
        fs::remove_dir_all(&stage)?;
    }
    Ok(())
}
