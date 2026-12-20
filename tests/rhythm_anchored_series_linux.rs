//! Independent public-API and real audio/video witness for manual two-anchor Rhythm.
#![cfg(target_os = "linux")]

use anyhow::{ensure, Context, Result};
use kadrs::{
    compose::render_with_settings,
    export_settings::{ExportSettings, VideoRate},
    impact::ImpactPreset,
    impact_v2::{plan_impact_from_beats, ImpactBeatRequest, ImpactPresetFx},
    media::MediaTools,
    rhythm::{analyze_rhythm, BeatMarker},
    rhythm_anchored_review::{prepare_anchored_rhythm_review, AnchoredRhythmSelection},
    rhythm_decode::decode_rhythm_audio,
    timeline::{AudioClip, Timeline},
    track_locks::Lane,
};
use serde_json::Value;
use std::{
    f64::consts::TAU,
    fs::{self, File},
    io::Write,
    os::unix::fs::MetadataExt,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
};

const SPS: u64 = 48_000;
const W: usize = 128;
const H: usize = 80;
const Y: usize = W * H;
const FRAME: usize = Y * 3 / 2;
const VIDEO_MS: u64 = 4_000;
const FPS: u64 = 24;
const VIDEO_FRAMES: usize = 96;
const WAV_MS: u64 = 4_500;
const TRIM_IN: u64 = 511;
const TRIM_OUT: u64 = 4_158;
const PLACED: u64 = 353;
const OFFSET: u64 = 119;
const LEN: u64 = 2_600;
const SOURCE_SELECTION: u64 = TRIM_IN + OFFSET;
const PROGRAM_SELECTION: u64 = PLACED + OFFSET;
const A1: u64 = 17;
const PHASE: u64 = 9_197;
const PERIOD: u64 = 26_413;
const EXPECTED: [u64; 4] = [31_853, 58_266, 84_679, 111_092];
const ATTACK: u32 = 6_000;
const HOLD: u32 = 6_000;
const DECAY: u32 = 8_000;

fn run(c: &mut Command) -> Result<Vec<u8>> {
    let out = c.output().with_context(|| format!("launch {c:?}"))?;
    ensure!(
        out.status.success(),
        "{c:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn ffmpeg(tools: &MediaTools) -> Command {
    let mut c = Command::new(tools.ffmpeg());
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

fn base_tone(sample: u64) -> [i16; 2] {
    let t = sample as f64 / SPS as f64;
    [
        (0.064 * 32768.0 * (TAU * 447.3 * t).sin()).round() as i16,
        (0.047 * 32768.0 * (TAU * 813.7 * t).sin()).round() as i16,
    ]
}

fn make_wav(path: &Path) -> Result<Vec<[i16; 2]>> {
    let mut stereo: Vec<_> = (0..WAV_MS * 48).map(base_tone).collect();
    let mut hit = |at: usize| {
        let mut fuzzer = 0xa428_a28d_u32;
        for (i, dst) in stereo[at..].iter_mut().take(2_900).enumerate() {
            fuzzer ^= fuzzer << 13;
            fuzzer ^= fuzzer >> 17;
            fuzzer ^= fuzzer << 5;
            let t = i as f64 / SPS as f64;
            let v = 12_500.0
                * (0.72 * (TAU * 105.0 * t).cos() * (-60.0 * t).exp()
                    + 0.12 * (f64::from(fuzzer >> 16) / 32768.0 - 1.0) * (-420.0 * t).exp());
            dst[0] += v.round() as i16;
            dst[1] -= (0.77 * v).round() as i16;
        }
    };
    for i in 0..4 {
        hit((SOURCE_SELECTION * 48 + PHASE + i * PERIOD) as usize);
    }
    // Extra nonuniform attacks in the placed clip but outside the selection.
    for source_sample in [535 * 48 + 11, 3_540 * 48 + 23] {
        hit(source_sample);
    }
    let length = (stereo.len() * 4) as u32;
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + length).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16_u32.to_le_bytes());
    wav.extend(1_u16.to_le_bytes());
    wav.extend(2_u16.to_le_bytes());
    wav.extend((SPS as u32).to_le_bytes());
    wav.extend((SPS as u32 * 4).to_le_bytes());
    wav.extend(4_u16.to_le_bytes());
    wav.extend(16_u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(length.to_le_bytes());
    for [l, r] in &stereo {
        wav.extend(l.to_le_bytes());
        wav.extend(r.to_le_bytes());
    }
    fs::write(path, wav)?;
    Ok(stereo)
}

fn make_video(tools: &MediaTools, file: &Path) -> Result<()> {
    let mut child = ffmpeg(tools)
        .args([
            "-f", "rawvideo", "-pixel_format", "yuv420p", "-video_size", "128x80", "-framerate", "24",
            "-color_range", "tv", "-colorspace", "bt709", "-i", "pipe:0", "-an", "-vf",
            "setsar=1,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
            "-c:v", "libx264", "-preset", "ultrafast", "-qp", "0", "-bf", "0", "-threads:v", "1",
            "-color_range", "tv", "-colorspace", "bt709", "-color_trc", "bt709", "-color_primaries", "bt709",
            "-video_track_timescale", "24000", "-movflags", "+write_colr",
        ])
        .arg(file)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let written = (|| -> Result<()> {
        let mut writer = child.stdin.take().context("missing original video pipe")?;
        let mut raw = vec![128_u8; FRAME];
        for id in 0_usize..VIDEO_FRAMES {
            raw[..Y].fill(72);
            for (row, top) in [5, 65].into_iter().enumerate() {
                let code = if row == 0 { id } else { 127 - id };
                for bit in 0..16 {
                    let high = match bit {
                        0 => true,
                        1 => false,
                        2..=8 => (code >> (bit - 2)) & 1 != 0,
                        _ => (code >> (bit - 9)) & 1 == 0,
                    };
                    let left = 16 + 6 * bit;
                    for y in top..top + 8 {
                        raw[y * W + left..y * W + left + 6].fill(if high { 169 } else { 35 });
                    }
                }
            }
            writer.write_all(&raw)?;
        }
        Ok(())
    })();
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success(),
        "make video: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    written
}

fn integer(v: &Value) -> Result<i128> {
    if let Some(s) = v.as_str() {
        Ok(s.parse()?)
    } else {
        Ok(i128::from(
            v.as_i64().context("expected integer timestamp")?,
        ))
    }
}

fn program_clock(tools: &MediaTools, video: &Path) -> Result<()> {
    let sibling = tools.ffmpeg().with_file_name("ffprobe");
    let bin = if sibling.is_file() {
        sibling.as_path()
    } else {
        Path::new("ffprobe")
    };
    let json: Value = serde_json::from_slice(&run(Command::new(bin)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_streams",
            "-show_frames",
            "-show_entries",
            "stream=time_base,width,height,codec_name,pix_fmt:frame=pts",
            "-of",
            "json",
        ])
        .arg(video))?)?;
    let stream = &json["streams"][0];
    assert_eq!(
        (integer(&stream["width"])?, integer(&stream["height"])?),
        (128, 80)
    );
    assert_eq!(stream["codec_name"], "h264");
    assert_eq!(stream["pix_fmt"], "yuv420p");
    let (a, b) = stream["time_base"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .context("missing time base")?;
    let (a, b) = (a.parse::<i128>()?, b.parse::<i128>()?);
    assert!(a > 0 && b > 0);
    let frames = json["frames"]
        .as_array()
        .context("physical video frames missing")?;
    assert_eq!(frames.len(), VIDEO_FRAMES);
    for (n, frame) in frames.iter().enumerate() {
        assert_eq!(
            integer(&frame["pts"])? * a * i128::from(FPS),
            n as i128 * b,
            "physical ordinal {n}"
        );
    }
    Ok(())
}

fn planes(tools: &MediaTools, file: &Path) -> Result<Vec<u8>> {
    let out = run(ffmpeg(tools).arg("-i").arg(file).args([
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
    assert_eq!(out.len(), VIDEO_FRAMES * FRAME);
    Ok(out)
}

fn audio(tools: &MediaTools, file: &Path, packets: bool) -> Result<Vec<u8>> {
    let mut c = ffmpeg(tools);
    c.arg("-i").arg(file).args(["-map", "0:a:0"]);
    c.args(if packets {
        ["-c:a", "copy", "-f", "adts"]
    } else {
        ["-c:a", "pcm_f32le", "-f", "f32le"]
    });
    run(c.arg("pipe:1"))
}

fn rms(pcm: &[u8], range: std::ops::Range<u64>, ch: usize) -> f64 {
    let pairs = (range.end - range.start) as f64;
    let sum = range
        .map(|n| {
            let i = n as usize * 8 + 4 * ch;
            f64::from(f32::from_le_bytes(pcm[i..i + 4].try_into().unwrap())).powi(2)
        })
        .sum::<f64>();
    (sum / pairs).sqrt()
}

fn rails(raw: &[u8]) -> [usize; 2] {
    [9, 69].map(|y| {
        let get = |b: usize| f64::from(raw[y * W + 19 + 6 * b]);
        let (hi, lo) = (get(0), get(1));
        assert!(hi - lo > 100.0);
        let mid = (hi + lo) / 2.0;
        (0..7).fold(0, |id, b| {
            let (on, inverse) = (get(b + 2), get(b + 9));
            assert_ne!(on > mid, inverse > mid);
            assert!((on - mid).abs() > 45.0 && (inverse - mid).abs() > 45.0);
            id | (usize::from(on > mid) << b)
        })
    })
}

fn export(tools: &MediaTools, cut: &Timeline, dst: &Path) -> Result<()> {
    let mut settings = ExportSettings::from_timeline(cut);
    settings.video_rate = VideoRate::Crf(0);
    render_with_settings(tools, cut, dst, &settings, |_| {})
}

fn weight(sample: u64, peak: u64) -> f64 {
    let a = u64::from(ATTACK);
    let h = peak + u64::from(HOLD);
    let d = u64::from(DECAY);
    match sample {
        s if s <= peak - a || s >= h + d => 0.0,
        s if s < peak => (s - (peak - a)) as f64 / a as f64,
        s if s <= h => 1.0,
        s => (h + d - s) as f64 / d as f64,
    }
}

#[test]
fn exact_manual_series_after_detected_absence_then_only_explicit_impact_changes_av() -> Result<()> {
    let Ok(tools) = MediaTools::discover() else {
        eprintln!("skipped: existing FFmpeg/FFprobe is unavailable");
        return Ok(());
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let wav = root.join("Four physical attacks at fractional milliseconds.wav");
    let physical = make_wav(&wav)?;
    let video = root.join("Original ordinal image board.mp4");
    make_video(&tools, &video)?;
    let wav_bytes = fs::read(&wav)?;
    let video_bytes = fs::read(&video)?;
    let stop = AtomicBool::new(false);
    let decoded = decode_rhythm_audio(
        &tools,
        &wav,
        SOURCE_SELECTION,
        SOURCE_SELECTION + LEN,
        &stop,
    )?;
    let selected =
        &physical[(SOURCE_SELECTION * 48) as usize..((SOURCE_SELECTION + LEN) * 48) as usize];
    assert_eq!(selected.len(), decoded.len());
    for (actual, expected) in decoded.iter().zip(selected) {
        assert_eq!(
            actual.map(f32::to_bits),
            expected.map(|v| (f32::from(v) / 32768.0).to_bits())
        );
    }
    let analysis = analyze_rhythm(&decoded, &stop)?;
    // Genuine four finite audible anchors in a 2.6 s window. The unchanged
    // detector correctly withholds a grid; W4 independently covers long gaps.
    assert!(analysis.grid.is_none() && analysis.silent_gap.is_none());
    assert!(!analysis.onsets.is_empty());
    for (i, expected) in EXPECTED.into_iter().enumerate() {
        let relative = PHASE + i as u64 * PERIOD;
        let sample = SOURCE_SELECTION * 48 + relative;
        assert_eq!(expected, PROGRAM_SELECTION * 48 + relative);
        assert_ne!(expected % 48, 0);
        assert_eq!(selected[relative as usize - 1], base_tone(sample - 1));
        assert!(
            (i32::from(selected[relative as usize][0]) - i32::from(base_tone(sample)[0])).abs()
                > 6_000
        );
    }

    let mut cut = Timeline::default();
    (cut.base.width, cut.base.height, cut.base.fps) = (W as u32, H as u32, FPS as u32);
    let source = tools.probe(&video)?;
    assert_eq!(source.duration_ms, VIDEO_MS);
    assert!(!source.has_audio);
    cut.append_video(source)?;
    let (path, ms) = tools.probe_audio(&wav)?;
    assert_eq!(ms, WAV_MS);
    cut.audio.push(AudioClip {
        id: A1,
        path,
        source_duration_ms: ms,
        in_ms: TRIM_IN,
        out_ms: TRIM_OUT,
        start_ms: PLACED,
        gain: 0.85,
        track: 0,
    });
    assert_eq!(cut.duration_ms(), VIDEO_MS);
    let older = BeatMarker {
        id: 19,
        sample: EXPECTED[0] - 8_001,
    };
    let same = BeatMarker {
        id: 721,
        sample: EXPECTED[1],
    };
    let later = BeatMarker {
        id: 57,
        sample: EXPECTED[3] + 16_001,
    };
    cut.set_beat_markers(vec![older.clone(), same.clone(), later.clone()])?;
    let request = AnchoredRhythmSelection {
        clip_id: A1,
        offset_ms: OFFSET,
        duration_ms: LEN,
        first: EXPECTED[0],
        second: EXPECTED[1],
        count: EXPECTED.len(),
    };
    let project = root.join("Normal existing Rhythm project.kadrs");
    cut.save(&project)?;
    let before_project = fs::read(&project)?;
    let baseline = cut.clone();
    let before_export = root.join("01-original.mp4");
    export(&tools, &cut, &before_export)?;
    program_clock(&tools, &before_export)?;

    for invalid in [
        AnchoredRhythmSelection {
            clip_id: A1 + 1,
            ..request
        },
        AnchoredRhythmSelection {
            count: 2,
            ..request
        },
        AnchoredRhythmSelection {
            second: request.first,
            ..request
        },
        AnchoredRhythmSelection {
            count: 8,
            ..request
        },
        AnchoredRhythmSelection {
            offset_ms: OFFSET + LEN + 2_000,
            ..request
        },
    ] {
        assert!(prepare_anchored_rhythm_review(&cut, invalid).is_err());
    }
    let end = (PROGRAM_SELECTION + LEN) * 48;
    assert!(prepare_anchored_rhythm_review(
        &cut,
        AnchoredRhythmSelection {
            first: end - PERIOD * 2,
            second: end - PERIOD,
            count: 3,
            ..request
        }
    )
    .is_err());
    let mut locked = cut.clone();
    locked.set_edit_lock(Lane::Audio(0), true)?;
    assert!(prepare_anchored_rhythm_review(&locked, request).is_err());
    let mut conflicts = cut.clone();
    let mut marks = conflicts.beat_markers.clone();
    marks.push(BeatMarker {
        id: 52,
        sample: EXPECTED[1] + 1,
    });
    conflicts.set_beat_markers(marks)?;
    assert!(prepare_anchored_rhythm_review(&conflicts, request).is_err());

    let review = prepare_anchored_rhythm_review(&cut, request)?;
    assert_eq!(review.request(), request);
    review.revalidate(&cut, request)?;
    assert_eq!(review.plan().samples, EXPECTED);
    assert_eq!(
        (
            review.plan().period,
            review.plan().added,
            review.plan().reused
        ),
        (PERIOD, 3, 1)
    );
    for expected in EXPECTED {
        assert_eq!(
            cut.map_rhythm_sample(A1, OFFSET, expected - PROGRAM_SELECTION * 48)?,
            expected
        );
    }
    assert_eq!(cut, baseline);
    assert_eq!(fs::read(&project)?, before_project);
    let mut changed_request = cut.clone();
    let new_request = AnchoredRhythmSelection {
        count: 3,
        ..request
    };
    assert!(review.apply(&mut changed_request, new_request).is_err());
    assert_eq!(changed_request, baseline);
    let mut trim_changed = cut.clone();
    trim_changed.audio[0].in_ms += 1;
    let prior = trim_changed.clone();
    assert!(review.apply(&mut trim_changed, request).is_err());
    assert_eq!(trim_changed, prior);

    assert_eq!(review.apply(&mut cut, request)?, 3);
    let wanted = vec![
        older,
        BeatMarker {
            id: 722,
            sample: EXPECTED[0],
        },
        same,
        BeatMarker {
            id: 723,
            sample: EXPECTED[2],
        },
        BeatMarker {
            id: 724,
            sample: EXPECTED[3],
        },
        later,
    ];
    let mut regular = baseline.clone();
    regular.set_beat_markers(wanted)?;
    assert_eq!(cut, regular);
    assert!(cut.impact_pulses.is_empty());
    assert_eq!(
        fs::read(&project)?,
        before_project,
        "authors an edit, not an implicit Save"
    );
    let previously_applied = cut.clone();
    assert!(review.apply(&mut cut, request).is_err());
    assert_eq!(cut, previously_applied);
    let all_reused = prepare_anchored_rhythm_review(&cut, request)?;
    assert_eq!((all_reused.plan().added, all_reused.plan().reused), (0, 4));
    assert_eq!(all_reused.apply(&mut cut, request)?, 0);
    assert_eq!(cut, previously_applied);

    cut.save(&project)?;
    let authored_disk = fs::read(&project)?;
    let ordinary_path = root.join("Same ordinary BeatMarker file.kadrs");
    regular.save(&ordinary_path)?;
    assert_eq!(authored_disk, fs::read(ordinary_path)?);
    assert_eq!(
        serde_json::from_slice::<Value>(&before_project)?["version"],
        serde_json::from_slice::<Value>(&authored_disk)?["version"]
    );
    let mut reopened = Timeline::load(&project)?;
    assert_eq!(reopened, regular);
    let authored_render = root.join("02-metadata-only.mp4");
    export(&tools, &reopened, &authored_render)?;
    assert_eq!(
        fs::read(&before_export)?,
        fs::read(&authored_render)?,
        "metadata must not change MP4 video, PTS or AAC"
    );

    let impact = plan_impact_from_beats(
        &reopened,
        ImpactBeatRequest {
            start_sample: EXPECTED[0] - u64::from(ATTACK) - 1,
            end_sample: EXPECTED[3] + u64::from(HOLD + DECAY) + 1,
            stride: 1,
            preset: ImpactPresetFx {
                shape: ImpactPreset {
                    attack_samples: ATTACK,
                    hold_samples: HOLD,
                    decay_samples: DECAY,
                    intensity: 1.0,
                    flash: 0.8,
                    duck: 0.5,
                },
                chroma: None,
            },
        },
    )?;
    assert_eq!(impact.picked_peaks, EXPECTED);
    assert_eq!(impact.skipped_edges, 0);
    assert_eq!(
        reopened, regular,
        "Impact review must not yet author effects"
    );
    assert_eq!(impact.apply(&mut reopened)?, 4);
    assert_eq!(
        reopened
            .impact_pulses
            .iter()
            .map(|p| p.peak_sample)
            .collect::<Vec<_>>(),
        EXPECTED
    );
    assert_eq!(reopened.beat_markers, regular.beat_markers);
    assert_eq!(reopened.audio, regular.audio);
    assert_eq!(reopened.base, regular.base);
    let impact_render = root.join("03-explicit-impact.mp4");
    export(&tools, &reopened, &impact_render)?;
    program_clock(&tools, &impact_render)?;
    let before = planes(&tools, &before_export)?;
    let after = planes(&tools, &impact_render)?;
    let mut affected = 0;
    for (n, (a, b)) in before
        .chunks_exact(FRAME)
        .zip(after.chunks_exact(FRAME))
        .enumerate()
    {
        assert_eq!(rails(a), [n, 127 - n]);
        assert_eq!(
            rails(b),
            [n, 127 - n],
            "Impact must not change the physical frame identity"
        );
        let frame_sample = n as u64 * SPS / FPS;
        let gain = EXPECTED
            .map(|p| weight(frame_sample, p))
            .into_iter()
            .fold(0.0, f64::max);
        assert_eq!(&a[Y..], &b[Y..], "Flash should leave neutral chroma exact");
        if gain == 0.0 {
            assert_eq!(a, b, "Flash leaked outside exact support at frame {n}");
        } else {
            let i = 40 * W + 64;
            assert_eq!(a[i], 72);
            let delta = f64::from(b[i]) - f64::from(a[i]);
            // FFmpeg eq quantizes the active continuous lift in fixed-point
            // 8-bit. Use the existing Flash oracle tolerance; the inactive
            // path above is still byte-exact and at least 28 lifts must occur.
            assert!(
                (delta - 255.0 * 0.25 * 0.8 * gain).abs() <= 4.25,
                "frame {n}, visual delta {delta}, expected envelope {gain}"
            );
            affected += usize::from(delta > 0.0);
        }
    }
    assert!(affected >= 28);
    let dry_audio = audio(&tools, &before_export, false)?;
    assert_eq!(dry_audio, audio(&tools, &authored_render, false)?);
    assert_eq!(
        audio(&tools, &before_export, true)?,
        audio(&tools, &authored_render, true)?
    );
    let changed = audio(&tools, &impact_render, false)?;
    assert_eq!(dry_audio.len(), changed.len());
    assert!((VIDEO_MS * 48 * 8..(VIDEO_MS * 48 + 1024) * 8).contains(&(changed.len() as u64)));
    for ch in [0, 1] {
        for p in EXPECTED {
            let window = p + 1_500..p + 5_000;
            let base_rms = rms(&dry_audio, window.clone(), ch);
            assert!(base_rms > 0.012);
            let wet = rms(&changed, window, ch) / base_rms;
            assert!(
                (0.42..=0.58).contains(&wet),
                "channel {ch} at {p}: expected full 0.5 Duck, decoded AAC ratio {wet}"
            );
        }
        for outside in [23_000..24_500, 140_000..150_000] {
            let steady = rms(&changed, outside.clone(), ch) / rms(&dry_audio, outside, ch);
            assert!(
                (0.94..=1.06).contains(&steady),
                "AAC outside the effect: channel {ch}, ratio {steady}"
            );
        }
    }

    // A real later replacement with identical bytes, mtime and announced
    // source layout must still invalidate the uncommitted old live witness.
    let review = prepare_anchored_rhythm_review(&baseline, request)?;
    let old = fs::metadata(&wav)?;
    let replacement = root.join("Different inode same audio.wav");
    fs::write(&replacement, &wav_bytes)?;
    File::open(&replacement)?.set_modified(old.modified()?)?;
    fs::rename(&replacement, &wav)?;
    let fresh = fs::metadata(&wav)?;
    assert_ne!((old.dev(), old.ino()), (fresh.dev(), fresh.ino()));
    assert_eq!(
        (old.len(), old.modified()?),
        (fresh.len(), fresh.modified()?)
    );
    let mut stale_cut = baseline.clone();
    assert!(review.revalidate(&baseline, request).is_err());
    assert!(review.apply(&mut stale_cut, request).is_err());
    assert_eq!(stale_cut, baseline);
    let absent = root.join("Temporarily unavailable.wav");
    fs::rename(&wav, &absent)?;
    let missing = prepare_anchored_rhythm_review(&baseline, request);
    fs::rename(absent, &wav)?;
    assert!(missing.is_err());
    assert_eq!(fs::read(&wav)?, wav_bytes);
    assert_eq!(fs::read(&video)?, video_bytes);
    assert_eq!(
        fs::read(&project)?,
        authored_disk,
        "later Impact remained an explicit unsaved edit"
    );
    Ok(())
}
